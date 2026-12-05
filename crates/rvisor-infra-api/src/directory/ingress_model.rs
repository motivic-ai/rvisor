use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, ProjectId};

use crate::service_auth::{ServiceAuthError, ServiceAuthMode};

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
        tenant_id: ProjectId,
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
    pub tenant_id: ProjectId,
    pub ownership: DomainOwnership,
    pub version: u64,
    pub updated_at_unix_ms: u64,
}

/// ACME HTTP-01 challenge response entry (`/.well-known/acme-challenge/<token>`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcmeHttp01Challenge {
    pub hostname: String,
    pub tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
    pub(crate) tenant_id: ProjectId,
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
            def_policy,
            def_sfz,
            def_drain,
            def_hold_timeout,
            def_max_held,
            def_replicas,
            def_auth_mode,
        ) = match existing {
            Some(IngressTarget::ReplicaPool {
                balancing_policy,
                scale_from_zero,
                drain_timeout_ms,
                hold_timeout_ms,
                max_held,
                replicas,
                auth_mode,
                ..
            }) => (
                balancing_policy.clone(),
                *scale_from_zero,
                *drain_timeout_ms,
                *hold_timeout_ms,
                *max_held,
                replicas.clone(),
                *auth_mode,
            ),
            _ => (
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
pub(crate) struct ServicePoolVersion(pub(super) Option<u64>);

#[allow(clippy::large_enum_variant)]
pub(crate) enum PatchUpsertOutcome {
    Committed(IngressRouteRecord, Option<IngressRouteRecord>),
    StalePoolVersion,
}

pub(super) enum TargetInput {
    Full(IngressTarget),
    ReplicaPoolPatch(ReplicaPoolPatch),
}

/// Stored ingress route binding an SNI hostname to an exposure mode and target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressRouteRecord {
    pub hostname: String,
    pub tenant_id: ProjectId,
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
    pub tenant_id: ProjectId,
    pub domain_kind: DomainKind,
    pub exposure_mode: ExposureMode,
    pub target: IngressTarget,
    pub owner_job_id: Option<JobId>,
    pub cert_id: u64,
    pub cert_tenant_id: ProjectId,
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
    pub(crate) struct DirectoryVersion {
        value: u64,
    }

    impl DirectoryVersion {
        pub(crate) const fn new(initial: u64) -> Self {
            Self { value: initial }
        }

        pub(crate) const fn get(&self) -> u64 {
            self.value
        }

        /// Advance the version by 1 and wake all parked waiters.
        pub(crate) fn bump(&mut self, signal: &VersionSignal) -> u64 {
            self.value = self.value.saturating_add(1);
            signal.publish(self.value);
            self.value
        }
    }

    /// Condvar broadcast paired with [`DirectoryVersion`].
    pub(crate) struct VersionSignal {
        version: Mutex<u64>,
        cv: Condvar,
    }

    impl VersionSignal {
        pub(crate) fn new(initial: u64) -> Self {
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

        pub(crate) fn notify_all(&self) {
            let _guard = self.version.lock().unwrap_or_else(|e| e.into_inner());
            self.cv.notify_all();
        }

        /// Wait until `version > after`, `stop` is signaled, or `timeout` elapses.
        ///
        /// Returns `(current_version, stopped)`.
        pub(crate) fn wait_for_version_gt(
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

pub(super) use version_signal::{DirectoryVersion, VersionSignal};

pub(super) struct StoredJobTunnel {
    pub(super) hostname: String,
    pub(super) tunnel_id: [u8; 16],
    pub(super) generation: u64,
    pub(super) created_at_unix_ms: u64,
}

pub(super) struct IngressDirectoryInner {
    pub(super) apps_domain: String,
    pub(super) reserved_domains: BTreeSet<String>,
    pub(super) directory_version: DirectoryVersion,
    pub(super) active_wildcard_cert_id: Option<u64>,
    pub(super) custom_domains: BTreeMap<String, CustomDomainRecord>,
    pub(super) routes: BTreeMap<String, IngressRouteRecord>,
    pub(super) acme_http01: HashMap<(String, String), AcmeHttp01Challenge>,
    /// `service_id -> hosts` of its replica-pool routes; mirrors `routes`.
    pub(super) service_hosts: HashMap<String, BTreeSet<String>>,
    /// `job_id -> (port -> tunnel metadata)` for routes owned by a sandbox job; mirrors `routes`.
    pub(super) job_tunnels: BTreeMap<JobId, BTreeMap<u16, StoredJobTunnel>>,
    /// Total count of live job tunnels across all jobs in `job_tunnels`.
    pub(super) total_tunnels: usize,
    /// Server-wide cap on live job tunnels (default [`MAX_TUNNELS_TOTAL`]).
    pub(super) max_tunnels_total: usize,
    /// Platform labels freed by a delete, held for their last owner (see [`ReleasedLabels`]).
    pub(super) released: ReleasedLabels,
}

/// Summary of one job-owned tunnel route stored in [`IngressDirectory`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JobTunnelRecord {
    pub(crate) tunnel_id: [u8; 16],
    pub(crate) hostname: String,
    pub(crate) service_id: String,
    pub(crate) tenant_id: ProjectId,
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
pub(super) struct ReleasedLabels {
    /// `host -> (last owner, when it was freed)`.
    pub(super) by_host: HashMap<String, (ProjectId, Instant)>,
    pub(super) by_tenant: HashMap<ProjectId, VecDeque<String>>,
}

impl ReleasedLabels {
    /// The tenant `host` is held for, if the hold is still running.
    pub(super) fn holder(&self, host: &str, now: Instant) -> Option<ProjectId> {
        self.by_host
            .get(host)
            .filter(|(_, at)| now.saturating_duration_since(*at) < RELEASED_LABEL_HOLD)
            .map(|(tid, _)| *tid)
    }

    pub(super) fn release(&mut self, host: String, tenant_id: ProjectId, now: Instant) {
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

    pub(super) fn forget(&mut self, host: &str) {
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

pub(super) fn effective_service_auth(
    guard: &IngressDirectoryInner,
    service_id: &str,
) -> Option<(ProjectId, ServiceAuthMode)> {
    let mut found: Option<(ProjectId, ServiceAuthMode)> = None;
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

pub(super) fn index_route(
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

pub(super) fn remove_route_locked(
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
