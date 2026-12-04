//! Tenant alias directory, shared-address ingress name/service directory, and
//! certificate key source (`rvisor-infra-api` — Issues #12 & #105).
//!
//! Security & isolation invariants:
//! - [`TenantAliasDirectory`] maps `(tenant_id, alias) -> JobId` with strict per-tenant
//!   isolation and provides a `(network_id, alias) -> JobId` lookup seam for
//!   `rvisor-worker-switch`'s internal DNS proxy.
//! - [`IngressDirectory`] keys routes by normalized lowercase SNI hostname with a
//!   strictly monotonic `directory_version: u64` and a constant random `directory_epoch: u64`
//!   (16 lower-case hex digits on the wire) drawn once from the OS CSPRNG at construction.
//!   Versions compare only within one epoch; each API process has its own in-memory directory,
//!   counter, and epoch:
//!   - Strictly separates the platform apps wildcard domain (`<label>.<apps-domain>`,
//!     single ASCII DNS label `<= 63` bytes) from reserved control-plane domains
//!     (`api.*`, `console.*` are always rejected for tenant registration).
//!   - Custom tenant domains enforce explicit ownership states
//!     ([`DomainOwnership::PendingOwnership`], [`DomainOwnership::Verified`],
//!     [`DomainOwnership::Revoked`]) plus ACME HTTP-01 challenge token lookup and
//!     **fail closed** on any domain that is not currently `Verified` for the route's
//!     owning tenant.
//! - [`CertificateKeySource`] stores certificate chains and private keys keyed by
//!   `(tenant_id, cert_id)` (plus wildcard & verified custom-domain certs), returns
//!   private key material ONLY to authorized remote-signer queries, and always redacts
//!   private key bytes in `Debug`, `Display`, and public metadata views.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{JobId, TenantId};

use crate::router_tokens::RouterTokenStore;
use crate::service_auth::{ServiceAuthError, ServiceAuthMode, ServiceTokenStore};
use crate::tenancy::{constant_time_eq, encode_hex, fill_random_bytes};

/// Default platform wildcard apps domain (`<label>.apps.rvisor.local`).
pub const DEFAULT_APPS_DOMAIN: &str = "apps.rvisor.local";

/// Reserved tenant ID owning platform-wide wildcard certificates.
pub const PLATFORM_WILDCARD_TENANT_ID: TenantId = 0;

/// Default certificate ID assigned to the platform `*.<apps-domain>` wildcard cert.
pub const PLATFORM_WILDCARD_CERT_ID: u64 = 1;

/// Maximum number of tunnels one sandbox job may own at a time.
pub const MAX_TUNNELS_PER_JOB: usize = 16;

/// Default server-wide cap on the total number of live job tunnels across all sandboxes.
pub const MAX_TUNNELS_TOTAL: usize = 16_384;

const TUNNEL_LABEL_LEN: usize = 20;
const BASE32_LOWER: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const MAX_TUNNEL_LABEL_ATTEMPTS: usize = 8;

const MAX_DNS_LABEL_LEN: usize = 63;
const MAX_DNS_NAME_LEN: usize = 253;

/// Errors returned by alias, ingress directory, and certificate key source operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectoryError {
    InvalidAlias(String),
    InvalidHostname(String),
    InvalidPlatformLabel(String),
    ReservedControlPlaneDomain(String),
    DomainNotFound(String),
    DomainAlreadyClaimed(String),
    RouteOwnedBySandbox(String),
    DomainNotVerified(String),
    DomainRevoked(String),
    InvalidVerificationToken,
    Forbidden(String),
    UnauthorizedSigner,
    CertificateNotFound { tenant_id: TenantId, cert_id: u64 },
    InvalidInput(String),
    RngFailed(String),
}

impl fmt::Display for DirectoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAlias(msg) => write!(f, "invalid alias: {msg}"),
            Self::InvalidHostname(msg) => write!(f, "invalid hostname: {msg}"),
            Self::InvalidPlatformLabel(msg) => write!(f, "invalid platform apps label: {msg}"),
            Self::ReservedControlPlaneDomain(host) => {
                write!(
                    f,
                    "hostname `{host}` is reserved for control-plane API/console use"
                )
            }
            Self::DomainNotFound(host) => write!(f, "domain `{host}` not found"),
            Self::DomainAlreadyClaimed(host) => {
                write!(f, "domain `{host}` is already claimed by another tenant")
            }
            Self::RouteOwnedBySandbox(host) => {
                write!(f, "route for `{host}` is owned by a sandbox")
            }
            Self::DomainNotVerified(host) => {
                write!(f, "custom domain `{host}` is not verified")
            }
            Self::DomainRevoked(host) => write!(f, "custom domain `{host}` has been revoked"),
            Self::InvalidVerificationToken => f.write_str("domain ownership TXT token mismatch"),
            Self::Forbidden(msg) => f.write_str(msg),
            Self::UnauthorizedSigner => {
                f.write_str("caller is not authorized to retrieve certificate private keys")
            }
            Self::CertificateNotFound { tenant_id, cert_id } => {
                write!(f, "certificate ({tenant_id}, {cert_id}) not found")
            }
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::RngFailed(msg) => write!(f, "CSPRNG unavailable: {msg}"),
        }
    }
}

impl std::error::Error for DirectoryError {}

// ============================================================================
// 1. Tenant Alias Directory (Issue #12)
// ============================================================================

/// Single per-tenant sandbox alias binding (`(tenant_id, alias) -> JobId`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AliasBinding {
    pub tenant_id: TenantId,
    pub network_id: u64,
    pub alias: String,
    pub job_id: JobId,
    pub updated_at_unix_ms: u64,
}

pub(crate) fn private_network_id(job: JobId) -> Result<u64, DirectoryError> {
    job.private_network_id()
        .ok_or_else(|| DirectoryError::InvalidInput("job has no private network id".into()))
}

#[derive(Default)]
struct AliasStoreInner {
    by_tenant: BTreeMap<(TenantId, String), AliasBinding>,
    by_network: HashMap<u64, NetworkAliases>,
}

struct NetworkAliases {
    tenant_id: TenantId,
    aliases: HashMap<String, JobId>,
}

impl AliasStoreInner {
    fn remove_network_alias(&mut self, binding: &AliasBinding) {
        if let Some(network) = self.by_network.get_mut(&binding.network_id) {
            network.aliases.remove(&binding.alias);
            if network.aliases.is_empty() {
                self.by_network.remove(&binding.network_id);
            }
        }
    }
}

/// Strictly tenant-isolated sandbox alias directory (`(tenant_id, alias) -> JobId`).
#[derive(Clone, Default)]
pub struct TenantAliasDirectory {
    inner: Arc<RwLock<AliasStoreInner>>,
}

impl fmt::Debug for TenantAliasDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.inner.read().map(|g| g.by_tenant.len()).unwrap_or(0);
        f.debug_struct("TenantAliasDirectory")
            .field("binding_count", &count)
            .finish()
    }
}

impl TenantAliasDirectory {
    /// Construct an empty alias directory.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind an alias on the job's derived private network or on a mesh.
    ///
    /// Each `network_id` has one owning tenant, so one tenant can never overwrite or delete
    /// another tenant's internal DNS entries.
    ///
    /// The caller must pass the tenant that owns `job_id` according to its create record: this
    /// directory has no job store to check it against. The first bind on a job's home network
    /// claims it for the tenant given, so a wrong tenant keeps the job's owner from binding there.
    pub fn set(
        &self,
        tenant_id: TenantId,
        network_id: u64,
        raw_alias: &str,
        job_id: JobId,
    ) -> Result<AliasBinding, DirectoryError> {
        let home = private_network_id(job_id)?;
        if network_id & rvisor_protocol::MESH_ID_BIT == 0 && network_id != home {
            return Err(DirectoryError::Forbidden(
                "a home-network alias must name a job on that network".into(),
            ));
        }
        let alias = normalize_dns_label(raw_alias).map_err(DirectoryError::InvalidAlias)?;
        let binding = AliasBinding {
            tenant_id,
            network_id,
            alias: alias.clone(),
            job_id,
            updated_at_unix_ms: now_unix_ms(),
        };
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let network = guard
            .by_network
            .entry(network_id)
            .or_insert_with(|| NetworkAliases {
                tenant_id,
                aliases: HashMap::new(),
            });
        if network.tenant_id != tenant_id {
            return Err(DirectoryError::Forbidden(format!(
                "network_id {network_id} belongs to another tenant"
            )));
        }
        network.aliases.insert(alias.clone(), job_id);
        if let Some(prev) = guard.by_tenant.insert((tenant_id, alias), binding.clone())
            && prev.network_id != network_id
        {
            guard.remove_network_alias(&prev);
        }
        Ok(binding)
    }

    /// Look up `(tenant_id, alias)`. Never exposes bindings from another tenant.
    pub fn get(&self, tenant_id: TenantId, raw_alias: &str) -> Option<AliasBinding> {
        let alias = normalize_dns_label(raw_alias).ok()?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.by_tenant.get(&(tenant_id, alias)).cloned()
    }

    /// Delete `(tenant_id, alias)` and return the removed binding if present.
    pub fn delete(&self, tenant_id: TenantId, raw_alias: &str) -> Option<AliasBinding> {
        let alias = normalize_dns_label(raw_alias).ok()?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let removed = guard.by_tenant.remove(&(tenant_id, alias))?;
        guard.remove_network_alias(&removed);
        Some(removed)
    }

    /// List all aliases owned by `tenant_id`.
    pub fn list_for_tenant(&self, tenant_id: TenantId) -> Vec<AliasBinding> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_tenant
            .iter()
            .filter(|((tid, _), _)| *tid == tenant_id)
            .map(|(_, b)| b.clone())
            .collect()
    }

    /// Network-scoped DNS proxy lookup seam (`(network_id, alias) -> JobId`, Issue #12 §3).
    pub fn lookup_by_network(&self, network_id: u64, raw_alias: &str) -> Option<JobId> {
        self.lookup_by_network_owner(network_id, raw_alias)
            .map(|(_, job_id)| job_id)
    }

    /// Network-scoped lookup returning both the owning [`TenantId`] and [`JobId`].
    pub fn lookup_by_network_owner(
        &self,
        network_id: u64,
        raw_alias: &str,
    ) -> Option<(TenantId, JobId)> {
        let alias = normalize_dns_label(raw_alias).ok()?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let network = guard.by_network.get(&network_id)?;
        Some((network.tenant_id, *network.aliases.get(&alias)?))
    }

    /// Return the first lexicographic alias bound to `(tenant_id, job_id)`, if any.
    pub(crate) fn alias_for_job(&self, tenant_id: TenantId, job_id: JobId) -> Option<String> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        for ((tid, alias), binding) in guard.by_tenant.range((tenant_id, String::new())..) {
            if *tid != tenant_id {
                break;
            }
            if binding.job_id == job_id {
                return Some(alias.clone());
            }
        }
        None
    }

    /// Build a `(TenantId, JobId) -> alias` map for all aliases (or one tenant when filtered).
    pub(crate) fn aliases_by_job(
        &self,
        tenant_filter: Option<TenantId>,
    ) -> HashMap<(TenantId, JobId), String> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out = HashMap::new();
        match tenant_filter {
            Some(target_tid) => {
                for ((tid, alias), binding) in guard.by_tenant.range((target_tid, String::new())..)
                {
                    if *tid != target_tid {
                        break;
                    }
                    out.entry((*tid, binding.job_id))
                        .or_insert_with(|| alias.clone());
                }
            }
            None => {
                for ((tid, alias), binding) in &guard.by_tenant {
                    out.entry((*tid, binding.job_id))
                        .or_insert_with(|| alias.clone());
                }
            }
        }
        out
    }
}

// ============================================================================
// 2. Shared-Address Ingress Name & Service Directory (Issue #105)
// ============================================================================

/// Classification of an ingress hostname.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DomainKind {
    /// Single-label subdomain `<label>.<apps-domain>` under the platform wildcard cert.
    PlatformWildcard,
    /// Tenant-owned custom domain requiring verified ownership proof.
    Custom,
}

impl DomainKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlatformWildcard => "platform_wildcard",
            Self::Custom => "custom",
        }
    }
}

/// Explicit ownership verification state for custom tenant domains (Issue #105).
///
/// The edge proxy MUST fail closed unless a custom domain is in [`Self::Verified`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DomainOwnership {
    PendingOwnership {
        txt_token: String,
    },
    Verified {
        tenant_id: TenantId,
        owner_since_unix_ms: u64,
    },
    Revoked,
}

impl DomainOwnership {
    pub const fn state_str(&self) -> &'static str {
        match self {
            Self::PendingOwnership { .. } => "pending_ownership",
            Self::Verified { .. } => "verified",
            Self::Revoked => "revoked",
        }
    }
}

/// Custom tenant domain record tracked in [`IngressDirectory`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomDomainRecord {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub ownership: DomainOwnership,
    pub version: u64,
    pub updated_at_unix_ms: u64,
}

/// ACME HTTP-01 challenge response entry (`/.well-known/acme-challenge/<token>`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcmeHttp01Challenge {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub token: String,
    pub key_authorization: String,
    pub version: u64,
}

/// How a job or service is exposed at the network edge (Issue #105).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum ExposureMode {
    /// Default port-443 shared-address proxy URL (`<label>.<apps-domain>`).
    #[default]
    SharedProxy,
    /// Direct L3/L4 public IPv6 reachability bypassing the proxy tier.
    PublicIpv6,
    /// Custom tenant domain routed through the shared-address proxy tier.
    DedicatedUrl,
}

impl ExposureMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SharedProxy => "shared_proxy",
            Self::PublicIpv6 => "public_ipv6",
            Self::DedicatedUrl => "dedicated_url",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "shared_proxy" | "shared-proxy" | "sharedproxy" => Ok(Self::SharedProxy),
            "public_ipv6" | "public-ipv6" | "publicipv6" => Ok(Self::PublicIpv6),
            "dedicated_url" | "dedicated-url" | "dedicatedurl" => Ok(Self::DedicatedUrl),
            other => Err(format!(
                "invalid exposure_mode `{other}`: expected `shared_proxy`, `public_ipv6`, or `dedicated_url`"
            )),
        }
    }
}

/// Per-port TLS handling mode on a single-job ingress target.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum IngressTlsMode {
    #[default]
    Terminate,
    Passthrough,
}

impl IngressTlsMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Terminate => "terminate",
            Self::Passthrough => "passthrough",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "terminate" => Ok(Self::Terminate),
            "passthrough" => Ok(Self::Passthrough),
            other => Err(format!(
                "invalid tls_mode `{other}`: expected `terminate` or `passthrough`"
            )),
        }
    }
}

/// Load-balancing policy for replica-pool ingress targets (Issue #105).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum BalancingPolicy {
    #[default]
    RoundRobin,
    LeastInFlight,
    BoundedConsistentHash {
        key: String,
        load_bound: u32,
    },
    LeastLoadedReported,
}

impl BalancingPolicy {
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::RoundRobin => "round_robin",
            Self::LeastInFlight => "least_in_flight",
            Self::BoundedConsistentHash { .. } => "bounded_consistent_hash",
            Self::LeastLoadedReported => "least_loaded_reported",
        }
    }
}

/// Health / drain state of one replica in a [`IngressTarget::ReplicaPool`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum ReplicaState {
    #[default]
    Ready,
    Draining,
}

impl ReplicaState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Draining => "draining",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ready" => Ok(Self::Ready),
            "draining" => Ok(Self::Draining),
            other => Err(format!(
                "invalid replica state `{other}`: expected `ready` or `draining`"
            )),
        }
    }
}

/// How the edge reaches a [`ReplicaEndpoint`]: either a sandbox port (address derived by the
/// edge from `job_id`) or an explicit address string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicaAddress {
    Port(u16),
    Endpoint(String),
}

impl ReplicaAddress {
    pub fn as_endpoint(&self) -> Option<&str> {
        match self {
            Self::Endpoint(ep) => Some(ep.as_str()),
            Self::Port(_) => None,
        }
    }

    pub const fn as_port(&self) -> Option<u16> {
        match self {
            Self::Port(port) => Some(*port),
            Self::Endpoint(_) => None,
        }
    }
}

/// Single replica endpoint inside a [`IngressTarget::ReplicaPool`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicaEndpoint {
    pub job_id: JobId,
    pub address: ReplicaAddress,
    pub state: ReplicaState,
    pub reported_load_score: u32,
}

/// Target descriptor for an ingress route (single job or multi-replica service pool).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IngressTarget {
    SingleJob {
        job_id: JobId,
        network_id: u64,
        port: u16,
        tls_mode: IngressTlsMode,
        /// Recorded for the warden's TLS end, which is where a single job's check will sit.
        auth_mode: ServiceAuthMode,
    },
    ReplicaPool {
        service_id: String,
        tenant_id: TenantId,
        network_id: u64,
        balancing_policy: BalancingPolicy,
        scale_from_zero: bool,
        drain_timeout_ms: u32,
        /// Optional per-service hold timeout (ms) advertised to the edge (`> 0` when set).
        hold_timeout_ms: Option<u64>,
        /// Optional per-service maximum held requests advertised to the edge (`> 0` when set).
        max_held: Option<u32>,
        replicas: Vec<ReplicaEndpoint>,
        auth_mode: ServiceAuthMode,
    },
}

/// Partial replica-pool update parsed from HTTP so omitted fields inherit the
/// service's current pool state (or defaults when the service does not exist yet).
#[derive(Clone, Debug)]
pub(crate) struct ReplicaPoolPatch {
    pub(crate) service_id: String,
    pub(crate) tenant_id: TenantId,
    pub(crate) network_id: Option<u64>,
    pub(crate) balancing_policy: Option<BalancingPolicy>,
    pub(crate) scale_from_zero: Option<bool>,
    pub(crate) drain_timeout_ms: Option<u32>,
    pub(crate) hold_timeout_ms: Option<Option<u64>>,
    pub(crate) max_held: Option<Option<u32>>,
    pub(crate) replicas: Option<Vec<ReplicaEndpoint>>,
    pub(crate) auth_mode: Option<ServiceAuthMode>,
}

impl ReplicaPoolPatch {
    pub(crate) fn resolve(self, existing: Option<&IngressTarget>) -> IngressTarget {
        let (
            def_network_id,
            def_policy,
            def_sfz,
            def_drain,
            def_hold_timeout,
            def_max_held,
            def_replicas,
            def_auth_mode,
        ) = match existing {
            Some(IngressTarget::ReplicaPool {
                network_id,
                balancing_policy,
                scale_from_zero,
                drain_timeout_ms,
                hold_timeout_ms,
                max_held,
                replicas,
                auth_mode,
                ..
            }) => (
                *network_id,
                balancing_policy.clone(),
                *scale_from_zero,
                *drain_timeout_ms,
                *hold_timeout_ms,
                *max_held,
                replicas.clone(),
                *auth_mode,
            ),
            _ => (
                self.tenant_id,
                BalancingPolicy::RoundRobin,
                false,
                10_000,
                None,
                None,
                Vec::new(),
                ServiceAuthMode::default(),
            ),
        };
        IngressTarget::ReplicaPool {
            service_id: self.service_id,
            tenant_id: self.tenant_id,
            network_id: self.network_id.unwrap_or(def_network_id),
            balancing_policy: self.balancing_policy.unwrap_or(def_policy),
            scale_from_zero: self.scale_from_zero.unwrap_or(def_sfz),
            drain_timeout_ms: self.drain_timeout_ms.unwrap_or(def_drain),
            hold_timeout_ms: self.hold_timeout_ms.unwrap_or(def_hold_timeout),
            max_held: self.max_held.unwrap_or(def_max_held),
            replicas: self.replicas.unwrap_or(def_replicas),
            auth_mode: self.auth_mode.unwrap_or(def_auth_mode),
        }
    }
}

/// Observed pool state token for `(tenant_id, service_id)` guarding read-check-write
/// `ReplicaPoolPatch` upserts against concurrent modifications (including first writes).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ServicePoolVersion(Option<u64>);

#[allow(clippy::large_enum_variant)]
pub(crate) enum PatchUpsertOutcome {
    Committed(IngressRouteRecord, Option<IngressRouteRecord>),
    StalePoolVersion,
}

enum TargetInput {
    Full(IngressTarget),
    ReplicaPoolPatch(ReplicaPoolPatch),
}

/// Stored ingress route binding an SNI hostname to an exposure mode and target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressRouteRecord {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub domain_kind: DomainKind,
    pub exposure_mode: ExposureMode,
    pub target: IngressTarget,
    pub cert_id: Option<u64>,
    pub owner_job_id: Option<JobId>,
    pub version: u64,
    pub updated_at_unix_ms: u64,
}

/// Successful fail-closed lookup response consumed by `rvisor-infra-edge`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressLookupRecord {
    pub hostname: String,
    pub directory_version: u64,
    pub tenant_id: TenantId,
    pub domain_kind: DomainKind,
    pub exposure_mode: ExposureMode,
    pub target: IngressTarget,
    pub cert_id: u64,
    pub cert_tenant_id: TenantId,
    pub ownership: Option<DomainOwnership>,
}

/// Outcome of [`IngressDirectory::lookup`], always carrying the monotonic `directory_version`
/// so edges can invalidate caches and apply negative TTLs cleanly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IngressLookupOutcome {
    /// Hostname is valid, verified (if custom), and routable.
    Resolved(IngressLookupRecord),
    /// Hostname is malformed.
    InvalidHostname { directory_version: u64 },
    /// Hostname belongs to reserved control-plane API/console namespace (never tenant-routable).
    ReservedDomain {
        hostname: String,
        directory_version: u64,
    },
    /// No route registered for this hostname.
    NotFound {
        hostname: String,
        directory_version: u64,
    },
    /// Fail-closed: custom domain is unregistered or still `PendingOwnership` (or tenant mismatch).
    BlockedUnverified {
        hostname: String,
        directory_version: u64,
        reason: &'static str,
    },
    /// Fail-closed: custom domain was explicitly `Revoked`.
    BlockedRevoked {
        hostname: String,
        directory_version: u64,
    },
}

/// Fail-closed lookup result for resolving a replica-pool service by `service_id`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IngressServiceLookup {
    /// Service matched a currently routable ingress route.
    Found {
        route: Box<IngressRouteRecord>,
        directory_version: u64,
    },
    /// No currently routable route exists for `service_id`.
    NotFound { directory_version: u64 },
}

mod version_signal {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    /// Monotonic directory version whose only mutating operation notifies waiters.
    pub(super) struct DirectoryVersion {
        value: u64,
    }

    impl DirectoryVersion {
        pub(super) const fn new(initial: u64) -> Self {
            Self { value: initial }
        }

        pub(super) const fn get(&self) -> u64 {
            self.value
        }

        /// Advance the version by 1 and wake all parked waiters.
        pub(super) fn bump(&mut self, signal: &VersionSignal) -> u64 {
            self.value = self.value.saturating_add(1);
            signal.publish(self.value);
            self.value
        }
    }

    /// Condvar broadcast paired with [`DirectoryVersion`].
    pub(super) struct VersionSignal {
        version: Mutex<u64>,
        cv: Condvar,
    }

    impl VersionSignal {
        pub(super) fn new(initial: u64) -> Self {
            Self {
                version: Mutex::new(initial),
                cv: Condvar::new(),
            }
        }

        fn publish(&self, version: u64) {
            let mut guard = self.version.lock().unwrap_or_else(|e| e.into_inner());
            if version > *guard {
                *guard = version;
            }
            self.cv.notify_all();
        }

        pub(super) fn notify_all(&self) {
            let _guard = self.version.lock().unwrap_or_else(|e| e.into_inner());
            self.cv.notify_all();
        }

        /// Wait until `version > after`, `stop` is signaled, or `timeout` elapses.
        ///
        /// Returns `(current_version, stopped)`.
        pub(super) fn wait_for_version_gt(
            &self,
            after: u64,
            timeout: Duration,
            stop: Option<&AtomicBool>,
        ) -> (u64, bool) {
            let deadline = Instant::now() + timeout;
            let mut guard = self.version.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *guard > after {
                    return (*guard, false);
                }
                if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
                    return (*guard, true);
                }
                let now = Instant::now();
                if now >= deadline {
                    return (*guard, false);
                }
                let remaining = deadline.saturating_duration_since(now);
                let (next, _) = self
                    .cv
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        }
    }
}

use std::sync::atomic::AtomicBool;
use version_signal::{DirectoryVersion, VersionSignal};

struct StoredJobTunnel {
    hostname: String,
    tunnel_id: [u8; 16],
    generation: u64,
    created_at_unix_ms: u64,
}

struct IngressDirectoryInner {
    apps_domain: String,
    reserved_domains: BTreeSet<String>,
    directory_version: DirectoryVersion,
    active_wildcard_cert_id: Option<u64>,
    custom_domains: BTreeMap<String, CustomDomainRecord>,
    routes: BTreeMap<String, IngressRouteRecord>,
    acme_http01: HashMap<(String, String), AcmeHttp01Challenge>,
    /// `service_id -> hosts` of its replica-pool routes; mirrors `routes`.
    service_hosts: HashMap<String, BTreeSet<String>>,
    /// `job_id -> (port -> tunnel metadata)` for routes owned by a sandbox job; mirrors `routes`.
    job_tunnels: BTreeMap<JobId, BTreeMap<u16, StoredJobTunnel>>,
    /// Total count of live job tunnels across all jobs in `job_tunnels`.
    total_tunnels: usize,
    /// Server-wide cap on live job tunnels (default [`MAX_TUNNELS_TOTAL`]).
    max_tunnels_total: usize,
    /// Platform labels freed by a delete, held for their last owner (see [`ReleasedLabels`]).
    released: ReleasedLabels,
}

/// Summary of one job-owned tunnel route stored in [`IngressDirectory`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JobTunnelRecord {
    pub(crate) tunnel_id: [u8; 16],
    pub(crate) hostname: String,
    pub(crate) service_id: String,
    pub(crate) tenant_id: TenantId,
    pub(crate) port: u16,
    pub(crate) auth_mode: ServiceAuthMode,
    pub(crate) generation: u64,
    pub(crate) created_at_unix_ms: u64,
}

/// Result of [`IngressDirectory::put_job_tunnel`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum JobTunnelCreateOutcome {
    Created(JobTunnelRecord),
    Existing(JobTunnelRecord),
}

/// Errors returned by job-tunnel creation on [`IngressDirectory`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum JobTunnelError {
    AuthModeConflict {
        tunnel_id: [u8; 16],
        auth_mode: ServiceAuthMode,
    },
    TooManyTunnelsPerJob,
    TooManyTunnelsTotal(usize),
    RngFailed(String),
    ServiceAuth(ServiceAuthError),
}

/// Errors returned by [`IngressDirectory::rotate_job_tunnel`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum JobTunnelRotateError {
    NotFound,
    NotTokenAuth,
    GenerationConflict {
        tunnel_id: [u8; 16],
        current_generation: u64,
    },
    ServiceAuth(ServiceAuthError),
}

/// How long a deleted platform label stays reserved for the tenant that last held it.
pub const RELEASED_LABEL_HOLD: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Reservations one tenant may hold; past it, that tenant's oldest is dropped.
pub const MAX_RELEASED_LABELS_PER_TENANT: usize = 1024;

/// A freed platform label is held for its last owner, so clients that still send that owner's
/// tokens to the host cannot hand them to a tenant that claims it next.
#[derive(Default)]
struct ReleasedLabels {
    /// `host -> (last owner, when it was freed)`.
    by_host: HashMap<String, (TenantId, Instant)>,
    by_tenant: HashMap<TenantId, VecDeque<String>>,
}

impl ReleasedLabels {
    /// The tenant `host` is held for, if the hold is still running.
    fn holder(&self, host: &str, now: Instant) -> Option<TenantId> {
        self.by_host
            .get(host)
            .filter(|(_, at)| now.saturating_duration_since(*at) < RELEASED_LABEL_HOLD)
            .map(|(tid, _)| *tid)
    }

    fn release(&mut self, host: String, tenant_id: TenantId, now: Instant) {
        self.forget(&host);
        let queue = self.by_tenant.entry(tenant_id).or_default();
        queue.push_back(host.clone());
        let evicted = (queue.len() > MAX_RELEASED_LABELS_PER_TENANT)
            .then(|| queue.pop_front())
            .flatten();
        self.by_host.insert(host, (tenant_id, now));
        if let Some(old) = evicted {
            self.by_host.remove(&old);
        }
    }

    fn forget(&mut self, host: &str) {
        if let Some((tid, _)) = self.by_host.remove(host)
            && let Some(queue) = self.by_tenant.get_mut(&tid)
        {
            queue.retain(|h| h != host);
            if queue.is_empty() {
                self.by_tenant.remove(&tid);
            }
        }
    }
}

fn effective_service_auth(
    guard: &IngressDirectoryInner,
    service_id: &str,
) -> Option<(TenantId, ServiceAuthMode)> {
    let mut found: Option<(TenantId, ServiceAuthMode)> = None;
    let hosts = guard.service_hosts.get(service_id)?;
    for route in hosts.iter().filter_map(|h| guard.routes.get(h)) {
        let IngressTarget::ReplicaPool {
            service_id: sid,
            tenant_id,
            auth_mode,
            ..
        } = &route.target
        else {
            return None;
        };
        if sid != service_id || *tenant_id != route.tenant_id {
            return None;
        }
        found = match found {
            None => Some((*tenant_id, *auth_mode)),
            Some((owner, _)) if owner != *tenant_id => return None,
            Some((owner, mode)) if mode.requires_token() => Some((owner, mode)),
            Some((owner, _)) => Some((owner, *auth_mode)),
        };
    }
    found
}

fn index_route(
    hosts: &mut HashMap<String, BTreeSet<String>>,
    route: &IngressRouteRecord,
    add: bool,
) {
    let IngressTarget::ReplicaPool { service_id, .. } = &route.target else {
        return;
    };
    if add {
        hosts
            .entry(service_id.clone())
            .or_default()
            .insert(route.hostname.clone());
    } else if let Some(set) = hosts.get_mut(service_id) {
        set.remove(&route.hostname);
        if set.is_empty() {
            hosts.remove(service_id);
        }
    }
}

fn remove_route_locked(
    inner: &mut IngressDirectoryInner,
    host: &str,
) -> Option<IngressRouteRecord> {
    let removed = inner.routes.remove(host)?;
    index_route(&mut inner.service_hosts, &removed, false);
    if removed.domain_kind == DomainKind::PlatformWildcard {
        inner
            .released
            .release(removed.hostname.clone(), removed.tenant_id, Instant::now());
    }
    Some(removed)
}

/// Format a `directory_epoch` as 16 zero-padded lower-case hex digits.
pub(crate) fn format_directory_epoch(epoch: u64) -> String {
    format!("{epoch:016x}")
}

/// Strictly parse 16 lower-case hex digits into a `directory_epoch`.
pub(crate) fn parse_directory_epoch(raw: &str) -> Result<u64, String> {
    if raw.len() != 16 || !raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!(
            "invalid `epoch` query parameter `{raw}`: expected 16 lower-case hex digits"
        ));
    }
    u64::from_str_radix(raw, 16).map_err(|_| {
        format!("invalid `epoch` query parameter `{raw}`: expected 16 lower-case hex digits")
    })
}

/// Thread-safe shared-address ingress name & service directory (Issue #105).
#[derive(Clone)]
pub struct IngressDirectory {
    inner: Arc<RwLock<IngressDirectoryInner>>,
    version_signal: Arc<VersionSignal>,
    directory_epoch: u64,
}

impl Default for IngressDirectory {
    fn default() -> Self {
        Self::new(DEFAULT_APPS_DOMAIN).expect("default apps domain is valid")
    }
}

impl fmt::Debug for IngressDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (apps, ver, routes, domains) = self
            .inner
            .read()
            .map(|g| {
                (
                    g.apps_domain.clone(),
                    g.directory_version.get(),
                    g.routes.len(),
                    g.custom_domains.len(),
                )
            })
            .unwrap_or_default();
        f.debug_struct("IngressDirectory")
            .field("apps_domain", &apps)
            .field(
                "directory_epoch",
                &format_directory_epoch(self.directory_epoch),
            )
            .field("directory_version", &ver)
            .field("routes", &routes)
            .field("custom_domains", &domains)
            .finish()
    }
}

impl IngressDirectory {
    /// Construct a new ingress directory serving platform wildcard apps under `apps_domain`
    /// with a random `directory_epoch` drawn once from the OS random source.
    pub fn new(apps_domain: &str) -> Result<Self, DirectoryError> {
        let mut bytes = [0u8; 8];
        fill_random_bytes(&mut bytes).map_err(DirectoryError::RngFailed)?;
        Self::with_epoch(apps_domain, u64::from_be_bytes(bytes))
    }

    /// Construct a new ingress directory serving platform wildcard apps under `apps_domain`
    /// with a caller-supplied `directory_epoch` (for deterministic tests).
    pub fn with_epoch(apps_domain: &str, directory_epoch: u64) -> Result<Self, DirectoryError> {
        let normalized = normalize_hostname(apps_domain)?;
        if !normalized.contains('.') {
            return Err(DirectoryError::InvalidHostname(
                "apps_domain must contain at least two DNS labels".to_owned(),
            ));
        }
        let mut reserved_domains = BTreeSet::new();
        // Reserve platform control-plane API & console domains strictly (Minor 8)
        // without blocking unrelated custom tenant domains like `api.customer.com`.
        reserved_domains.insert(format!("api.{normalized}"));
        reserved_domains.insert(format!("console.{normalized}"));
        reserved_domains.insert("api.rvisor.dev".to_owned());
        reserved_domains.insert("console.rvisor.dev".to_owned());
        if let Some((_, parent)) = normalized.split_once('.')
            && parent.contains('.')
        {
            reserved_domains.insert(format!("api.{parent}"));
            reserved_domains.insert(format!("console.{parent}"));
        }
        Ok(Self {
            inner: Arc::new(RwLock::new(IngressDirectoryInner {
                apps_domain: normalized,
                reserved_domains,
                directory_version: DirectoryVersion::new(1),
                active_wildcard_cert_id: None,
                custom_domains: BTreeMap::new(),
                routes: BTreeMap::new(),
                acme_http01: HashMap::new(),
                service_hosts: HashMap::new(),
                job_tunnels: BTreeMap::new(),
                total_tunnels: 0,
                max_tunnels_total: MAX_TUNNELS_TOTAL,
                released: ReleasedLabels::default(),
            })),
            version_signal: Arc::new(VersionSignal::new(1)),
            directory_epoch,
        })
    }

    /// Override the server-wide cap on total live job tunnels (primarily for tests).
    pub fn with_max_tunnels_total(self, max: usize) -> Self {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .max_tunnels_total = max;
        self
    }

    /// Return the normalized platform apps wildcard domain (e.g. `apps.rvisor.local`).
    pub fn apps_domain(&self) -> String {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .apps_domain
            .clone()
    }

    /// Return the constant random epoch identifying this directory instance.
    pub fn directory_epoch(&self) -> u64 {
        self.directory_epoch
    }

    /// Return [`Self::directory_epoch`] formatted as 16 zero-padded lower-case hex digits.
    pub fn directory_epoch_hex(&self) -> String {
        format_directory_epoch(self.directory_epoch)
    }

    /// Return the current strictly monotonic directory version.
    pub fn directory_version(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .directory_version
            .get()
    }

    /// Wait until `directory_version` exceeds `after`, `stop` is signaled, or `timeout` elapses.
    ///
    /// Returns `(current_version, stopped)`.
    pub(crate) fn wait_for_version_gt(
        &self,
        after: u64,
        timeout: Duration,
        stop: Option<&AtomicBool>,
    ) -> (u64, bool) {
        self.version_signal
            .wait_for_version_gt(after, timeout, stop)
    }

    /// Wake all threads currently parked in [`Self::wait_for_version_gt`] (used on shutdown).
    pub(crate) fn notify_waiters(&self) {
        self.version_signal.notify_all();
    }

    /// Return the active platform wildcard certificate ID advertised on wildcard route lookups.
    pub fn active_wildcard_cert_id(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active_wildcard_cert_id
            .unwrap_or(PLATFORM_WILDCARD_CERT_ID)
    }

    /// Return the explicitly configured wildcard certificate ID if one was rotated or pinned.
    pub fn explicit_wildcard_cert_id(&self) -> Option<u64> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active_wildcard_cert_id
    }

    /// Rotate the active platform wildcard certificate ID advertised on platform wildcard lookups,
    /// bumping `directory_version` so edges refresh cached entries cleanly.
    pub fn set_active_wildcard_cert_id(&self, cert_id: u64) -> Result<u64, DirectoryError> {
        if cert_id == 0 {
            return Err(DirectoryError::InvalidInput(
                "wildcard cert_id must be non-zero".to_owned(),
            ));
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.active_wildcard_cert_id = Some(cert_id);
        let ver = guard.directory_version.bump(&self.version_signal);
        Ok(ver)
    }

    /// Register an additional explicit control-plane reserved domain (e.g. `control.rvisor.dev`).
    pub fn add_reserved_domain(&self, raw_host: &str) -> Result<(), DirectoryError> {
        let host = normalize_hostname(raw_host)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.reserved_domains.insert(host);
        guard.directory_version.bump(&self.version_signal);
        Ok(())
    }

    /// Register a custom tenant domain in [`DomainOwnership::PendingOwnership`].
    ///
    /// Rejects `api.*` / `console.*` / reserved control domains and platform wildcard subdomains.
    pub fn register_custom_domain(
        &self,
        tenant_id: TenantId,
        raw_host: &str,
    ) -> Result<CustomDomainRecord, DirectoryError> {
        let host = normalize_hostname(raw_host)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());

        if is_reserved_control_domain(&host, &guard.reserved_domains) {
            return Err(DirectoryError::ReservedControlPlaneDomain(host));
        }
        if is_under_domain(&host, &guard.apps_domain) || host == guard.apps_domain {
            return Err(DirectoryError::InvalidHostname(format!(
                "`{host}` is inside the platform apps domain `{}` and cannot be registered as a custom domain",
                guard.apps_domain
            )));
        }
        if !host.contains('.') {
            return Err(DirectoryError::InvalidHostname(format!(
                "custom domain `{host}` must be a fully qualified domain name"
            )));
        }

        if let Some(existing) = guard.custom_domains.get(&host) {
            match &existing.ownership {
                DomainOwnership::Verified {
                    tenant_id: owner, ..
                } if *owner != tenant_id => {
                    return Err(DirectoryError::DomainAlreadyClaimed(host));
                }
                DomainOwnership::PendingOwnership { .. } if existing.tenant_id != tenant_id => {
                    return Err(DirectoryError::DomainAlreadyClaimed(host));
                }
                _ => {}
            }
        }

        let mut token_bytes = [0u8; 16];
        fill_random_bytes(&mut token_bytes).map_err(DirectoryError::RngFailed)?;
        let txt_token = format!("rvisor-verify={}", encode_hex(&token_bytes));

        let ver = guard.directory_version.bump(&self.version_signal);
        let rec = CustomDomainRecord {
            hostname: host.clone(),
            tenant_id,
            ownership: DomainOwnership::PendingOwnership { txt_token },
            version: ver,
            updated_at_unix_ms: now_unix_ms(),
        };
        guard.custom_domains.insert(host, rec.clone());
        Ok(rec)
    }

    /// Verify a custom tenant domain by proving possession of its `txt_token`,
    /// transitioning `PendingOwnership -> Verified` and bumping `directory_version`.
    ///
    /// Requires `is_admin == true` (attesting out-of-band DNS TXT verification, B7) so a
    /// tenant cannot self-verify arbitrary domains by echoing back the `txt_token` returned
    /// at registration time.
    pub fn verify_custom_domain(
        &self,
        _tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
        provided_txt_token: &str,
    ) -> Result<CustomDomainRecord, DirectoryError> {
        if !is_admin {
            return Err(DirectoryError::Forbidden(
                "custom domain verification requires admin DNS TXT attestation".to_owned(),
            ));
        }
        let host = normalize_hostname(raw_host)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = guard.custom_domains.get(&host).cloned() else {
            return Err(DirectoryError::DomainNotFound(host));
        };

        match &existing.ownership {
            DomainOwnership::PendingOwnership { txt_token } => {
                if !constant_time_eq(provided_txt_token.trim().as_bytes(), txt_token.as_bytes()) {
                    return Err(DirectoryError::InvalidVerificationToken);
                }
            }
            DomainOwnership::Verified { .. } => {
                return Ok(existing);
            }
            DomainOwnership::Revoked => {
                return Err(DirectoryError::DomainRevoked(host));
            }
        }

        let ver = guard.directory_version.bump(&self.version_signal);
        let now = now_unix_ms();
        let updated = CustomDomainRecord {
            hostname: host.clone(),
            tenant_id: existing.tenant_id,
            ownership: DomainOwnership::Verified {
                tenant_id: existing.tenant_id,
                owner_since_unix_ms: now,
            },
            version: ver,
            updated_at_unix_ms: now,
        };
        guard.custom_domains.insert(host, updated.clone());
        Ok(updated)
    }

    /// Revoke a custom tenant domain, immediately causing lookups and ACME tokens to fail closed
    /// and bumping `directory_version`.
    pub fn revoke_custom_domain(
        &self,
        tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
    ) -> Result<CustomDomainRecord, DirectoryError> {
        let host = normalize_hostname(raw_host)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = guard.custom_domains.get(&host).cloned() else {
            return Err(DirectoryError::DomainNotFound(host));
        };
        if !is_admin && existing.tenant_id != tenant_id {
            return Err(DirectoryError::Forbidden(format!(
                "domain `{host}` belongs to another tenant"
            )));
        }

        let ver = guard.directory_version.bump(&self.version_signal);
        let updated = CustomDomainRecord {
            hostname: host.clone(),
            tenant_id: existing.tenant_id,
            ownership: DomainOwnership::Revoked,
            version: ver,
            updated_at_unix_ms: now_unix_ms(),
        };
        guard.custom_domains.insert(host.clone(), updated.clone());
        guard.acme_http01.retain(|(h, _), _| h != &host);
        Ok(updated)
    }

    /// Retrieve custom domain metadata by normalized hostname.
    pub fn get_custom_domain(&self, raw_host: &str) -> Option<CustomDomainRecord> {
        let host = normalize_hostname(raw_host).ok()?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.custom_domains.get(&host).cloned()
    }

    /// Register or update an ACME HTTP-01 challenge response for a non-revoked custom domain.
    pub fn set_acme_http01(
        &self,
        tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
        token: &str,
        key_authorization: &str,
    ) -> Result<AcmeHttp01Challenge, DirectoryError> {
        let host = normalize_hostname(raw_host)?;
        let token = token.trim();
        let key_auth = key_authorization.trim();
        if token.is_empty()
            || token.len() > 128
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(DirectoryError::InvalidInput(
                "invalid ACME HTTP-01 token".to_owned(),
            ));
        }
        if key_auth.is_empty() || key_auth.len() > 512 {
            return Err(DirectoryError::InvalidInput(
                "invalid ACME HTTP-01 key_authorization".to_owned(),
            ));
        }

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(domain) = guard.custom_domains.get(&host).cloned() else {
            return Err(DirectoryError::DomainNotFound(host));
        };
        if !is_admin && domain.tenant_id != tenant_id {
            return Err(DirectoryError::Forbidden(format!(
                "domain `{host}` belongs to another tenant"
            )));
        }
        if matches!(domain.ownership, DomainOwnership::Revoked) {
            return Err(DirectoryError::DomainRevoked(host));
        }

        let ver = guard.directory_version.bump(&self.version_signal);
        let entry = AcmeHttp01Challenge {
            hostname: host.clone(),
            tenant_id: domain.tenant_id,
            token: token.to_owned(),
            key_authorization: key_auth.to_owned(),
            version: ver,
        };
        guard
            .acme_http01
            .insert((host, token.to_owned()), entry.clone());
        Ok(entry)
    }

    /// Look up an ACME HTTP-01 challenge token on port 80 (fails closed if domain is revoked).
    pub fn lookup_acme_http01(&self, raw_host: &str, token: &str) -> Option<AcmeHttp01Challenge> {
        let host = normalize_hostname(raw_host).ok()?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let domain = guard.custom_domains.get(&host)?;
        if matches!(domain.ownership, DomainOwnership::Revoked) {
            return None;
        }
        guard
            .acme_http01
            .get(&(host, token.trim().to_owned()))
            .cloned()
    }

    /// Register or update an ingress route for either a platform wildcard host
    /// (`<label>.<apps-domain>`) or a custom tenant domain.
    ///
    /// Always rejects reserved control-plane domains (`api.*`, `console.*`) and invalid
    /// multi-label platform wildcard hostnames. Custom domain routes may be pre-staged
    /// while `PendingOwnership`, but [`Self::lookup`] strictly fails closed until `Verified`.
    pub fn upsert_route(
        &self,
        tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
        exposure_mode: ExposureMode,
        target: IngressTarget,
        cert_id: Option<u64>,
    ) -> Result<IngressRouteRecord, DirectoryError> {
        self.upsert_route_replacing(
            tenant_id,
            is_admin,
            raw_host,
            exposure_mode,
            target,
            cert_id,
        )
        .map(|(rec, _)| rec)
    }

    /// [`Self::upsert_route`], also returning the route it replaced, taken under the same lock.
    ///
    /// For a [`IngressTarget::ReplicaPool`], pool state belongs to the service: every sibling
    /// route of the same `service_id` is updated with the new target under the same write lock
    /// and single `directory_version` bump.
    pub fn upsert_route_replacing(
        &self,
        tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
        exposure_mode: ExposureMode,
        target: IngressTarget,
        cert_id: Option<u64>,
    ) -> Result<(IngressRouteRecord, Option<IngressRouteRecord>), DirectoryError> {
        match self.upsert_route_replacing_inner(
            tenant_id,
            is_admin,
            raw_host,
            exposure_mode,
            TargetInput::Full(target),
            cert_id,
            None,
        )? {
            PatchUpsertOutcome::Committed(rec, replaced) => Ok((rec, replaced)),
            PatchUpsertOutcome::StalePoolVersion => unreachable!(),
        }
    }

    /// Upsert a replica-pool route where omitted fields inherit the service's current pool state
    /// under the same write lock and single `directory_version` bump.
    ///
    /// When `expected_version` is `Some(token)`, the write is refused with
    /// [`PatchUpsertOutcome::StalePoolVersion`] if `(tenant_id, service_id)`'s current pool
    /// version no longer matches `token` (covering both modifications and a service appearing
    /// after an absent read).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn upsert_route_patch_replacing(
        &self,
        tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
        exposure_mode: ExposureMode,
        patch: ReplicaPoolPatch,
        cert_id: Option<u64>,
        expected_version: Option<ServicePoolVersion>,
    ) -> Result<PatchUpsertOutcome, DirectoryError> {
        self.upsert_route_replacing_inner(
            tenant_id,
            is_admin,
            raw_host,
            exposure_mode,
            TargetInput::ReplicaPoolPatch(patch),
            cert_id,
            expected_version,
        )
    }

    /// Current pool target and version token of `(tenant_id, service_id)` if at least one route
    /// of `tenant_id` already names `service_id`.
    pub(crate) fn service_pool(
        &self,
        tenant_id: TenantId,
        service_id: &str,
    ) -> (Option<IngressTarget>, ServicePoolVersion) {
        let service_id = service_id.trim();
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let found = guard.service_hosts.get(service_id).and_then(|hosts| {
            hosts
                .iter()
                .filter_map(|h| guard.routes.get(h))
                .find(|r| r.tenant_id == tenant_id)
        });
        match found {
            Some(r) => (Some(r.target.clone()), ServicePoolVersion(Some(r.version))),
            None => (None, ServicePoolVersion(None)),
        }
    }

    /// Whether a routable route of `tenant_id` lists `job_id` as a replica of `service_id`'s pool.
    pub(crate) fn pool_has_replica(
        &self,
        tenant_id: TenantId,
        service_id: &str,
        job_id: JobId,
    ) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.service_hosts.get(service_id).is_some_and(|hosts| {
            hosts.iter().filter_map(|h| guard.routes.get(h)).any(|r| {
                r.tenant_id == tenant_id
                    && is_route_routable(r, &guard)
                    && matches!(
                        &r.target,
                        IngressTarget::ReplicaPool { replicas, .. }
                            if replicas.iter().any(|rep| rep.job_id == job_id)
                    )
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_route_replacing_inner(
        &self,
        tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
        exposure_mode: ExposureMode,
        mut input: TargetInput,
        cert_id: Option<u64>,
        expected_pool_version: Option<ServicePoolVersion>,
    ) -> Result<PatchUpsertOutcome, DirectoryError> {
        let host = normalize_hostname(raw_host)?;
        let pool_service_id: Option<String> = match &mut input {
            TargetInput::Full(IngressTarget::ReplicaPool {
                tenant_id: pool_tid,
                service_id,
                hold_timeout_ms,
                max_held,
                replicas,
                ..
            }) => {
                let trimmed = service_id.trim();
                if trimmed.is_empty() {
                    return Err(DirectoryError::InvalidInput(
                        "replica_pool target requires non-empty service_id".to_owned(),
                    ));
                }
                if trimmed.len() != service_id.len() {
                    *service_id = trimmed.to_owned();
                }
                if *pool_tid != tenant_id {
                    return Err(DirectoryError::Forbidden(
                        "replica_pool target tenant_id does not match route owner".to_owned(),
                    ));
                }
                if matches!(hold_timeout_ms, Some(0)) {
                    return Err(DirectoryError::InvalidInput(
                        "`hold_timeout_ms` must be greater than zero".to_owned(),
                    ));
                }
                if matches!(max_held, Some(0)) {
                    return Err(DirectoryError::InvalidInput(
                        "`max_held` must be greater than zero".to_owned(),
                    ));
                }
                for rep in replicas.iter() {
                    match &rep.address {
                        ReplicaAddress::Port(0) => {
                            return Err(DirectoryError::InvalidInput(
                                "replica `port` must be in 1..=65535".to_owned(),
                            ));
                        }
                        ReplicaAddress::Endpoint(ep) if ep.trim().is_empty() => {
                            return Err(DirectoryError::InvalidInput(
                                "replica `endpoint` must not be empty".to_owned(),
                            ));
                        }
                        _ => {}
                    }
                }
                Some(service_id.clone())
            }
            TargetInput::Full(IngressTarget::SingleJob { .. }) => None,
            TargetInput::ReplicaPoolPatch(patch) => {
                let trimmed = patch.service_id.trim();
                if trimmed.is_empty() {
                    return Err(DirectoryError::InvalidInput(
                        "replica_pool target requires non-empty service_id".to_owned(),
                    ));
                }
                if trimmed.len() != patch.service_id.len() {
                    patch.service_id = trimmed.to_owned();
                }
                if patch.tenant_id != tenant_id {
                    return Err(DirectoryError::Forbidden(
                        "replica_pool target tenant_id does not match route owner".to_owned(),
                    ));
                }
                if matches!(patch.hold_timeout_ms, Some(Some(0))) {
                    return Err(DirectoryError::InvalidInput(
                        "`hold_timeout_ms` must be greater than zero".to_owned(),
                    ));
                }
                if matches!(patch.max_held, Some(Some(0))) {
                    return Err(DirectoryError::InvalidInput(
                        "`max_held` must be greater than zero".to_owned(),
                    ));
                }
                if let Some(replicas) = &patch.replicas {
                    for rep in replicas {
                        match &rep.address {
                            ReplicaAddress::Port(0) => {
                                return Err(DirectoryError::InvalidInput(
                                    "replica `port` must be in 1..=65535".to_owned(),
                                ));
                            }
                            ReplicaAddress::Endpoint(ep) if ep.trim().is_empty() => {
                                return Err(DirectoryError::InvalidInput(
                                    "replica `endpoint` must not be empty".to_owned(),
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                Some(patch.service_id.clone())
            }
        };

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if is_reserved_control_domain(&host, &guard.reserved_domains) {
            return Err(DirectoryError::ReservedControlPlaneDomain(host));
        }
        if host == guard.apps_domain {
            return Err(DirectoryError::InvalidPlatformLabel(
                "bare apps domain cannot be bound; provide a single subdomain label".to_owned(),
            ));
        }

        let domain_kind = if is_under_domain(&host, &guard.apps_domain) {
            let suffix = format!(".{}", guard.apps_domain);
            let prefix = host.strip_suffix(&suffix).unwrap_or("");
            if prefix.contains('.') {
                return Err(DirectoryError::InvalidPlatformLabel(format!(
                    "`{host}` must be a single label under `{}` (max 63 ASCII bytes)",
                    guard.apps_domain
                )));
            }
            normalize_dns_label(prefix).map_err(DirectoryError::InvalidPlatformLabel)?;
            if prefix == "api" || prefix == "console" {
                return Err(DirectoryError::ReservedControlPlaneDomain(host));
            }
            if let Some(existing) = guard.routes.get(&host)
                && !is_admin
                && existing.tenant_id != tenant_id
            {
                return Err(DirectoryError::DomainAlreadyClaimed(host));
            }
            if !is_admin
                && guard
                    .released
                    .holder(&host, Instant::now())
                    .is_some_and(|holder| holder != tenant_id)
            {
                return Err(DirectoryError::DomainAlreadyClaimed(host));
            }
            DomainKind::PlatformWildcard
        } else {
            if !host.contains('.') {
                return Err(DirectoryError::InvalidHostname(format!(
                    "ingress hostname `{host}` must be a valid FQDN"
                )));
            }
            if let Some(domain) = guard.custom_domains.get(&host) {
                if !is_admin && domain.tenant_id != tenant_id {
                    return Err(DirectoryError::DomainAlreadyClaimed(host));
                }
                if matches!(domain.ownership, DomainOwnership::Revoked) {
                    return Err(DirectoryError::DomainRevoked(host));
                }
            } else if let Some(existing) = guard.routes.get(&host)
                && !is_admin
                && existing.tenant_id != tenant_id
            {
                return Err(DirectoryError::DomainAlreadyClaimed(host));
            }
            DomainKind::Custom
        };

        if let Some(existing) = guard.routes.get(&host)
            && existing.owner_job_id.is_some()
        {
            return Err(DirectoryError::RouteOwnedBySandbox(host));
        }

        // Enforce exclusive per-tenant ownership of `ReplicaPool.service_id` across all routes
        // so one tenant can never hijack or DoS another tenant's scale-from-zero wakeup.
        // Multiple hostnames owned by the same tenant may share a `service_id`.
        if let Some(ref service_id) = pool_service_id
            && let Some(other_hosts) = guard.service_hosts.get(service_id)
        {
            for other_host in other_hosts {
                if other_host == &host {
                    continue;
                }
                if let Some(other_route) = guard.routes.get(other_host)
                    && let IngressTarget::ReplicaPool {
                        tenant_id: other_pool_tid,
                        ..
                    } = &other_route.target
                {
                    if other_route.tenant_id != tenant_id || *other_pool_tid != tenant_id {
                        return Err(DirectoryError::Forbidden(format!(
                            "service_id `{service_id}` is already owned by another tenant"
                        )));
                    }
                    if other_route.owner_job_id.is_some() {
                        return Err(DirectoryError::RouteOwnedBySandbox(other_host.clone()));
                    }
                }
            }
        }

        let target = match input {
            TargetInput::Full(t) => t,
            TargetInput::ReplicaPoolPatch(patch) => {
                let existing = guard
                    .service_hosts
                    .get(&patch.service_id)
                    .and_then(|hosts| {
                        hosts
                            .iter()
                            .filter_map(|h| guard.routes.get(h))
                            .find(|r| r.tenant_id == tenant_id)
                    });
                if let Some(expected) = expected_pool_version {
                    let actual = ServicePoolVersion(existing.map(|r| r.version));
                    if actual != expected {
                        return Ok(PatchUpsertOutcome::StalePoolVersion);
                    }
                }
                patch.resolve(existing.map(|r| &r.target))
            }
        };

        let ver = guard.directory_version.bump(&self.version_signal);
        let now = now_unix_ms();
        let rec = IngressRouteRecord {
            hostname: host.clone(),
            tenant_id,
            domain_kind,
            exposure_mode,
            target,
            cert_id,
            owner_job_id: None,
            version: ver,
            updated_at_unix_ms: now,
        };
        let inner = &mut *guard;
        inner.released.forget(&host);
        let replaced = inner.routes.insert(host, rec.clone());
        if let Some(old) = &replaced {
            index_route(&mut inner.service_hosts, old, false);
        }
        index_route(&mut inner.service_hosts, &rec, true);
        if let IngressTarget::ReplicaPool { ref service_id, .. } = rec.target
            && let Some(siblings) = inner.service_hosts.get(service_id)
        {
            for sibling_host in siblings {
                if sibling_host != &rec.hostname
                    && let Some(sibling) = inner.routes.get_mut(sibling_host)
                {
                    sibling.target = rec.target.clone();
                    sibling.version = ver;
                    sibling.updated_at_unix_ms = now;
                }
            }
        }
        Ok(PatchUpsertOutcome::Committed(rec, replaced))
    }

    /// Delete an ingress route owned by `tenant_id` (or any route if `is_admin`).
    pub fn delete_route(
        &self,
        tenant_id: TenantId,
        is_admin: bool,
        raw_host: &str,
    ) -> Result<Option<IngressRouteRecord>, DirectoryError> {
        let host = normalize_hostname(raw_host)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = guard.routes.get(&host) else {
            return Ok(None);
        };
        if !is_admin && existing.tenant_id != tenant_id {
            return Err(DirectoryError::Forbidden(format!(
                "route for `{host}` belongs to another tenant"
            )));
        }
        if existing.owner_job_id.is_some() {
            return Err(DirectoryError::RouteOwnedBySandbox(host));
        }
        let removed = remove_route_locked(&mut guard, &host);
        let ver = guard.directory_version.bump(&self.version_signal);
        // Tombstone: a verified custom domain whose route is deleted needs fresh proof before
        // anyone (its old owner included) can route it again, so a dangling CNAME is inert.
        if removed
            .as_ref()
            .is_some_and(|r| r.domain_kind == DomainKind::Custom)
            && let Some(domain) = guard.custom_domains.get_mut(&host)
            && matches!(domain.ownership, DomainOwnership::Verified { .. })
        {
            domain.ownership = DomainOwnership::Revoked;
            domain.version = ver;
            domain.updated_at_unix_ms = now_unix_ms();
            guard.acme_http01.retain(|(h, _), _| h != &host);
        }
        Ok(removed)
    }

    /// Get or create the tunnel route owned by `job_id` for `port`.
    ///
    /// Lock order: `IngressDirectory::inner` -> `ServiceTokenStore::inner` -> `VersionSignal`.
    /// Because the derived token hash is installed before the route is published under the
    /// same write lock, a concurrent caller seeing `Existing` is guaranteed the token record
    /// already exists, and a token-store failure leaves the directory untouched.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn put_job_tunnel(
        &self,
        job_id: JobId,
        tenant_id: TenantId,
        network_id: u64,
        port: u16,
        auth_mode: ServiceAuthMode,
        has_placement: bool,
        token_key: &ring::hmac::Key,
        service_tokens: &ServiceTokenStore,
    ) -> Result<JobTunnelCreateOutcome, JobTunnelError> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.job_tunnels.get(&job_id).and_then(|m| m.get(&port))
            && let Some(rec) = guard.routes.get(&entry.hostname)
            && let IngressTarget::ReplicaPool {
                service_id,
                auth_mode: existing_mode,
                ..
            } = &rec.target
        {
            if *existing_mode != auth_mode {
                return Err(JobTunnelError::AuthModeConflict {
                    tunnel_id: entry.tunnel_id,
                    auth_mode: *existing_mode,
                });
            }
            return Ok(JobTunnelCreateOutcome::Existing(JobTunnelRecord {
                tunnel_id: entry.tunnel_id,
                hostname: rec.hostname.clone(),
                service_id: service_id.clone(),
                tenant_id: rec.tenant_id,
                port,
                auth_mode: *existing_mode,
                generation: entry.generation,
                created_at_unix_ms: entry.created_at_unix_ms,
            }));
        }

        if guard.job_tunnels.get(&job_id).map_or(0, BTreeMap::len) >= MAX_TUNNELS_PER_JOB {
            return Err(JobTunnelError::TooManyTunnelsPerJob);
        }
        if guard.total_tunnels >= guard.max_tunnels_total {
            return Err(JobTunnelError::TooManyTunnelsTotal(guard.max_tunnels_total));
        }

        let now = Instant::now();
        let mut chosen: Option<(String, String)> = None;
        for _ in 0..MAX_TUNNEL_LABEL_ATTEMPTS {
            let mut raw = [0u8; TUNNEL_LABEL_LEN];
            fill_random_bytes(&mut raw).map_err(JobTunnelError::RngFailed)?;
            let mut label = String::with_capacity(TUNNEL_LABEL_LEN);
            for b in raw {
                label.push(BASE32_LOWER[(b & 0x1f) as usize] as char);
            }
            let host = format!("{label}.{}", guard.apps_domain);
            let service_id = format!("tunnel-{label}");
            if !guard.routes.contains_key(&host)
                && guard.released.holder(&host, now).is_none()
                && !guard.service_hosts.contains_key(&service_id)
                && !is_reserved_control_domain(&host, &guard.reserved_domains)
            {
                chosen = Some((host, service_id));
                break;
            }
        }
        let Some((host, service_id)) = chosen else {
            return Err(JobTunnelError::RngFailed(
                "failed to allocate unique tunnel hostname".to_owned(),
            ));
        };

        let mut tunnel_id = [0u8; 16];
        fill_random_bytes(&mut tunnel_id).map_err(JobTunnelError::RngFailed)?;
        let generation = 1u64;
        let created_at_unix_ms = now_unix_ms();

        if auth_mode == ServiceAuthMode::BearerToken {
            let (token_id, token) =
                crate::tunnels::derive_tunnel_token(token_key, &tunnel_id, generation);
            service_tokens
                .set_derived_service_token(tenant_id, &service_id, &token_id, &token, "tunnel")
                .map_err(JobTunnelError::ServiceAuth)?;
        }

        let replicas = if has_placement {
            vec![ReplicaEndpoint {
                job_id,
                address: ReplicaAddress::Port(port),
                state: ReplicaState::Ready,
                reported_load_score: 0,
            }]
        } else {
            Vec::new()
        };

        let ver = guard.directory_version.bump(&self.version_signal);
        let rec = IngressRouteRecord {
            hostname: host.clone(),
            tenant_id,
            domain_kind: DomainKind::PlatformWildcard,
            exposure_mode: ExposureMode::SharedProxy,
            target: IngressTarget::ReplicaPool {
                service_id: service_id.clone(),
                tenant_id,
                network_id,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: false,
                drain_timeout_ms: 10_000,
                hold_timeout_ms: None,
                max_held: None,
                replicas,
                auth_mode,
            },
            cert_id: None,
            owner_job_id: Some(job_id),
            version: ver,
            updated_at_unix_ms: created_at_unix_ms,
        };
        let inner = &mut *guard;
        inner.released.forget(&host);
        index_route(&mut inner.service_hosts, &rec, true);
        inner.routes.insert(host.clone(), rec);
        inner.job_tunnels.entry(job_id).or_default().insert(
            port,
            StoredJobTunnel {
                hostname: host.clone(),
                tunnel_id,
                generation,
                created_at_unix_ms,
            },
        );
        inner.total_tunnels += 1;

        Ok(JobTunnelCreateOutcome::Created(JobTunnelRecord {
            tunnel_id,
            hostname: host,
            service_id,
            tenant_id,
            port,
            auth_mode,
            generation,
            created_at_unix_ms,
        }))
    }

    /// Return the single tunnel currently owned by `job_id` for `port`, if any.
    pub(crate) fn get_job_tunnel(&self, job_id: JobId, port: u16) -> Option<JobTunnelRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let entry = guard.job_tunnels.get(&job_id)?.get(&port)?;
        let rec = guard.routes.get(&entry.hostname)?;
        let IngressTarget::ReplicaPool {
            service_id,
            auth_mode,
            ..
        } = &rec.target
        else {
            return None;
        };
        Some(JobTunnelRecord {
            tunnel_id: entry.tunnel_id,
            hostname: rec.hostname.clone(),
            service_id: service_id.clone(),
            tenant_id: rec.tenant_id,
            port,
            auth_mode: *auth_mode,
            generation: entry.generation,
            created_at_unix_ms: entry.created_at_unix_ms,
        })
    }

    /// Return all tunnels currently owned by `job_id`, ordered by ascending port.
    pub(crate) fn list_job_tunnels(&self, job_id: JobId) -> Vec<JobTunnelRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let Some(ports) = guard.job_tunnels.get(&job_id) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(ports.len());
        for (&port, entry) in ports {
            if let Some(rec) = guard.routes.get(&entry.hostname)
                && let IngressTarget::ReplicaPool {
                    service_id,
                    auth_mode,
                    ..
                } = &rec.target
            {
                out.push(JobTunnelRecord {
                    tunnel_id: entry.tunnel_id,
                    hostname: rec.hostname.clone(),
                    service_id: service_id.clone(),
                    tenant_id: rec.tenant_id,
                    port,
                    auth_mode: *auth_mode,
                    generation: entry.generation,
                    created_at_unix_ms: entry.created_at_unix_ms,
                });
            }
        }
        out
    }

    /// Delete one tunnel owned by `job_id` for `port` (optionally guarded by `expected_tunnel_id`),
    /// revoking its tokens atomically under `IngressDirectory::inner -> ServiceTokenStore::inner
    /// -> RouterTokenStore::inner`. Returns `true` iff a tunnel was removed.
    pub(crate) fn delete_job_tunnel(
        &self,
        job_id: JobId,
        port: u16,
        expected_tunnel_id: Option<&str>,
        service_tokens: &ServiceTokenStore,
        router_tokens: &RouterTokenStore,
    ) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.job_tunnels.get(&job_id).and_then(|m| m.get(&port)) else {
            return false;
        };
        if let Some(want) = expected_tunnel_id
            && encode_hex(&entry.tunnel_id) != want
        {
            return false;
        }
        let host = {
            let Some(ports) = guard.job_tunnels.get_mut(&job_id) else {
                return false;
            };
            let Some(removed_entry) = ports.remove(&port) else {
                return false;
            };
            if ports.is_empty() {
                guard.job_tunnels.remove(&job_id);
            }
            guard.total_tunnels = guard.total_tunnels.saturating_sub(1);
            removed_entry.hostname
        };
        if let Some(rec) = remove_route_locked(&mut guard, &host) {
            if let IngressTarget::ReplicaPool { service_id, .. } = &rec.target {
                service_tokens.revoke_service(rec.tenant_id, service_id);
                router_tokens.revoke_all_for_service(rec.tenant_id, service_id);
            }
            guard.directory_version.bump(&self.version_signal);
            return true;
        }
        false
    }

    /// Rotate the derived token of `(job_id, port)` matching `expected_tunnel_id` from
    /// `from_generation` to `from_generation + 1`. Idempotent when already at `from_generation + 1`.
    ///
    /// Lock order: `IngressDirectory::inner` -> `ServiceTokenStore::inner`.
    pub(crate) fn rotate_job_tunnel(
        &self,
        job_id: JobId,
        port: u16,
        expected_tunnel_id: &str,
        from_generation: u64,
        token_key: &ring::hmac::Key,
        service_tokens: &ServiceTokenStore,
    ) -> Result<JobTunnelRecord, JobTunnelRotateError> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some((hostname, tunnel_id, cur_gen, created_at_unix_ms)) = guard
            .job_tunnels
            .get(&job_id)
            .and_then(|m| m.get(&port))
            .map(|e| {
                (
                    e.hostname.clone(),
                    e.tunnel_id,
                    e.generation,
                    e.created_at_unix_ms,
                )
            })
        else {
            return Err(JobTunnelRotateError::NotFound);
        };
        if encode_hex(&tunnel_id) != expected_tunnel_id {
            return Err(JobTunnelRotateError::NotFound);
        }
        let Some((service_id, tenant_id, auth_mode)) =
            guard.routes.get(&hostname).and_then(|rec| {
                if let IngressTarget::ReplicaPool {
                    service_id,
                    auth_mode,
                    ..
                } = &rec.target
                {
                    Some((service_id.clone(), rec.tenant_id, *auth_mode))
                } else {
                    None
                }
            })
        else {
            return Err(JobTunnelRotateError::NotFound);
        };

        if auth_mode != ServiceAuthMode::BearerToken {
            return Err(JobTunnelRotateError::NotTokenAuth);
        }

        if from_generation.checked_add(1) == Some(cur_gen) {
            return Ok(JobTunnelRecord {
                tunnel_id,
                hostname,
                service_id,
                tenant_id,
                port,
                auth_mode,
                generation: cur_gen,
                created_at_unix_ms,
            });
        }

        if cur_gen != from_generation {
            return Err(JobTunnelRotateError::GenerationConflict {
                tunnel_id,
                current_generation: cur_gen,
            });
        }
        let Some(next_gen) = from_generation.checked_add(1) else {
            return Err(JobTunnelRotateError::GenerationConflict {
                tunnel_id,
                current_generation: cur_gen,
            });
        };

        let (token_id, token) =
            crate::tunnels::derive_tunnel_token(token_key, &tunnel_id, next_gen);
        service_tokens
            .set_derived_service_token(tenant_id, &service_id, &token_id, &token, "tunnel")
            .map_err(JobTunnelRotateError::ServiceAuth)?;

        if let Some(entry) = guard
            .job_tunnels
            .get_mut(&job_id)
            .and_then(|m| m.get_mut(&port))
        {
            entry.generation = next_gen;
        }
        if let Some(rec) = guard.routes.get_mut(&hostname) {
            rec.updated_at_unix_ms = now_unix_ms();
        }

        Ok(JobTunnelRecord {
            tunnel_id,
            hostname,
            service_id,
            tenant_id,
            port,
            auth_mode,
            generation: next_gen,
            created_at_unix_ms,
        })
    }

    /// Snapshot the set of jobs that currently own at least one tunnel route.
    pub(crate) fn tunnel_owner_jobs(&self) -> Vec<JobId> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.job_tunnels.keys().copied().collect()
    }

    /// Reconcile the member list of every tunnel owned by `job_id`.
    ///
    /// `live_placement_network_id` is `Some(net_id)` when the job is live with a placement
    /// (zero falls back to the route's tenant id) and `None` when the job is pending or
    /// stopped (`Moved`). Bumps `directory_version` once iff at least one route changed.
    pub(crate) fn sync_job_tunnel_members(
        &self,
        job_id: JobId,
        live_placement_network_id: Option<u64>,
    ) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(ports) = guard.job_tunnels.get(&job_id) else {
            return false;
        };
        let entries: Vec<(u16, String)> = ports
            .iter()
            .map(|(&p, e)| (p, e.hostname.clone()))
            .collect();

        let mut updates: Vec<(String, u64, Vec<ReplicaEndpoint>)> = Vec::new();
        for (port, host) in entries {
            let Some(rec) = guard.routes.get(&host) else {
                continue;
            };
            let IngressTarget::ReplicaPool {
                network_id: cur_net,
                replicas: cur_replicas,
                ..
            } = &rec.target
            else {
                continue;
            };
            let desired_replicas = if live_placement_network_id.is_some() {
                vec![ReplicaEndpoint {
                    job_id,
                    address: ReplicaAddress::Port(port),
                    state: ReplicaState::Ready,
                    reported_load_score: 0,
                }]
            } else {
                Vec::new()
            };
            let desired_net = match live_placement_network_id {
                Some(0) => rec.tenant_id,
                Some(nid) => nid,
                None => *cur_net,
            };
            if *cur_replicas != desired_replicas || *cur_net != desired_net {
                updates.push((host, desired_net, desired_replicas));
            }
        }

        if updates.is_empty() {
            return false;
        }

        let ver = guard.directory_version.bump(&self.version_signal);
        let now = now_unix_ms();
        for (host, desired_net, desired_replicas) in updates {
            if let Some(rec) = guard.routes.get_mut(&host) {
                if let IngressTarget::ReplicaPool {
                    network_id,
                    replicas,
                    ..
                } = &mut rec.target
                {
                    *network_id = desired_net;
                    *replicas = desired_replicas;
                }
                rec.version = ver;
                rec.updated_at_unix_ms = now;
            }
        }
        true
    }

    /// Delete every tunnel route owned by `job_id`, revoking their tokens atomically under
    /// `IngressDirectory::inner -> ServiceTokenStore::inner -> RouterTokenStore::inner`,
    /// releasing their labels, and bumping `directory_version` once iff at least one route
    /// was removed.
    pub(crate) fn delete_all_job_tunnels(
        &self,
        job_id: JobId,
        service_tokens: &ServiceTokenStore,
        router_tokens: &RouterTokenStore,
    ) -> usize {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(ports) = guard.job_tunnels.remove(&job_id) else {
            return 0;
        };
        guard.total_tunnels = guard.total_tunnels.saturating_sub(ports.len());
        let mut removed = 0usize;
        for (_port, entry) in ports {
            if let Some(rec) = remove_route_locked(&mut guard, &entry.hostname) {
                if let IngressTarget::ReplicaPool { service_id, .. } = &rec.target {
                    service_tokens.revoke_service(rec.tenant_id, service_id);
                    router_tokens.revoke_all_for_service(rec.tenant_id, service_id);
                }
                removed += 1;
            }
        }
        if removed > 0 {
            guard.directory_version.bump(&self.version_signal);
        }
        removed
    }

    /// Whether any route currently backing `service_id` is owned by a sandbox job.
    pub fn is_job_owned_service(&self, service_id: &str) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let Some(hosts) = guard.service_hosts.get(service_id.trim()) else {
            return false;
        };
        hosts
            .iter()
            .filter_map(|h| guard.routes.get(h))
            .any(|r| r.owner_job_id.is_some())
    }

    /// Owner, effective auth mode, `directory_version`, and whether any backing route is
    /// owned by a sandbox job.
    pub(crate) fn service_auth_details(
        &self,
        service_id: &str,
    ) -> Option<(TenantId, ServiceAuthMode, u64, bool)> {
        let sid = service_id.trim();
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let (owner, mode) = effective_service_auth(&guard, sid)?;
        let is_job_owned = guard.service_hosts.get(sid).is_some_and(|hosts| {
            hosts
                .iter()
                .filter_map(|h| guard.routes.get(h))
                .any(|r| r.owner_job_id.is_some())
        });
        Some((owner, mode, guard.directory_version.get(), is_job_owned))
    }

    /// Owner, effective auth mode and `directory_version` of a replica-pool service, over every
    /// route naming it. `None` if no route does or if routes disagree on the owner. The service
    /// is public only if every one of its routes says so.
    pub fn service_auth(&self, service_id: &str) -> Option<(TenantId, ServiceAuthMode, u64)> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        effective_service_auth(&guard, service_id.trim())
            .map(|(owner, mode)| (owner, mode, guard.directory_version.get()))
    }

    /// Fail-closed SNI hostname lookup consumed by `rvisor-infra-edge`.
    ///
    /// - Normalizes `raw_host` to lowercase ASCII.
    /// - Always rejects reserved control domains (`api.*`, `console.*`).
    /// - For custom domains, FAILS CLOSED unless [`DomainOwnership::Verified`] matches
    ///   the route's owning tenant.
    /// - Always returns the current monotonic `directory_version` for cache invalidation.
    pub fn lookup(&self, raw_host: &str) -> IngressLookupOutcome {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let dir_ver = guard.directory_version.get();

        let Ok(host) = normalize_hostname(raw_host) else {
            return IngressLookupOutcome::InvalidHostname {
                directory_version: dir_ver,
            };
        };

        if is_reserved_control_domain(&host, &guard.reserved_domains) {
            return IngressLookupOutcome::ReservedDomain {
                hostname: host,
                directory_version: dir_ver,
            };
        }

        let Some(route) = guard.routes.get(&host) else {
            // Even when no route exists yet, surface explicit revoked/pending status if known.
            if let Some(domain) = guard.custom_domains.get(&host) {
                match domain.ownership {
                    DomainOwnership::Revoked => {
                        return IngressLookupOutcome::BlockedRevoked {
                            hostname: host,
                            directory_version: dir_ver,
                        };
                    }
                    DomainOwnership::PendingOwnership { .. } => {
                        return IngressLookupOutcome::BlockedUnverified {
                            hostname: host,
                            directory_version: dir_ver,
                            reason: "domain_pending_ownership",
                        };
                    }
                    DomainOwnership::Verified { .. } => {}
                }
            }
            return IngressLookupOutcome::NotFound {
                hostname: host,
                directory_version: dir_ver,
            };
        };

        match route.domain_kind {
            DomainKind::PlatformWildcard => {
                let (cert_tenant_id, cert_id) = match route.cert_id {
                    Some(cid) => (route.tenant_id, cid),
                    None => (
                        PLATFORM_WILDCARD_TENANT_ID,
                        guard
                            .active_wildcard_cert_id
                            .unwrap_or(PLATFORM_WILDCARD_CERT_ID),
                    ),
                };
                IngressLookupOutcome::Resolved(IngressLookupRecord {
                    hostname: host,
                    directory_version: dir_ver,
                    tenant_id: route.tenant_id,
                    domain_kind: DomainKind::PlatformWildcard,
                    exposure_mode: route.exposure_mode,
                    target: route.target.clone(),
                    cert_id,
                    cert_tenant_id,
                    ownership: None,
                })
            }
            DomainKind::Custom => {
                let Some(domain) = guard.custom_domains.get(&host) else {
                    return IngressLookupOutcome::BlockedUnverified {
                        hostname: host,
                        directory_version: dir_ver,
                        reason: "domain_not_registered",
                    };
                };
                match &domain.ownership {
                    DomainOwnership::PendingOwnership { .. } => {
                        IngressLookupOutcome::BlockedUnverified {
                            hostname: host,
                            directory_version: dir_ver,
                            reason: "domain_pending_ownership",
                        }
                    }
                    DomainOwnership::Revoked => IngressLookupOutcome::BlockedRevoked {
                        hostname: host,
                        directory_version: dir_ver,
                    },
                    DomainOwnership::Verified { tenant_id, .. } => {
                        if *tenant_id != route.tenant_id {
                            return IngressLookupOutcome::BlockedUnverified {
                                hostname: host,
                                directory_version: dir_ver,
                                reason: "domain_owner_mismatch",
                            };
                        }
                        IngressLookupOutcome::Resolved(IngressLookupRecord {
                            hostname: host,
                            directory_version: dir_ver,
                            tenant_id: route.tenant_id,
                            domain_kind: DomainKind::Custom,
                            exposure_mode: route.exposure_mode,
                            target: route.target.clone(),
                            cert_id: route.cert_id.unwrap_or(0),
                            cert_tenant_id: route.tenant_id,
                            ownership: Some(domain.ownership.clone()),
                        })
                    }
                }
            }
        }
    }

    /// Look up a currently routable [`IngressTarget::ReplicaPool`] route by `service_id`.
    ///
    /// Enforces the exact same fail-closed custom-domain verification and reserved-domain
    /// checks as [`Self::lookup`]. When `preferred_hostname` is provided, only that
    /// normalized hostname is matched. When `preferred_hostname` is `None`, fails closed
    /// if routes owned by more than one distinct tenant ever match `service_id`, and only
    /// prefers a route with a `Ready` replica whose endpoint parses as a valid `SocketAddr`.
    pub fn lookup_service(
        &self,
        service_id: &str,
        preferred_hostname: Option<&str>,
    ) -> IngressServiceLookup {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let dir_ver = guard.directory_version.get();
        let service_id = service_id.trim();
        if service_id.is_empty() {
            return IngressServiceLookup::NotFound {
                directory_version: dir_ver,
            };
        }

        let matches_service = |route: &IngressRouteRecord| -> bool {
            is_route_routable(route, &guard)
                && matches!(
                    &route.target,
                    IngressTarget::ReplicaPool { service_id: sid, .. } if sid == service_id
                )
        };

        if let Some(raw_host) = preferred_hostname {
            let Ok(host) = normalize_hostname(raw_host) else {
                return IngressServiceLookup::NotFound {
                    directory_version: dir_ver,
                };
            };
            if let Some(route) = guard.routes.get(&host)
                && matches_service(route)
            {
                return IngressServiceLookup::Found {
                    route: Box::new(route.clone()),
                    directory_version: dir_ver,
                };
            }
            return IngressServiceLookup::NotFound {
                directory_version: dir_ver,
            };
        }

        let mut owner_tenant: Option<TenantId> = None;
        let mut ready_match: Option<&IngressRouteRecord> = None;
        let mut fallback: Option<&IngressRouteRecord> = None;

        for route in guard.routes.values() {
            if !matches_service(route) {
                continue;
            }
            match owner_tenant {
                None => owner_tenant = Some(route.tenant_id),
                Some(prev_tid) if prev_tid != route.tenant_id => {
                    return IngressServiceLookup::NotFound {
                        directory_version: dir_ver,
                    };
                }
                Some(_) => {}
            }
            if ready_match.is_none()
                && let IngressTarget::ReplicaPool { replicas, .. } = &route.target
                && replicas.iter().any(|r| {
                    r.state == ReplicaState::Ready
                        && r.address
                            .as_endpoint()
                            .is_some_and(|ep| ep.parse::<SocketAddr>().is_ok())
                })
            {
                ready_match = Some(route);
            }
            if fallback.is_none() {
                fallback = Some(route);
            }
        }

        match ready_match.or(fallback) {
            Some(route) => IngressServiceLookup::Found {
                route: Box::new(route.clone()),
                directory_version: dir_ver,
            },
            None => IngressServiceLookup::NotFound {
                directory_version: dir_ver,
            },
        }
    }
}

fn is_route_routable(route: &IngressRouteRecord, guard: &IngressDirectoryInner) -> bool {
    if is_reserved_control_domain(&route.hostname, &guard.reserved_domains) {
        return false;
    }
    match route.domain_kind {
        DomainKind::PlatformWildcard => true,
        DomainKind::Custom => guard
            .custom_domains
            .get(&route.hostname)
            .is_some_and(|domain| {
                matches!(
                    domain.ownership,
                    DomainOwnership::Verified { tenant_id, .. } if tenant_id == route.tenant_id
                )
            }),
    }
}

// ============================================================================
// 3. Certificate Key Source (Issue #105)
// ============================================================================

/// Opaque private key bytes whose `Debug` and `Display` implementations ALWAYS redact
/// the key material so secrets can never leak into logs, traces, or JSON output.
#[derive(Clone, Eq, PartialEq)]
pub struct PrivateKeyBytes(Vec<u8>);

impl PrivateKeyBytes {
    /// Wrap raw private key bytes (PEM or DER).
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// Access the raw private key bytes (for authorized remote-signer caches only).
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for PrivateKeyBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted-private-key>")
    }
}

impl fmt::Display for PrivateKeyBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted-private-key>")
    }
}

/// Public certificate metadata safe for API responses and dashboards (contains NO private key).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CertificateMetadata {
    pub tenant_id: TenantId,
    pub cert_id: u64,
    pub hostname: Option<String>,
    pub is_wildcard: bool,
    pub cert_chain_pem: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: Option<u64>,
}

/// Full certificate + private key bundle returned ONLY to authorized worker/proxy remote signers.
///
/// `Debug` redacts `private_key` automatically via [`PrivateKeyBytes`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CertificateMaterial {
    pub tenant_id: TenantId,
    pub cert_id: u64,
    pub hostname: Option<String>,
    pub is_wildcard: bool,
    pub cert_chain_pem: String,
    pub private_key: PrivateKeyBytes,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: Option<u64>,
}

impl CertificateMaterial {
    /// Project to public metadata without private key bytes.
    pub fn metadata(&self) -> CertificateMetadata {
        CertificateMetadata {
            tenant_id: self.tenant_id,
            cert_id: self.cert_id,
            hostname: self.hostname.clone(),
            is_wildcard: self.is_wildcard,
            cert_chain_pem: self.cert_chain_pem.clone(),
            created_at_unix_ms: self.created_at_unix_ms,
            expires_at_unix_ms: self.expires_at_unix_ms,
        }
    }
}

#[derive(Default)]
struct CertStoreInner {
    by_key: BTreeMap<(TenantId, u64), CertificateMaterial>,
    /// Keyed strictly by `(tenant_id, normalized_hostname) -> cert_id` so one tenant
    /// can never overwrite or shadow another tenant's certificate index entry (B6).
    by_hostname: HashMap<(TenantId, String), u64>,
}

/// Thread-safe certificate & private key source keyed by `(tenant_id, cert_id)` (Issue #105).
///
/// Private key material is handed out ONLY via authorized signer lookups and is never
/// persisted into warden snapshots or returned on public/tenant metadata endpoints.
#[derive(Clone, Default)]
pub struct CertificateKeySource {
    inner: Arc<RwLock<CertStoreInner>>,
}

impl fmt::Debug for CertificateKeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.inner.read().map(|g| g.by_key.len()).unwrap_or(0);
        f.debug_struct("CertificateKeySource")
            .field("cert_count", &count)
            .finish()
    }
}

impl CertificateKeySource {
    /// Construct an empty certificate key source.
    pub fn new() -> Self {
        Self::default()
    }

    /// Store or update a certificate + private key keyed by `(tenant_id, cert_id)`.
    #[allow(clippy::too_many_arguments)]
    pub fn store_certificate(
        &self,
        tenant_id: TenantId,
        cert_id: u64,
        hostname: Option<&str>,
        is_wildcard: bool,
        cert_chain_pem: String,
        private_key: PrivateKeyBytes,
        expires_at_unix_ms: Option<u64>,
    ) -> Result<CertificateMetadata, DirectoryError> {
        if cert_id == 0 {
            return Err(DirectoryError::InvalidInput(
                "cert_id must be non-zero".to_owned(),
            ));
        }
        if cert_chain_pem.trim().is_empty() {
            return Err(DirectoryError::InvalidInput(
                "cert_chain_pem must not be empty".to_owned(),
            ));
        }
        if private_key.is_empty() {
            return Err(DirectoryError::InvalidInput(
                "private_key must not be empty".to_owned(),
            ));
        }

        let normalized_host = match hostname {
            Some(raw) if !raw.trim().is_empty() => {
                let cleaned = raw.trim();
                if let Some(wild_base) = cleaned.strip_prefix("*.") {
                    if tenant_id != PLATFORM_WILDCARD_TENANT_ID {
                        return Err(DirectoryError::Forbidden(
                            "wildcard certificates may only be stored under the platform wildcard tenant"
                                .to_owned(),
                        ));
                    }
                    let base = normalize_hostname(wild_base)?;
                    Some(format!("*.{base}"))
                } else {
                    Some(normalize_hostname(cleaned)?)
                }
            }
            _ => None,
        };

        if is_wildcard && tenant_id != PLATFORM_WILDCARD_TENANT_ID {
            return Err(DirectoryError::Forbidden(
                "wildcard certificates may only be stored under the platform wildcard tenant"
                    .to_owned(),
            ));
        }

        let material = CertificateMaterial {
            tenant_id,
            cert_id,
            hostname: normalized_host.clone(),
            is_wildcard,
            cert_chain_pem,
            private_key,
            created_at_unix_ms: now_unix_ms(),
            expires_at_unix_ms,
        };
        let meta = material.metadata();

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        // Clean up any previous hostname index entry owned by this `(tenant_id, cert_id)` (B6).
        let prev_host = guard
            .by_key
            .get(&(tenant_id, cert_id))
            .and_then(|prev| prev.hostname.clone());
        if let Some(prev_host) = prev_host
            && guard.by_hostname.get(&(tenant_id, prev_host.clone())) == Some(&cert_id)
        {
            guard.by_hostname.remove(&(tenant_id, prev_host));
        }
        guard.by_key.insert((tenant_id, cert_id), material);
        if let Some(h) = normalized_host {
            guard.by_hostname.insert((tenant_id, h), cert_id);
        }
        Ok(meta)
    }

    /// Store the platform wildcard certificate (`*.<apps-domain>`).
    pub fn store_wildcard_certificate(
        &self,
        cert_id: u64,
        apps_domain: &str,
        cert_chain_pem: String,
        private_key: PrivateKeyBytes,
        expires_at_unix_ms: Option<u64>,
    ) -> Result<CertificateMetadata, DirectoryError> {
        let base = normalize_hostname(apps_domain)?;
        let pattern = format!("*.{base}");
        self.store_certificate(
            PLATFORM_WILDCARD_TENANT_ID,
            cert_id,
            Some(&pattern),
            true,
            cert_chain_pem,
            private_key,
            expires_at_unix_ms,
        )
    }

    /// Store an ACME-issued leaf certificate for a custom tenant domain ONLY if the domain
    /// is currently [`DomainOwnership::Verified`] for `tenant_id` in `directory`.
    #[allow(clippy::too_many_arguments)]
    pub fn store_verified_custom_cert(
        &self,
        directory: &IngressDirectory,
        tenant_id: TenantId,
        cert_id: u64,
        raw_host: &str,
        cert_chain_pem: String,
        private_key: PrivateKeyBytes,
        expires_at_unix_ms: Option<u64>,
    ) -> Result<CertificateMetadata, DirectoryError> {
        let host = normalize_hostname(raw_host)?;
        let Some(domain) = directory.get_custom_domain(&host) else {
            return Err(DirectoryError::DomainNotVerified(host));
        };
        match domain.ownership {
            DomainOwnership::Verified {
                tenant_id: owner, ..
            } if owner == tenant_id => {}
            DomainOwnership::Revoked => return Err(DirectoryError::DomainRevoked(host)),
            _ => return Err(DirectoryError::DomainNotVerified(host)),
        }
        self.store_certificate(
            tenant_id,
            cert_id,
            Some(&host),
            false,
            cert_chain_pem,
            private_key,
            expires_at_unix_ms,
        )
    }

    /// Return the active platform wildcard `cert_id` stored for `*.<apps_domain>`, if any.
    pub fn active_wildcard_cert_id(&self, apps_domain: &str) -> Option<u64> {
        let base = normalize_hostname(apps_domain).ok()?;
        let wild = format!("*.{base}");
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let &cid = guard
            .by_hostname
            .get(&(PLATFORM_WILDCARD_TENANT_ID, wild))?;
        let mat = guard.by_key.get(&(PLATFORM_WILDCARD_TENANT_ID, cid))?;
        if mat.tenant_id == PLATFORM_WILDCARD_TENANT_ID && mat.is_wildcard {
            Some(cid)
        } else {
            None
        }
    }

    /// Public non-secret metadata lookup for `(tenant_id, cert_id)`.
    pub fn get_metadata(&self, tenant_id: TenantId, cert_id: u64) -> Option<CertificateMetadata> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_key
            .get(&(tenant_id, cert_id))
            .map(CertificateMaterial::metadata)
    }

    /// List public certificate metadata owned by `tenant_id`.
    pub fn list_metadata_for_tenant(&self, tenant_id: TenantId) -> Vec<CertificateMetadata> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_key
            .iter()
            .filter(|((tid, _), _)| *tid == tenant_id)
            .map(|(_, m)| m.metadata())
            .collect()
    }

    /// Fetch certificate + private key material strictly for an authorized worker/proxy signer.
    pub fn fetch_for_signer(
        &self,
        authorized_signer: bool,
        tenant_id: TenantId,
        cert_id: u64,
    ) -> Result<CertificateMaterial, DirectoryError> {
        if !authorized_signer {
            return Err(DirectoryError::UnauthorizedSigner);
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_key
            .get(&(tenant_id, cert_id))
            .cloned()
            .ok_or(DirectoryError::CertificateNotFound { tenant_id, cert_id })
    }

    /// Resolve certificate + private key for an SNI hostname strictly for an authorized signer,
    /// failing closed on unverified or revoked custom domains and strictly enforcing tenant
    /// ownership (`mat.tenant_id == lookup.cert_tenant_id`, B6).
    pub fn fetch_for_sni_signer(
        &self,
        authorized_signer: bool,
        directory: &IngressDirectory,
        raw_host: &str,
    ) -> Result<CertificateMaterial, DirectoryError> {
        if !authorized_signer {
            return Err(DirectoryError::UnauthorizedSigner);
        }
        let lookup = match directory.lookup(raw_host) {
            IngressLookupOutcome::Resolved(rec) => rec,
            IngressLookupOutcome::BlockedRevoked { hostname, .. } => {
                return Err(DirectoryError::DomainRevoked(hostname));
            }
            IngressLookupOutcome::BlockedUnverified { hostname, .. } => {
                return Err(DirectoryError::DomainNotVerified(hostname));
            }
            IngressLookupOutcome::ReservedDomain { hostname, .. } => {
                return Err(DirectoryError::ReservedControlPlaneDomain(hostname));
            }
            IngressLookupOutcome::InvalidHostname { .. } => {
                return Err(DirectoryError::InvalidHostname(raw_host.to_owned()));
            }
            IngressLookupOutcome::NotFound { hostname, .. } => {
                return Err(DirectoryError::DomainNotFound(hostname));
            }
        };

        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if lookup.domain_kind == DomainKind::PlatformWildcard
            && lookup.cert_tenant_id == PLATFORM_WILDCARD_TENANT_ID
        {
            if let Some(explicit_cid) = directory.explicit_wildcard_cert_id()
                && let Some(mat) = guard
                    .by_key
                    .get(&(PLATFORM_WILDCARD_TENANT_ID, explicit_cid))
                && mat.tenant_id == PLATFORM_WILDCARD_TENANT_ID
                && mat.is_wildcard
            {
                return Ok(mat.clone());
            }
            let wild = format!("*.{}", directory.apps_domain());
            if let Some(&cid) = guard.by_hostname.get(&(PLATFORM_WILDCARD_TENANT_ID, wild))
                && let Some(mat) = guard.by_key.get(&(PLATFORM_WILDCARD_TENANT_ID, cid))
                && mat.tenant_id == PLATFORM_WILDCARD_TENANT_ID
                && mat.is_wildcard
            {
                return Ok(mat.clone());
            }
        }
        if lookup.cert_id != 0
            && let Some(mat) = guard.by_key.get(&(lookup.cert_tenant_id, lookup.cert_id))
            && mat.tenant_id == lookup.cert_tenant_id
        {
            return Ok(mat.clone());
        }
        if let Some(&cid) = guard
            .by_hostname
            .get(&(lookup.cert_tenant_id, lookup.hostname.clone()))
            && let Some(mat) = guard.by_key.get(&(lookup.cert_tenant_id, cid))
            && mat.tenant_id == lookup.cert_tenant_id
        {
            return Ok(mat.clone());
        }
        Err(DirectoryError::CertificateNotFound {
            tenant_id: lookup.cert_tenant_id,
            cert_id: lookup.cert_id,
        })
    }
}

// ============================================================================
// Hostname / DNS Label Validation & Normalization Helpers
// ============================================================================

/// Normalize and validate a single ASCII DNS label (`1..=63` bytes, `[a-z0-9-]`, no leading/trailing `-`).
pub fn normalize_dns_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("label must not be empty".to_owned());
    }
    if trimmed.len() > MAX_DNS_LABEL_LEN {
        return Err(format!(
            "label `{trimmed}` exceeds maximum {MAX_DNS_LABEL_LEN} ASCII bytes"
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return Err(format!("label `{trimmed}` must not start or end with `-`"));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(format!("label `{trimmed}` contains invalid DNS characters"));
    }
    Ok(lower)
}

/// Normalize and validate a lowercase ASCII SNI hostname (strips optional single trailing root `.`).
pub fn normalize_hostname(raw: &str) -> Result<String, DirectoryError> {
    let trimmed = raw.trim();
    let without_root = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if without_root.is_empty() || without_root.len() > MAX_DNS_NAME_LEN {
        return Err(DirectoryError::InvalidHostname(format!(
            "hostname `{raw}` length must be in 1..={MAX_DNS_NAME_LEN}"
        )));
    }
    // Reject any embedded whitespace BEFORE splitting on `.` (Minor 2).
    if without_root.chars().any(char::is_whitespace) {
        return Err(DirectoryError::InvalidHostname(format!(
            "hostname `{raw}` must not contain internal whitespace"
        )));
    }
    if without_root.starts_with('.') || without_root.ends_with('.') || without_root.contains("..") {
        return Err(DirectoryError::InvalidHostname(format!(
            "hostname `{raw}` has empty DNS label"
        )));
    }
    let mut normalized_labels = Vec::new();
    for label in without_root.split('.') {
        let norm = normalize_dns_label(label)
            .map_err(|msg| DirectoryError::InvalidHostname(format!("in `{raw}`: {msg}")))?;
        normalized_labels.push(norm);
    }
    Ok(normalized_labels.join("."))
}

fn is_under_domain(host: &str, domain: &str) -> bool {
    if host.len() <= domain.len() + 1 {
        return false;
    }
    host.ends_with(domain) && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
}

fn is_reserved_control_domain(host: &str, reserved_domains: &BTreeSet<String>) -> bool {
    if reserved_domains.contains(host) {
        return true;
    }
    for reserved in reserved_domains {
        if is_under_domain(host, reserved) {
            return true;
        }
    }
    false
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_directory_isolates_tenants_and_supports_network_lookup() {
        let dir = TenantAliasDirectory::new();
        let b1 = dir.set(1, 100, "Web-App", JobId::new(0, 100)).unwrap();
        assert_eq!(b1.alias, "web-app");

        let b2 = dir.set(2, 200, "web-app", JobId::new(0, 200)).unwrap();
        assert_eq!(b2.job_id, JobId::new(0, 200));

        assert_eq!(dir.get(1, "WEB-APP").unwrap().job_id, JobId::new(0, 100));
        assert_eq!(dir.get(2, "web-app").unwrap().job_id, JobId::new(0, 200));
        assert_eq!(dir.get(3, "web-app"), None);

        assert_eq!(
            dir.lookup_by_network(100, "web-app"),
            Some(JobId::new(0, 100))
        );
        assert_eq!(
            dir.lookup_by_network(200, "web-app"),
            Some(JobId::new(0, 200))
        );
        assert_eq!(dir.lookup_by_network(100, "missing"), None);

        assert!(dir.delete(1, "web-app").is_some());
        assert_eq!(dir.get(1, "web-app"), None);
        assert_eq!(dir.get(2, "web-app").unwrap().job_id, JobId::new(0, 200));
    }

    #[test]
    fn ingress_directory_enforces_domain_isolation_and_fail_closed_verification() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let v0 = dir.directory_version();

        let single_target = IngressTarget::SingleJob {
            job_id: JobId::new(0, 5),
            network_id: 10,
            port: 8080,
            tls_mode: IngressTlsMode::Terminate,
            auth_mode: Default::default(),
        };

        // 1. Platform wildcard single label accepted and resolves immediately.
        let r = dir
            .upsert_route(
                1,
                false,
                "My-App.Apps.Rvisor.Local",
                ExposureMode::SharedProxy,
                single_target.clone(),
                None,
            )
            .unwrap();
        assert_eq!(r.hostname, "my-app.apps.rvisor.local");
        assert!(dir.directory_version() > v0);

        match dir.lookup("MY-APP.APPS.RVISOR.LOCAL.") {
            IngressLookupOutcome::Resolved(rec) => {
                assert_eq!(rec.hostname, "my-app.apps.rvisor.local");
                assert_eq!(rec.domain_kind, DomainKind::PlatformWildcard);
                assert_eq!(rec.cert_id, PLATFORM_WILDCARD_CERT_ID);
            }
            other => panic!("expected Resolved, got {other:?}"),
        }

        // 2. Multi-label or >63 byte platform label rejected; api.*/console.* strictly rejected!
        assert!(matches!(
            dir.upsert_route(
                1,
                false,
                "nested.sub.apps.rvisor.local",
                ExposureMode::SharedProxy,
                single_target.clone(),
                None,
            ),
            Err(DirectoryError::InvalidPlatformLabel(_))
        ));
        let long_label = format!("{}.apps.rvisor.local", "a".repeat(64));
        assert!(matches!(
            dir.upsert_route(
                1,
                false,
                &long_label,
                ExposureMode::SharedProxy,
                single_target.clone(),
                None,
            ),
            Err(DirectoryError::InvalidHostname(_))
        ));
        // Internal whitespace in hostname must be rejected before label splitting (Minor 2).
        assert!(matches!(
            normalize_hostname("foo . bar.com"),
            Err(DirectoryError::InvalidHostname(_))
        ));

        for forbidden in [
            "api.rvisor.dev",
            "console.rvisor.dev",
            "foo.api.rvisor.dev",
            "api.apps.rvisor.local",
            "console.apps.rvisor.local",
            "api.rvisor.local",
            "console.rvisor.local",
        ] {
            assert!(
                matches!(
                    dir.register_custom_domain(1, forbidden),
                    Err(DirectoryError::ReservedControlPlaneDomain(_))
                ),
                "expected {forbidden} to be rejected"
            );
            assert!(
                matches!(
                    dir.upsert_route(
                        1,
                        false,
                        forbidden,
                        ExposureMode::DedicatedUrl,
                        single_target.clone(),
                        None,
                    ),
                    Err(DirectoryError::ReservedControlPlaneDomain(_))
                ),
                "expected route on {forbidden} to be rejected"
            );
        }

        // Unrelated customer domains like `api.customer.com` are NOT blocked (Minor 8)
        // unless explicitly added via `add_reserved_domain`.
        assert!(dir.register_custom_domain(1, "api.customer.com").is_ok());
        dir.add_reserved_domain("control.customer.com").unwrap();
        assert!(matches!(
            dir.register_custom_domain(1, "control.customer.com"),
            Err(DirectoryError::ReservedControlPlaneDomain(_))
        ));

        // 3. Custom domain starts PendingOwnership -> FAILS CLOSED even with route attached!
        let pending = dir.register_custom_domain(1, "App.Example.COM").unwrap();
        let txt_token = match &pending.ownership {
            DomainOwnership::PendingOwnership { txt_token } => txt_token.clone(),
            other => panic!("expected PendingOwnership, got {other:?}"),
        };
        dir.upsert_route(
            1,
            false,
            "app.example.com",
            ExposureMode::DedicatedUrl,
            IngressTarget::ReplicaPool {
                service_id: "svc-frontend".into(),
                tenant_id: 1,
                network_id: 10,
                balancing_policy: BalancingPolicy::BoundedConsistentHash {
                    key: "session".into(),
                    load_bound: 125,
                },
                scale_from_zero: true,
                drain_timeout_ms: 15_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![ReplicaEndpoint {
                    job_id: JobId::new(1, 2),
                    address: ReplicaAddress::Endpoint("[fd00::1:2]:8443".into()),
                    state: ReplicaState::Ready,
                    reported_load_score: 12,
                }],
            },
            Some(99),
        )
        .unwrap();

        assert!(matches!(
            dir.lookup("app.example.com"),
            IngressLookupOutcome::BlockedUnverified {
                reason: "domain_pending_ownership",
                ..
            }
        ));

        // ACME HTTP-01 challenge works while PendingOwnership.
        dir.set_acme_http01(1, false, "app.example.com", "tok123", "tok123.thumbprint")
            .unwrap();
        assert_eq!(
            dir.lookup_acme_http01("APP.EXAMPLE.COM", "tok123")
                .unwrap()
                .key_authorization,
            "tok123.thumbprint"
        );

        // Tenant self-verification must be rejected even with the valid TXT token (B7).
        assert!(matches!(
            dir.verify_custom_domain(1, false, "app.example.com", &txt_token),
            Err(DirectoryError::Forbidden(_))
        ));

        // Wrong TXT token fails verification even for admin.
        assert_eq!(
            dir.verify_custom_domain(1, true, "app.example.com", "wrong-token"),
            Err(DirectoryError::InvalidVerificationToken)
        );

        // Correct TXT token from admin transitions to Verified, bumps directory_version, and lookup resolves!
        let v_before_verify = dir.directory_version();
        let verified = dir
            .verify_custom_domain(1, true, "app.example.com", &txt_token)
            .unwrap();
        assert!(matches!(
            verified.ownership,
            DomainOwnership::Verified { tenant_id: 1, .. }
        ));
        let v_after_verify = dir.directory_version();
        assert!(v_after_verify > v_before_verify);

        match dir.lookup("APP.EXAMPLE.COM") {
            IngressLookupOutcome::Resolved(rec) => {
                assert_eq!(rec.directory_version, v_after_verify);
                assert_eq!(rec.exposure_mode, ExposureMode::DedicatedUrl);
                assert_eq!(rec.cert_id, 99);
            }
            other => panic!("expected Resolved after verify, got {other:?}"),
        }

        // Revoking immediately fails closed on both route lookup and ACME token lookup!
        let v_before_revoke = dir.directory_version();
        let revoked = dir
            .revoke_custom_domain(1, false, "app.example.com")
            .unwrap();
        assert_eq!(revoked.ownership, DomainOwnership::Revoked);
        assert!(dir.directory_version() > v_before_revoke);
        assert!(matches!(
            dir.lookup("app.example.com"),
            IngressLookupOutcome::BlockedRevoked { .. }
        ));
        assert!(
            dir.lookup_acme_http01("app.example.com", "tok123")
                .is_none()
        );
    }

    #[test]
    fn certificate_key_source_redacts_private_key_and_gates_signer_access() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let certs = CertificateKeySource::new();

        let secret_key = b"SUPER-SECRET-PRIVATE-KEY-MATERIAL-DO-NOT-LEAK";
        let meta = certs
            .store_wildcard_certificate(
                PLATFORM_WILDCARD_CERT_ID,
                "apps.rvisor.local",
                "-----BEGIN CERTIFICATE-----\nMOCK\n-----END CERTIFICATE-----".into(),
                PrivateKeyBytes::new(secret_key),
                Some(2_000_000_000_000),
            )
            .unwrap();
        assert!(meta.is_wildcard);

        // Unauthorized caller rejected.
        assert_eq!(
            certs.fetch_for_signer(
                false,
                PLATFORM_WILDCARD_TENANT_ID,
                PLATFORM_WILDCARD_CERT_ID
            ),
            Err(DirectoryError::UnauthorizedSigner)
        );

        // Authorized signer receives material, while Debug/Display strictly redact private key bytes!
        let mat = certs
            .fetch_for_signer(true, PLATFORM_WILDCARD_TENANT_ID, PLATFORM_WILDCARD_CERT_ID)
            .unwrap();
        assert_eq!(mat.private_key.as_bytes(), secret_key);

        let dbg_str = format!("{mat:?}");
        assert!(dbg_str.contains("<redacted-private-key>"));
        assert!(!dbg_str.contains("SUPER-SECRET"));
        assert_eq!(format!("{}", mat.private_key), "<redacted-private-key>");

        // Custom domain cert cannot be stored before Verified.
        let pending = dir.register_custom_domain(5, "custom.test.org").unwrap();
        let txt = match pending.ownership {
            DomainOwnership::PendingOwnership { txt_token } => txt_token,
            _ => unreachable!(),
        };
        assert!(matches!(
            certs.store_verified_custom_cert(
                &dir,
                5,
                42,
                "custom.test.org",
                "CERT".into(),
                PrivateKeyBytes::new(b"priv"),
                None,
            ),
            Err(DirectoryError::DomainNotVerified(_))
        ));

        dir.verify_custom_domain(5, true, "custom.test.org", &txt)
            .unwrap();
        certs
            .store_verified_custom_cert(
                &dir,
                5,
                42,
                "custom.test.org",
                "CERT".into(),
                PrivateKeyBytes::new(b"priv-42"),
                None,
            )
            .unwrap();
        dir.upsert_route(
            5,
            false,
            "custom.test.org",
            ExposureMode::DedicatedUrl,
            IngressTarget::SingleJob {
                job_id: JobId::new(0, 1),
                network_id: 5,
                port: 443,
                tls_mode: IngressTlsMode::Terminate,
                auth_mode: Default::default(),
            },
            Some(42),
        )
        .unwrap();

        let fetched = certs
            .fetch_for_sni_signer(true, &dir, "CUSTOM.TEST.ORG")
            .unwrap();
        assert_eq!(fetched.private_key.as_bytes(), b"priv-42");

        // After revocation, SNI signer fetch also fails closed!
        dir.revoke_custom_domain(5, false, "custom.test.org")
            .unwrap();
        assert!(matches!(
            certs.fetch_for_sni_signer(true, &dir, "custom.test.org"),
            Err(DirectoryError::DomainRevoked(_))
        ));

        // B6 regression: Tenant 6 claims & verifies the revoked domain without uploading a cert;
        // SNI signer lookup MUST NOT return Tenant 5's private key!
        let pending_b = dir.register_custom_domain(6, "custom.test.org").unwrap();
        let txt_b = match pending_b.ownership {
            DomainOwnership::PendingOwnership { txt_token } => txt_token,
            _ => unreachable!(),
        };
        dir.verify_custom_domain(6, true, "custom.test.org", &txt_b)
            .unwrap();
        dir.upsert_route(
            6,
            false,
            "custom.test.org",
            ExposureMode::DedicatedUrl,
            IngressTarget::SingleJob {
                job_id: JobId::new(0, 2),
                network_id: 6,
                port: 443,
                tls_mode: IngressTlsMode::Terminate,
                auth_mode: Default::default(),
            },
            None,
        )
        .unwrap();
        assert_eq!(
            certs.fetch_for_sni_signer(true, &dir, "custom.test.org"),
            Err(DirectoryError::CertificateNotFound {
                tenant_id: 6,
                cert_id: 0,
            })
        );

        // Tenant 6 cannot store a wildcard certificate under a non-platform tenant_id (B6).
        assert!(matches!(
            certs.store_certificate(
                6,
                1,
                Some("*.apps.rvisor.local"),
                false,
                "CERT".into(),
                PrivateKeyBytes::new(b"evil-wild"),
                None,
            ),
            Err(DirectoryError::Forbidden(_))
        ));
        assert!(matches!(
            certs.store_certificate(
                6,
                1,
                Some("custom.test.org"),
                true,
                "CERT".into(),
                PrivateKeyBytes::new(b"evil-wild-flag"),
                None,
            ),
            Err(DirectoryError::Forbidden(_))
        ));
    }

    #[test]
    fn service_id_ownership_and_wildcard_cert_rotation() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let certs = CertificateKeySource::new();

        // 1. Service ID ownership: trim whitespace, allow same-tenant multi-host sharing,
        //    and strictly forbid cross-tenant collision.
        let rec_a1 = dir
            .upsert_route(
                10,
                false,
                "shop.apps.rvisor.local",
                ExposureMode::SharedProxy,
                IngressTarget::ReplicaPool {
                    service_id: "  web  ".to_owned(),
                    tenant_id: 10,
                    network_id: 10,
                    balancing_policy: BalancingPolicy::RoundRobin,
                    scale_from_zero: true,
                    drain_timeout_ms: 5_000,
                    hold_timeout_ms: None,
                    max_held: None,
                    auth_mode: Default::default(),
                    replicas: vec![ReplicaEndpoint {
                        job_id: JobId::new(0, 1),
                        address: ReplicaAddress::Endpoint("not-a-valid-sockaddr".to_owned()),
                        state: ReplicaState::Ready,
                        reported_load_score: 0,
                    }],
                },
                None,
            )
            .unwrap();
        assert!(matches!(
            rec_a1.target,
            IngressTarget::ReplicaPool { ref service_id, .. } if service_id == "web"
        ));

        // Another tenant cannot claim the same service_id (even with whitespace padding).
        assert!(matches!(
            dir.upsert_route(
                20,
                false,
                "evil.apps.rvisor.local",
                ExposureMode::SharedProxy,
                IngressTarget::ReplicaPool {
                    service_id: " web ".to_owned(),
                    tenant_id: 20,
                    network_id: 20,
                    balancing_policy: BalancingPolicy::RoundRobin,
                    scale_from_zero: true,
                    drain_timeout_ms: 5_000,
                    hold_timeout_ms: None,
                    max_held: None,
                    auth_mode: Default::default(),
                    replicas: vec![ReplicaEndpoint {
                        job_id: JobId::new(0, 99),
                        address: ReplicaAddress::Endpoint("127.0.0.1:9999".to_owned()),
                        state: ReplicaState::Ready,
                        reported_load_score: 0,
                    }],
                },
                None,
            ),
            Err(DirectoryError::Forbidden(_))
        ));

        // Same tenant can bind a second hostname to the same service_id, and lookup_service
        // skips an unparseable sibling endpoint in favor of the healthy SocketAddr route.
        dir.upsert_route(
            10,
            false,
            "shop-alt.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: "web".to_owned(),
                tenant_id: 10,
                network_id: 10,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: true,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![ReplicaEndpoint {
                    job_id: JobId::new(0, 2),
                    address: ReplicaAddress::Endpoint("127.0.0.1:8082".to_owned()),
                    state: ReplicaState::Ready,
                    reported_load_score: 0,
                }],
            },
            None,
        )
        .unwrap();
        match dir.lookup_service("web", None) {
            IngressServiceLookup::Found { route, .. } => {
                assert_eq!(route.hostname, "shop-alt.apps.rvisor.local");
            }
            other => panic!("expected Found healthy sibling route, got {other:?}"),
        }

        // 2. Wildcard cert rotation to cert_id != 1 (plus explicit rollback).
        certs
            .store_wildcard_certificate(
                1,
                "apps.rvisor.local",
                "CERT-V1".to_owned(),
                PrivateKeyBytes::new(b"KEY-V1"),
                None,
            )
            .unwrap();
        let mat1 = certs
            .fetch_for_sni_signer(true, &dir, "shop.apps.rvisor.local")
            .unwrap();
        assert_eq!(mat1.cert_id, 1);
        assert_eq!(mat1.private_key.as_bytes(), b"KEY-V1");

        // Rotate to cert_id = 2 without even touching IngressDirectory -> resolves cert_id = 2.
        certs
            .store_wildcard_certificate(
                2,
                "apps.rvisor.local",
                "CERT-V2".to_owned(),
                PrivateKeyBytes::new(b"KEY-V2"),
                None,
            )
            .unwrap();
        assert_eq!(certs.active_wildcard_cert_id("apps.rvisor.local"), Some(2));
        let mat2 = certs
            .fetch_for_sni_signer(true, &dir, "shop.apps.rvisor.local")
            .unwrap();
        assert_eq!(mat2.cert_id, 2);
        assert_eq!(mat2.private_key.as_bytes(), b"KEY-V2");

        // Explicit pin/rotation on IngressDirectory bumps directory_version and updates lookup.
        let v_before = dir.directory_version();
        let v_after = dir.set_active_wildcard_cert_id(2).unwrap();
        assert!(v_after > v_before);
        match dir.lookup("shop.apps.rvisor.local") {
            IngressLookupOutcome::Resolved(rec) => assert_eq!(rec.cert_id, 2),
            other => panic!("expected Resolved, got {other:?}"),
        }

        // Explicit rollback to cert_id = 1 resolves KEY-V1 again.
        dir.set_active_wildcard_cert_id(1).unwrap();
        let mat_rb = certs
            .fetch_for_sni_signer(true, &dir, "shop.apps.rvisor.local")
            .unwrap();
        assert_eq!(mat_rb.cert_id, 1);
        assert_eq!(mat_rb.private_key.as_bytes(), b"KEY-V1");
    }

    #[test]
    fn released_label_hold_expires() {
        let mut held = ReleasedLabels::default();
        let t0 = Instant::now();
        held.release("a.apps.rvisor.local".into(), 1, t0);
        let at = |d: Duration| held.holder("a.apps.rvisor.local", t0 + d);
        assert_eq!(at(Duration::ZERO), Some(1));
        assert_eq!(at(RELEASED_LABEL_HOLD - Duration::from_secs(1)), Some(1));
        assert_eq!(at(RELEASED_LABEL_HOLD), None);
    }

    #[test]
    fn released_label_holds_are_bounded_per_tenant() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let target = |n: u64| IngressTarget::SingleJob {
            job_id: JobId::new(0, n),
            network_id: 1,
            port: 80,
            tls_mode: IngressTlsMode::Terminate,
            auth_mode: Default::default(),
        };
        let host = |i: usize| format!("l{i}.apps.rvisor.local");
        for i in 0..=MAX_RELEASED_LABELS_PER_TENANT {
            dir.upsert_route(
                1,
                false,
                &host(i),
                ExposureMode::SharedProxy,
                target(1),
                None,
            )
            .unwrap();
            dir.delete_route(1, false, &host(i)).unwrap();
        }
        // The oldest hold was dropped to stay within the cap; the newest is still held.
        dir.upsert_route(
            2,
            false,
            &host(0),
            ExposureMode::SharedProxy,
            target(2),
            None,
        )
        .unwrap();
        let last = host(MAX_RELEASED_LABELS_PER_TENANT);
        assert!(matches!(
            dir.upsert_route(2, false, &last, ExposureMode::SharedProxy, target(2), None),
            Err(DirectoryError::DomainAlreadyClaimed(_))
        ));
        dir.upsert_route(1, false, &last, ExposureMode::SharedProxy, target(1), None)
            .unwrap();
        let guard = dir.inner.read().unwrap();
        assert!(guard.released.by_host.len() <= MAX_RELEASED_LABELS_PER_TENANT);
        assert_eq!(
            guard.released.by_host.len(),
            guard
                .released
                .by_tenant
                .values()
                .map(VecDeque::len)
                .sum::<usize>()
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn replica_pool(
        service_id: &str,
        tenant_id: TenantId,
        network_id: u64,
        balancing_policy: BalancingPolicy,
        scale_from_zero: bool,
        drain_timeout_ms: u32,
        hold_timeout_ms: Option<u64>,
        max_held: Option<u32>,
        replicas: Vec<ReplicaEndpoint>,
        auth_mode: ServiceAuthMode,
    ) -> IngressTarget {
        IngressTarget::ReplicaPool {
            service_id: service_id.to_owned(),
            tenant_id,
            network_id,
            balancing_policy,
            scale_from_zero,
            drain_timeout_ms,
            hold_timeout_ms,
            max_held,
            replicas,
            auth_mode,
        }
    }

    fn ready_replica(seq: u64, port: u16) -> ReplicaEndpoint {
        ReplicaEndpoint {
            job_id: JobId::new(0, seq),
            address: ReplicaAddress::Endpoint(format!("127.0.0.1:{port}")),
            state: ReplicaState::Ready,
            reported_load_score: seq as u32,
        }
    }

    #[test]
    fn replica_pool_upsert_syncs_sibling_hostnames_in_one_version() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let r1 = ready_replica(1, 18081);
        let r2 = ready_replica(2, 18082);

        let a_init = replica_pool(
            "svc-sync",
            10,
            10,
            BalancingPolicy::RoundRobin,
            false,
            5_000,
            None,
            None,
            vec![r1.clone()],
            ServiceAuthMode::BearerToken,
        );
        let rec_a = dir
            .upsert_route(
                10,
                false,
                "a.apps.rvisor.local",
                ExposureMode::SharedProxy,
                a_init,
                None,
            )
            .unwrap();
        let v_before = rec_a.version;

        let b_updated = replica_pool(
            "svc-sync",
            10,
            100,
            BalancingPolicy::LeastInFlight,
            true,
            12_000,
            Some(9_000),
            Some(32),
            vec![r1, r2],
            ServiceAuthMode::Public,
        );
        let rec_b = dir
            .upsert_route(
                10,
                false,
                "b.apps.rvisor.local",
                ExposureMode::SharedProxy,
                b_updated.clone(),
                None,
            )
            .unwrap();
        assert_eq!(
            rec_b.version,
            v_before + 1,
            "syncing sibling hostnames must consume exactly one version bump"
        );

        let (IngressLookupOutcome::Resolved(la), IngressLookupOutcome::Resolved(lb)) = (
            dir.lookup("a.apps.rvisor.local"),
            dir.lookup("b.apps.rvisor.local"),
        ) else {
            panic!("expected both hostnames to resolve");
        };
        assert_eq!(la.directory_version, rec_b.version);
        assert_eq!(lb.directory_version, rec_b.version);
        assert_eq!(la.target, b_updated);
        assert_eq!(lb.target, b_updated);

        let (
            IngressServiceLookup::Found {
                route: sa,
                directory_version: va,
            },
            IngressServiceLookup::Found {
                route: sb,
                directory_version: vb,
            },
        ) = (
            dir.lookup_service("svc-sync", Some("a.apps.rvisor.local")),
            dir.lookup_service("svc-sync", Some("b.apps.rvisor.local")),
        )
        else {
            panic!("expected lookup_service to find both hostnames");
        };
        assert_eq!(va, rec_b.version);
        assert_eq!(vb, rec_b.version);
        assert_eq!(sa.version, rec_b.version);
        assert_eq!(sb.version, rec_b.version);
        assert_eq!(sa.target, b_updated);
        assert_eq!(sb.target, b_updated);
        assert_eq!(
            dir.service_auth("svc-sync"),
            Some((10, ServiceAuthMode::Public, rec_b.version))
        );
    }

    #[test]
    fn replica_pool_each_field_change_propagates_to_sibling_hostname() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let r1 = ready_replica(1, 18101);
        let r2 = ready_replica(2, 18102);

        let mut current = replica_pool(
            "svc-fields",
            10,
            10,
            BalancingPolicy::RoundRobin,
            false,
            5_000,
            None,
            None,
            vec![r1.clone()],
            ServiceAuthMode::BearerToken,
        );
        dir.upsert_route(
            10,
            false,
            "a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            current.clone(),
            None,
        )
        .unwrap();
        dir.upsert_route(
            10,
            false,
            "b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            current.clone(),
            None,
        )
        .unwrap();

        let assert_both = |expected: &IngressTarget| {
            let IngressLookupOutcome::Resolved(la) = dir.lookup("a.apps.rvisor.local") else {
                panic!("expected a to resolve");
            };
            let IngressLookupOutcome::Resolved(lb) = dir.lookup("b.apps.rvisor.local") else {
                panic!("expected b to resolve");
            };
            assert_eq!(&la.target, expected);
            assert_eq!(&lb.target, expected);
            assert_eq!(la.directory_version, lb.directory_version);
        };

        let mut step = |host: &str, mutate: &dyn Fn(&mut IngressTarget)| {
            mutate(&mut current);
            dir.upsert_route(
                10,
                false,
                host,
                ExposureMode::SharedProxy,
                current.clone(),
                None,
            )
            .unwrap();
            assert_both(&current);
        };

        step("b.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool { network_id, .. } = t {
                *network_id = 42;
            }
        });
        step("a.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool {
                balancing_policy, ..
            } = t
            {
                *balancing_policy = BalancingPolicy::BoundedConsistentHash {
                    key: "x-key".to_owned(),
                    load_bound: 150,
                };
            }
        });
        step("b.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool {
                scale_from_zero, ..
            } = t
            {
                *scale_from_zero = true;
            }
        });
        step("a.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool {
                drain_timeout_ms, ..
            } = t
            {
                *drain_timeout_ms = 22_000;
            }
        });
        step("b.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool {
                hold_timeout_ms, ..
            } = t
            {
                *hold_timeout_ms = Some(7_500);
            }
        });
        step("a.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool { max_held, .. } = t {
                *max_held = Some(48);
            }
        });
        step("b.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool { replicas, .. } = t {
                *replicas = vec![r1.clone(), r2.clone()];
            }
        });
        step("a.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool { auth_mode, .. } = t {
                *auth_mode = ServiceAuthMode::Public;
            }
        });
        step("b.apps.rvisor.local", &|t| {
            if let IngressTarget::ReplicaPool { replicas, .. } = t {
                replicas.clear();
            }
        });
    }

    #[test]
    fn replica_pool_delete_one_keeps_sibling_and_delete_last_clears_service() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let target = replica_pool(
            "svc-del",
            10,
            10,
            BalancingPolicy::LeastLoadedReported,
            true,
            9_000,
            Some(4_000),
            Some(16),
            vec![ready_replica(1, 18201)],
            ServiceAuthMode::Public,
        );
        dir.upsert_route(
            10,
            false,
            "a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            target.clone(),
            None,
        )
        .unwrap();
        dir.upsert_route(
            10,
            false,
            "b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            target.clone(),
            None,
        )
        .unwrap();

        // Deleting one hostname leaves the other routable with the same pool state.
        assert!(
            dir.delete_route(10, false, "a.apps.rvisor.local")
                .unwrap()
                .is_some()
        );
        assert!(matches!(
            dir.lookup("a.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));
        match dir.lookup("b.apps.rvisor.local") {
            IngressLookupOutcome::Resolved(rec) => assert_eq!(rec.target, target),
            other => panic!("expected b to stay resolved, got {other:?}"),
        }
        assert!(matches!(
            dir.service_auth("svc-del"),
            Some((10, ServiceAuthMode::Public, _))
        ));

        // Another tenant still cannot use `svc-del` while B exists.
        assert!(matches!(
            dir.upsert_route(
                20,
                false,
                "evil.apps.rvisor.local",
                ExposureMode::SharedProxy,
                replica_pool(
                    "svc-del",
                    20,
                    20,
                    BalancingPolicy::RoundRobin,
                    false,
                    10_000,
                    None,
                    None,
                    vec![],
                    ServiceAuthMode::BearerToken,
                ),
                None,
            ),
            Err(DirectoryError::Forbidden(_))
        ));

        // Deleting the last hostname removes the service's state completely.
        assert!(
            dir.delete_route(10, false, "b.apps.rvisor.local")
                .unwrap()
                .is_some()
        );
        assert_eq!(dir.service_auth("svc-del"), None);
        assert!(matches!(
            dir.lookup_service("svc-del", None),
            IngressServiceLookup::NotFound { .. }
        ));
    }

    #[test]
    fn replica_pool_concurrent_upserts_never_mix_fields_and_converge() {
        use std::sync::atomic::Ordering;
        use std::thread;

        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let hosts = [
            "c0.apps.rvisor.local",
            "c1.apps.rvisor.local",
            "c2.apps.rvisor.local",
            "c3.apps.rvisor.local",
        ];
        let profiles: Vec<IngressTarget> = (0u64..4)
            .map(|i| {
                let policy = match i {
                    0 => BalancingPolicy::RoundRobin,
                    1 => BalancingPolicy::LeastInFlight,
                    2 => BalancingPolicy::LeastLoadedReported,
                    _ => BalancingPolicy::BoundedConsistentHash {
                        key: format!("k{i}"),
                        load_bound: 110 + i as u32,
                    },
                };
                let auth = if i % 2 == 0 {
                    ServiceAuthMode::Public
                } else {
                    ServiceAuthMode::BearerToken
                };
                replica_pool(
                    "svc-conc",
                    10,
                    10 + i,
                    policy,
                    i % 2 == 0,
                    1_000 + i as u32,
                    Some(2_000 + i),
                    Some(10 + i as u32),
                    vec![ready_replica(i + 1, 19000 + i as u16)],
                    auth,
                )
            })
            .collect();

        for host in hosts {
            dir.upsert_route(
                10,
                false,
                host,
                ExposureMode::SharedProxy,
                profiles[0].clone(),
                None,
            )
            .unwrap();
        }

        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let dir_r = dir.clone();
            let done_r = Arc::clone(&done);
            let profiles_r = profiles.clone();
            readers.push(thread::spawn(move || {
                while !done_r.load(Ordering::Acquire) {
                    for host in hosts {
                        match dir_r.lookup(host) {
                            IngressLookupOutcome::Resolved(rec) => {
                                assert!(
                                    profiles_r.contains(&rec.target),
                                    "observed mixed/torn replica pool state on {host}: {:?}",
                                    rec.target
                                );
                            }
                            other => panic!("expected Resolved for {host}, got {other:?}"),
                        }
                    }
                }
            }));
        }

        let mut writers = Vec::new();
        for (idx, host) in hosts.into_iter().enumerate() {
            let dir_w = dir.clone();
            let profile = profiles[idx].clone();
            writers.push(thread::spawn(move || {
                for _ in 0..200 {
                    dir_w
                        .upsert_route(
                            10,
                            false,
                            host,
                            ExposureMode::SharedProxy,
                            profile.clone(),
                            None,
                        )
                        .unwrap();
                }
            }));
        }

        for w in writers {
            w.join().unwrap();
        }
        done.store(true, Ordering::Release);
        for r in readers {
            r.join().unwrap();
        }

        let final_records: Vec<IngressLookupRecord> = hosts
            .into_iter()
            .map(|h| match dir.lookup(h) {
                IngressLookupOutcome::Resolved(rec) => rec,
                other => panic!("expected Resolved for {h}, got {other:?}"),
            })
            .collect();
        for rec in &final_records[1..] {
            assert_eq!(rec.target, final_records[0].target);
            assert_eq!(rec.directory_version, final_records[0].directory_version);
        }
        assert!(profiles.contains(&final_records[0].target));
    }

    #[test]
    fn replica_pool_patch_rejects_stale_pool_version_including_first_write() {
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let make_patch = |drain: Option<u32>| ReplicaPoolPatch {
            service_id: "svc-cas".to_owned(),
            tenant_id: 10,
            network_id: None,
            balancing_policy: None,
            scale_from_zero: None,
            drain_timeout_ms: drain,
            hold_timeout_ms: None,
            max_held: None,
            replicas: None,
            auth_mode: None,
        };

        // 1. First-write race: read absent token, another writer creates the service first.
        let (existing0, v_absent) = dir.service_pool(10, "svc-cas");
        assert!(existing0.is_none());
        dir.upsert_route(
            10,
            true,
            "a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            replica_pool(
                "svc-cas",
                10,
                77,
                BalancingPolicy::RoundRobin,
                false,
                5000,
                None,
                None,
                vec![],
                ServiceAuthMode::BearerToken,
            ),
            None,
        )
        .unwrap();
        let ver_after_a = dir.directory_version();
        let stale_first = dir
            .upsert_route_patch_replacing(
                10,
                false,
                "b.apps.rvisor.local",
                ExposureMode::SharedProxy,
                make_patch(None),
                None,
                Some(v_absent),
            )
            .unwrap();
        assert!(matches!(stale_first, PatchUpsertOutcome::StalePoolVersion));
        assert!(matches!(
            dir.lookup("b.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));
        assert_eq!(dir.directory_version(), ver_after_a);

        // 2. Concurrent modification race: read v1, another writer updates to v2.
        let (existing1, v1) = dir.service_pool(10, "svc-cas");
        assert!(existing1.is_some());
        dir.upsert_route(
            10,
            true,
            "a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            replica_pool(
                "svc-cas",
                10,
                10,
                BalancingPolicy::LeastInFlight,
                true,
                8000,
                None,
                None,
                vec![],
                ServiceAuthMode::Public,
            ),
            None,
        )
        .unwrap();
        let ver_after_v2 = dir.directory_version();
        let stale_mid = dir
            .upsert_route_patch_replacing(
                10,
                false,
                "b.apps.rvisor.local",
                ExposureMode::SharedProxy,
                make_patch(Some(9000)),
                None,
                Some(v1),
            )
            .unwrap();
        assert!(matches!(stale_mid, PatchUpsertOutcome::StalePoolVersion));
        assert!(matches!(
            dir.lookup("b.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));
        assert_eq!(dir.directory_version(), ver_after_v2);

        // 3. Re-read current token v2 -> write succeeds and inherits v2's pool.
        let (_, v2) = dir.service_pool(10, "svc-cas");
        let committed = dir
            .upsert_route_patch_replacing(
                10,
                false,
                "b.apps.rvisor.local",
                ExposureMode::SharedProxy,
                make_patch(Some(9000)),
                None,
                Some(v2),
            )
            .unwrap();
        let PatchUpsertOutcome::Committed(rec_b, None) = committed else {
            panic!("expected Committed for current version token");
        };
        assert_eq!(rec_b.hostname, "b.apps.rvisor.local");
        if let IngressTarget::ReplicaPool {
            network_id,
            drain_timeout_ms,
            auth_mode,
            ..
        } = &rec_b.target
        {
            assert_eq!(*network_id, 10);
            assert_eq!(*drain_timeout_ms, 9000);
            assert_eq!(*auth_mode, ServiceAuthMode::Public);
        } else {
            panic!("expected ReplicaPool");
        }

        // 4. Delete-all race: read v3, all hosts deleted, stale v3 is refused.
        let (_, v3) = dir.service_pool(10, "svc-cas");
        dir.delete_route(10, false, "a.apps.rvisor.local").unwrap();
        dir.delete_route(10, false, "b.apps.rvisor.local").unwrap();
        let stale_deleted = dir
            .upsert_route_patch_replacing(
                10,
                false,
                "c.apps.rvisor.local",
                ExposureMode::SharedProxy,
                make_patch(None),
                None,
                Some(v3),
            )
            .unwrap();
        assert!(matches!(
            stale_deleted,
            PatchUpsertOutcome::StalePoolVersion
        ));
        assert!(matches!(
            dir.lookup("c.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));
    }
}
