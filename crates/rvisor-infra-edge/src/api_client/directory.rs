use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, ProjectId};

use crate::blackout::derive_sandbox_ipv6;
use crate::proxy_tier::{
    AcmeChallengeLookup, BalancingPolicy, IngressDirectory, IngressResolveError, ReplicaHealth,
    ResolvedService, ServicePool, is_valid_acme_token, normalize_hostname,
};
use crate::service_router::{VariantRoutingConfig, VariantRoutingSource};

use super::auto_resume::{ReadyMemberActivation, ReadyMemberEndpoint};
use super::codec::json;
use super::config::ApiIngressDirectoryConfig;
use super::http::{HttpApiClient, percent_encode_query};
use super::parsers::{
    api_error, current_unix_ms, normalize_cache_key, optional_directory_stamp, optional_u64,
    parse_error_envelope, parse_ingress_lookup, parse_job_id, required_str,
};
use super::types::{
    ApiClientError, ApiDomainKind, ApiIngressLookup, ApiIngressTarget, ApiOwnershipState,
    ApiReplicaPoolTarget, ApiReplicaState, ApiSingleJobTarget, AutoResumeTarget,
};
use super::variants::to_service_router_rule;
use super::watcher::{DirectoryRefreshCallback, WatcherShared, on_directory_restart};

/// Above this many cached hostnames, expired entries are swept on insert, and a new negative
/// entry is dropped rather than stored if the sweep frees nothing.
pub const MAX_CACHED_HOSTS: usize = 4096;

enum CachedLookupEntry {
    Positive {
        resolved: ResolvedService,
        raw: Box<ApiIngressLookup>,
        directory_version: u64,
        expires_at: Instant,
    },
    Negative {
        error: IngressResolveError,
        directory_version: Option<u64>,
        expires_at: Instant,
    },
}

impl CachedLookupEntry {
    fn expires_at(&self) -> Instant {
        match self {
            Self::Positive { expires_at, .. } | Self::Negative { expires_at, .. } => *expires_at,
        }
    }

    fn directory_version(&self) -> Option<u64> {
        match self {
            Self::Positive {
                directory_version, ..
            } => Some(*directory_version),
            Self::Negative {
                directory_version, ..
            } => *directory_version,
        }
    }
}

/// Make room for `key`: sweep expired entries once the map is at [`MAX_CACHED_HOSTS`].
/// Returns `false` if it is still full and `key` is new.
fn make_room(by_host: &mut HashMap<String, CachedLookupEntry>, key: &str, now: Instant) -> bool {
    if by_host.len() < MAX_CACHED_HOSTS || by_host.contains_key(key) {
        return true;
    }
    by_host.retain(|_, e| e.expires_at() > now);
    by_host.len() < MAX_CACHED_HOSTS
}

struct DirectoryCacheState {
    by_host: HashMap<String, CachedLookupEntry>,
    /// Persistent live pools keyed by `service_id` so refreshes reconcile in-place
    /// without resetting active `InFlightLease` counters.
    pools_by_service: HashMap<String, Arc<ServicePool>>,
    /// Keys of `pools_by_service` whose pool is a `SingleJob` route's, not a replica pool's.
    single_job_services: HashSet<String>,
    /// Single-sandbox job tunnels configured for transparent `auto_resume` wake-up, keyed by
    /// `service_id`.
    auto_resume_targets: HashMap<String, AutoResumeTarget>,
    /// Highest `directory_version` applied to each service's live pool (`ReplicaPool` keyed by
    /// `service_id`, `SingleJob` keyed by `job:<job_id>`). Cleared when `directory_epoch`
    /// changes.
    applied_version_by_service: HashMap<String, u64>,
    /// Reverse index `service_id -> known normalized hostnames` for targeted invalidation.
    hostnames_by_service: HashMap<String, HashSet<String>>,
    /// Live multi-variant routing configs keyed by parent `service_id`.
    variant_routing_by_service: HashMap<String, VariantRoutingConfig>,
    /// Current `directory_epoch` observed from `rvisor-infra-api` (`None` before any stamped
    /// answer has been observed).
    directory_epoch: Option<u64>,
    /// Highest observed `directory_version` within `directory_epoch` across lookup, error, ACME,
    /// alias, wakeup, and version-poll calls.
    directory_version: u64,
    /// Number of `directory_epoch` changes observed after the initial epoch was learned.
    directory_restarts_observed: u64,
    /// Weak handles to paired [`DirectoryVersionWatcher`] instances notified outside `state` when
    /// `directory_epoch` changes.
    restart_listeners: Vec<Weak<WatcherShared>>,
    /// Callbacks invoked outside `state` whenever [`ApiIngressDirectory::activate_ready_member`]
    /// activates a ready member in a live [`ServicePool`].
    activation_listeners: Vec<DirectoryRefreshCallback>,
}

/// Apply the single epoch-scoped version rule to `st` under its write lock.
///
/// Known and accepted: an answer from an old epoch that arrives after a new epoch was adopted
/// flips the view back, and the next new-epoch answer flips it forward again; this is bounded by
/// the answers in flight when the API restarted, and each flip is counted.
fn record_epoch_version(
    st: &mut DirectoryCacheState,
    variant_routing_gen: &AtomicU64,
    epoch: u64,
    version: u64,
) -> Option<(u64, Vec<Arc<WatcherShared>>)> {
    match st.directory_epoch {
        None => {
            st.directory_epoch = Some(epoch);
            st.directory_version = version;
            None
        }
        Some(current) if current == epoch => {
            if version > st.directory_version {
                st.directory_version = version;
            }
            None
        }
        Some(_) => {
            st.directory_epoch = Some(epoch);
            st.directory_version = version;
            st.applied_version_by_service.clear();
            st.by_host.clear();
            if !st.variant_routing_by_service.is_empty() {
                st.variant_routing_by_service.clear();
                variant_routing_gen.fetch_add(1, Ordering::AcqRel);
            }
            st.directory_restarts_observed += 1;
            let new_gen = st.directory_restarts_observed;
            let mut listeners = Vec::new();
            st.restart_listeners.retain(|weak| {
                if let Some(shared) = weak.upgrade() {
                    listeners.push(shared);
                    true
                } else {
                    false
                }
            });
            Some((new_gen, listeners))
        }
    }
}

fn notify_directory_restart(restart: Option<(u64, Vec<Arc<WatcherShared>>)>) -> bool {
    let Some((new_gen, listeners)) = restart else {
        return false;
    };
    for listener in listeners {
        on_directory_restart(&listener, new_gen);
    }
    true
}

/// HTTP-backed [`IngressDirectory`] and [`AcmeChallengeLookup`] talking to `rvisor-infra-api`.
pub struct ApiIngressDirectory {
    config: ApiIngressDirectoryConfig,
    client: HttpApiClient,
    state: RwLock<DirectoryCacheState>,
    variant_routing_gen: AtomicU64,
}

impl ApiIngressDirectory {
    pub fn new(config: ApiIngressDirectoryConfig) -> Self {
        let client = HttpApiClient::new(config.client.clone());
        Self {
            config,
            client,
            state: RwLock::new(DirectoryCacheState {
                by_host: HashMap::new(),
                pools_by_service: HashMap::new(),
                single_job_services: HashSet::new(),
                auto_resume_targets: HashMap::new(),
                applied_version_by_service: HashMap::new(),
                hostnames_by_service: HashMap::new(),
                variant_routing_by_service: HashMap::new(),
                directory_epoch: None,
                directory_version: 0,
                directory_restarts_observed: 0,
                restart_listeners: Vec::new(),
                activation_listeners: Vec::new(),
            }),
            variant_routing_gen: AtomicU64::new(1),
        }
    }

    /// Register a caller-owned [`ServicePool`] for `pool.service_id()` so every subsequent
    /// applied lookup for that service reconciles this same `Arc<ServicePool>` in place.
    ///
    /// Returns [`ApiClientError::InvalidInput`] if `pool.service_id()` is empty or a pool is
    /// already present for that service (whether adopted earlier or created by a prior lookup).
    ///
    /// Every lookup targeting `pool.service_id()` must match `pool.tenant_id()`. A mismatched
    /// lookup fails closed with [`IngressResolveError::NotFound`] without mutating the adopted
    /// pool.
    pub fn adopt_service_pool(&self, pool: Arc<ServicePool>) -> Result<(), ApiClientError> {
        let service_id = pool.service_id();
        if service_id.trim().is_empty() {
            return Err(ApiClientError::InvalidInput(
                "cannot adopt service pool with empty service_id".into(),
            ));
        }
        let mut st = self.state.write().unwrap();
        if st.pools_by_service.contains_key(service_id) {
            return Err(ApiClientError::InvalidInput(format!(
                "service pool already registered for `{service_id}`"
            )));
        }
        st.pools_by_service.insert(service_id.to_owned(), pool);
        Ok(())
    }

    /// Return the current observed `directory_epoch` from `rvisor-infra-api`, if any.
    pub fn directory_epoch(&self) -> Option<u64> {
        self.state.read().unwrap().directory_epoch
    }

    /// Return the latest observed `directory_version` from `rvisor-infra-api`.
    pub fn directory_version(&self) -> u64 {
        self.state.read().unwrap().directory_version
    }

    /// Return the number of `directory_epoch` changes observed by this directory client.
    pub fn directory_restarts_observed(&self) -> u64 {
        self.state.read().unwrap().directory_restarts_observed
    }

    /// Record an observed `(directory_epoch, directory_version)` pair, returning `true` if the
    /// epoch changed and reset directory state.
    pub fn observe_directory_version(&self, epoch: u64, version: u64) -> bool {
        let restart = {
            let mut st = self.state.write().unwrap();
            record_epoch_version(&mut st, &self.variant_routing_gen, epoch, version)
        };
        notify_directory_restart(restart)
    }

    pub(super) fn observe_stamp(&self, stamp: Option<(u64, u64)>) {
        if let Some((epoch, ver)) = stamp {
            self.observe_directory_version(epoch, ver);
        }
    }

    pub(super) fn directory_state_snapshot(&self) -> (u64, Option<u64>, u64) {
        let st = self.state.read().unwrap();
        (
            st.directory_restarts_observed,
            st.directory_epoch,
            st.directory_version,
        )
    }

    pub(super) fn register_restart_listener(&self, listener: Weak<WatcherShared>) -> u64 {
        let mut st = self.state.write().unwrap();
        st.restart_listeners.retain(|w| w.strong_count() > 0);
        st.restart_listeners.push(listener);
        st.directory_restarts_observed
    }

    /// Register a callback invoked outside all directory locks whenever
    /// [`Self::activate_ready_member`] activates a ready member for a service.
    pub fn register_activation_listener(&self, cb: DirectoryRefreshCallback) {
        self.state.write().unwrap().activation_listeners.push(cb);
    }

    /// Immediately activate a ready member in an existing live [`ServicePool`] (e.g. from an
    /// inline `/resume` response or an authenticated `POST /internal/v1/ingress/activate` push),
    /// bypassing `tunnel_watcher` / version long-poll latency.
    ///
    /// Returns:
    /// - `Ok(true)` when the member was upserted healthy and activation listeners were notified.
    /// - `Ok(false)` when `directory_version` is older than the service's already-applied version
    ///   within the current epoch (stale push ignored without mutating the pool).
    /// - `Err(ApiClientError::InvalidInput(_))` for an empty `service_id` or port `0`.
    /// - `Err(ApiClientError::ApiError { status: 404, code: "service_not_found", .. })` if no
    ///   live pool exists for `service_id` (fail-closed; never fabricates an unknown pool).
    /// - `Err(ApiClientError::ApiError { status: 403, code: "tenant_mismatch" | "job_mismatch", .. })`
    ///   if `tenant_id` disagrees with the pool or `job_id` disagrees with the registered
    ///   `auto_resume` target.
    pub fn activate_ready_member(
        &self,
        activation: ReadyMemberActivation,
    ) -> Result<bool, ApiClientError> {
        let service_id = activation.service_id.trim();
        if service_id.is_empty() {
            return Err(ApiClientError::InvalidInput("empty service_id".into()));
        }

        let endpoint = match activation.endpoint {
            ReadyMemberEndpoint::Addr(addr) => {
                if addr.port() == 0 {
                    return Err(ApiClientError::InvalidInput(
                        "ready member endpoint port must be non-zero".into(),
                    ));
                }
                addr
            }
            ReadyMemberEndpoint::Port(port) => {
                if port == 0 {
                    return Err(ApiClientError::InvalidInput(
                        "ready member port must be non-zero".into(),
                    ));
                }
                SocketAddr::from((
                    derive_sandbox_ipv6(self.config.data_prefix_48, activation.job_id),
                    port,
                ))
            }
        };

        let (activated, restart, listeners) = {
            let mut st = self.state.write().unwrap();

            let Some(pool) = st.pools_by_service.get(service_id).cloned() else {
                return Err(ApiClientError::ApiError {
                    status: 404,
                    code: "service_not_found".into(),
                    directory_epoch: activation.directory_epoch,
                    directory_version: activation.directory_version,
                });
            };

            if activation
                .tenant_id
                .is_some_and(|tid| tid != pool.tenant_id())
            {
                return Err(ApiClientError::ApiError {
                    status: 403,
                    code: "tenant_mismatch".into(),
                    directory_epoch: activation.directory_epoch,
                    directory_version: activation.directory_version,
                });
            }

            if st
                .auto_resume_targets
                .get(service_id)
                .is_some_and(|target| target.job_id != activation.job_id)
            {
                return Err(ApiClientError::ApiError {
                    status: 403,
                    code: "job_mismatch".into(),
                    directory_epoch: activation.directory_epoch,
                    directory_version: activation.directory_version,
                });
            }

            let restart = activation
                .directory_epoch
                .zip(activation.directory_version)
                .and_then(|(epoch, ver)| {
                    record_epoch_version(&mut st, &self.variant_routing_gen, epoch, ver)
                });

            if activation.directory_version.is_some_and(|ver| {
                st.applied_version_by_service
                    .get(service_id)
                    .is_some_and(|&applied| ver < applied)
            }) {
                (false, restart, Vec::new())
            } else {
                pool.upsert_replica_state(activation.job_id, endpoint, true, None);
                if let Some(ver) = activation.directory_version {
                    st.applied_version_by_service
                        .insert(service_id.to_owned(), ver);
                }
                if let Some(hosts) = st.hostnames_by_service.get(service_id).cloned() {
                    for host in hosts {
                        if matches!(
                            st.by_host.get(&host),
                            Some(CachedLookupEntry::Negative { .. })
                        ) {
                            st.by_host.remove(&host);
                        }
                    }
                }
                let listeners = st.activation_listeners.clone();
                (true, restart, listeners)
            }
        };

        notify_directory_restart(restart);
        if activated {
            for cb in listeners {
                cb(service_id);
            }
        }
        Ok(activated)
    }

    /// Convenience wrapper around [`Self::activate_ready_member`] for a direct socket endpoint.
    pub fn activate_ready_member_endpoint(
        &self,
        service_id: impl Into<String>,
        job_id: JobId,
        endpoint: SocketAddr,
    ) -> Result<bool, ApiClientError> {
        self.activate_ready_member(ReadyMemberActivation {
            service_id: service_id.into(),
            job_id,
            endpoint: ReadyMemberEndpoint::Addr(endpoint),
            tenant_id: None,
            directory_epoch: None,
            directory_version: None,
        })
    }

    /// Convenience wrapper around [`Self::activate_ready_member`] for a guest port whose IPv6
    /// address is derived from `(data_prefix_48, job_id)`.
    pub fn activate_ready_member_port(
        &self,
        service_id: impl Into<String>,
        job_id: JobId,
        port: u16,
    ) -> Result<bool, ApiClientError> {
        self.activate_ready_member(ReadyMemberActivation {
            service_id: service_id.into(),
            job_id,
            endpoint: ReadyMemberEndpoint::Port(port),
            tenant_id: None,
            directory_epoch: None,
            directory_version: None,
        })
    }

    /// Notify the directory that an existing member of `service_id` rolled back in-place under
    /// the exact same `job_id`.
    ///
    /// Preserves the positive hostname cache, `auto_resume_targets`, variant routing config, and
    /// `ServicePool` membership with zero teardown while advancing the replica's `reset_gen` so
    /// [`crate::service_router::ServiceRouter`] evicts all pooled pre-rollback upstream
    /// connections before the next request.
    pub fn notify_member_rollback(
        &self,
        service_id: &str,
        job_id: JobId,
        tenant_id: Option<ProjectId>,
    ) -> Result<u64, ApiClientError> {
        let service_id = service_id.trim();
        if service_id.is_empty() {
            return Err(ApiClientError::InvalidInput("empty service_id".into()));
        }

        let st = self.state.read().unwrap();
        let Some(pool) = st.pools_by_service.get(service_id) else {
            return Err(ApiClientError::ApiError {
                status: 404,
                code: "service_not_found".into(),
                directory_epoch: None,
                directory_version: None,
            });
        };
        if tenant_id.is_some_and(|tid| tid != pool.tenant_id()) {
            return Err(ApiClientError::ApiError {
                status: 403,
                code: "tenant_mismatch".into(),
                directory_epoch: None,
                directory_version: None,
            });
        }
        if st
            .auto_resume_targets
            .get(service_id)
            .is_some_and(|target| target.job_id != job_id)
        {
            return Err(ApiClientError::ApiError {
                status: 403,
                code: "job_mismatch".into(),
                directory_epoch: None,
                directory_version: None,
            });
        }
        pool.mark_replica_reset(job_id)
            .ok_or_else(|| ApiClientError::ApiError {
                status: 404,
                code: "member_not_found".into(),
                directory_epoch: None,
                directory_version: None,
            })
    }

    /// Return the [`AutoResumeTarget`] registered for `service_id`, if it is a single-sandbox
    /// job tunnel with `auto_resume` enabled.
    pub fn auto_resume_target(&self, service_id: &str) -> Option<AutoResumeTarget> {
        self.state
            .read()
            .unwrap()
            .auto_resume_targets
            .get(service_id)
            .copied()
    }

    /// Explicitly register an [`AutoResumeTarget`] for `service_id` (useful for direct wiring
    /// and tests).
    pub fn register_auto_resume_target(
        &self,
        service_id: impl Into<String>,
        target: AutoResumeTarget,
    ) {
        self.state
            .write()
            .unwrap()
            .auto_resume_targets
            .insert(service_id.into(), target);
    }

    /// Remove any [`AutoResumeTarget`] registered for `service_id`.
    pub fn clear_auto_resume_target(&self, service_id: &str) {
        self.state
            .write()
            .unwrap()
            .auto_resume_targets
            .remove(service_id);
    }

    /// Return the sorted `service_id`s of the replica pools in `pools_by_service`.
    ///
    /// Pools of single-job routes and single-sandbox `auto_resume` job tunnels are left out so
    /// [`crate::load_report::LoadReporter`] does not post `/v1/internal/ingress/wakeup` for them:
    /// those routes are woken via `POST /v1/sandboxes/<job_id>/resume` instead of replica-pool
    /// autoscaling.
    pub fn replica_pool_service_ids(&self) -> Vec<String> {
        let st = self.state.read().unwrap();
        let mut ids: Vec<String> = st
            .pools_by_service
            .keys()
            .filter(|id| {
                !st.single_job_services.contains(*id) && !st.auto_resume_targets.contains_key(*id)
            })
            .cloned()
            .collect();
        drop(st);
        ids.sort();
        ids
    }

    /// Return the latest reconciled [`VariantRoutingConfig`] for `service_id`, if the service
    /// has multi-variant routing configured in `GET /v1/ingress/lookup`.
    pub fn variant_routing_for_service(&self, service_id: &str) -> Option<VariantRoutingConfig> {
        self.state
            .read()
            .unwrap()
            .variant_routing_by_service
            .get(service_id)
            .cloned()
    }

    /// Return the number of currently cached hostname entries (positive + negative).
    pub fn cache_len(&self) -> usize {
        self.state.read().unwrap().by_host.len()
    }

    /// Return a non-expired cached [`ApiIngressLookup`] for `hostname`, if present.
    pub fn cached_lookup(&self, hostname: &str) -> Option<ApiIngressLookup> {
        let key = normalize_cache_key(hostname)?;
        let now = Instant::now();
        let st = self.state.read().unwrap();
        match st.by_host.get(&key) {
            Some(CachedLookupEntry::Positive {
                raw, expires_at, ..
            }) if now < *expires_at => Some((**raw).clone()),
            _ => None,
        }
    }

    /// Invalidate a single hostname from the lookup cache.
    ///
    /// Live [`ServicePool`] instances are preserved so the next refresh reconciles them in-place.
    pub fn invalidate_hostname(&self, host: &str) {
        let Some(key) = normalize_cache_key(host) else {
            return;
        };
        self.state.write().unwrap().by_host.remove(&key);
    }

    /// Invalidate all cached hostnames mapped to `service_id`, returning those hostnames.
    ///
    /// Live [`ServicePool`] instances are preserved so subsequent refreshes reconcile in-place.
    pub fn invalidate_service(&self, service_id: &str) -> Vec<String> {
        let mut st = self.state.write().unwrap();
        let hosts: Vec<String> = st
            .hostnames_by_service
            .get(service_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        for host in &hosts {
            st.by_host.remove(host);
        }
        hosts
    }

    /// Invalidate every cached hostname entry while preserving live [`ServicePool`] instances.
    pub fn invalidate_all(&self) {
        self.state.write().unwrap().by_host.clear();
    }

    /// Query `GET /internal/v1/ingress/lookup?host=<key>` without observing the version yet so callers can
    /// atomically reset (on epoch change) and apply the response in one write-lock section.
    fn fetch_lookup_raw(&self, key: &str) -> Result<ApiIngressLookup, ApiClientError> {
        let path = format!(
            "/internal/v1/ingress/lookup?host={}",
            percent_encode_query(key)
        );
        let resp = self.client.request(
            "GET",
            &path,
            None,
            self.config.client.bearer_token.as_deref(),
            self.config.client.io_timeout,
        )?;

        if resp.status == 200 {
            return parse_ingress_lookup(
                &resp.body,
                self.config.default_reported_load_max_staleness_ms,
                self.config.default_drain_timeout_ms,
                self.config.data_prefix_48,
            );
        }

        let (code, stamp) = parse_error_envelope(&resp.body)?;
        Err(api_error(resp.status, code, stamp))
    }

    /// Query `GET /internal/v1/ingress/lookup?host=<normalized_sni>` directly without consulting the cache.
    ///
    /// Updates the tracked `(directory_epoch, directory_version)` on both `200 OK` and
    /// deterministic `4xx` responses.
    pub fn lookup_raw(&self, hostname: &str) -> Result<ApiIngressLookup, ApiClientError> {
        let key = normalize_cache_key(hostname)
            .ok_or_else(|| ApiClientError::InvalidInput("empty hostname".into()))?;
        let result = self.fetch_lookup_raw(&key);
        match &result {
            Ok(lookup) => {
                self.observe_directory_version(lookup.directory_epoch, lookup.directory_version);
            }
            Err(ApiClientError::ApiError {
                directory_epoch,
                directory_version,
                ..
            }) => self.observe_stamp(directory_epoch.zip(*directory_version)),
            Err(_) => {}
        }
        result
    }

    /// Query `GET /internal/v1/ingress/acme/{host}/{token}` for an active ACME HTTP-01 challenge response.
    ///
    /// Returns `Ok(Some(key_authorization))` on `200 OK` and `Ok(None)` on `404 Not Found`.
    pub fn lookup_acme_http01(
        &self,
        host: &str,
        token: &str,
    ) -> Result<Option<String>, ApiClientError> {
        let normalized_host = normalize_hostname(host)
            .map_err(|_| ApiClientError::InvalidInput(format!("invalid acme host `{host}`")))?;
        if !is_valid_acme_token(token) {
            return Err(ApiClientError::InvalidInput(format!(
                "invalid acme token `{token}`"
            )));
        }

        let path = format!("/internal/v1/ingress/acme/{normalized_host}/{token}");
        let resp = self.client.request(
            "GET",
            &path,
            None,
            self.config.client.bearer_token.as_deref(),
            self.config.client.io_timeout,
        )?;

        if resp.status == 404 {
            let (_, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Ok(None);
        }

        if resp.status != 200 {
            let (code, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Err(api_error(resp.status, code, stamp));
        }

        let val = json::parse_bytes(&resp.body)?;
        let obj = val.as_object().ok_or_else(|| {
            ApiClientError::InvalidResponse("acme response is not a JSON object".into())
        })?;
        let stamp = optional_directory_stamp(obj)?;
        let key_auth = required_str(obj, "key_authorization")?;
        if key_auth.is_empty() {
            return Err(ApiClientError::InvalidResponse(
                "acme `key_authorization` is empty".into(),
            ));
        }
        self.observe_stamp(stamp);
        Ok(Some(key_auth.to_owned()))
    }

    /// Query `GET /internal/v1/aliases?network_id=<u64>&alias=<name>` to resolve a private
    /// network service alias to its [`JobId`].
    ///
    /// Returns `Ok(Some(job_id))` on `200 OK` and `Ok(None)` on `404 Not Found`.
    pub fn lookup_network_alias(
        &self,
        network_id: u64,
        alias: &str,
    ) -> Result<Option<JobId>, ApiClientError> {
        Ok(self
            .lookup_network_alias_with_owner(network_id, alias)?
            .map(|(_, job_id)| job_id))
    }

    /// Alias for [`Self::lookup_network_alias`].
    pub fn lookup_alias(
        &self,
        network_id: u64,
        alias: &str,
    ) -> Result<Option<JobId>, ApiClientError> {
        self.lookup_network_alias(network_id, alias)
    }

    /// Query `GET /internal/v1/aliases?network_id=<u64>&alias=<name>` and return both the
    /// optional owning `tenant_id` (always returned by `rvisor-infra-api`) and target [`JobId`].
    pub fn lookup_network_alias_with_owner(
        &self,
        network_id: u64,
        alias: &str,
    ) -> Result<Option<(Option<ProjectId>, JobId)>, ApiClientError> {
        let trimmed = alias.trim();
        if trimmed.is_empty() {
            return Err(ApiClientError::InvalidInput("empty network alias".into()));
        }
        let path = format!(
            "/internal/v1/aliases?network_id={network_id}&alias={}",
            percent_encode_query(trimmed)
        );
        let resp = self.client.request(
            "GET",
            &path,
            None,
            self.config.client.bearer_token.as_deref(),
            self.config.client.io_timeout,
        )?;

        if resp.status == 404 {
            let (_, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Ok(None);
        }
        if resp.status != 200 {
            let (code, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Err(api_error(resp.status, code, stamp));
        }

        let val = json::parse_bytes(&resp.body)?;
        let obj = val.as_object().ok_or_else(|| {
            ApiClientError::InvalidResponse("alias response is not a JSON object".into())
        })?;
        let stamp = optional_directory_stamp(obj)?;
        let owner_tenant_id = optional_u64(obj, "tenant_id")?;
        let job_id_str = required_str(obj, "job_id")?;
        let job_id = parse_job_id(job_id_str)?;
        self.observe_stamp(stamp);
        Ok(Some((owner_tenant_id, job_id)))
    }

    /// Return a snapshot of all known normalized hostnames registered for `service_id`.
    pub(super) fn hostnames_for_service(&self, service_id: &str) -> Vec<String> {
        self.state
            .read()
            .unwrap()
            .hostnames_by_service
            .get(service_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Query `GET /v1/ingress/lookup` for `hostname` without consulting the cache, applying the
    /// result to the cache and live pool under the monotonic version rule.
    ///
    /// Returns `Ok(resolved)` or a definitive negative error (`NotFound`,
    /// `ReservedPlatformDomain`, `CustomDomainUnverified`, `CustomDomainRevoked`) when the API
    /// returned a definitive answer, or `Err(IngressResolveError::Unavailable)` on a transient
    /// failure (5xx, transport error, or non-scoped auth failure that is not cached).
    pub fn refresh_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        let Some(key) = normalize_cache_key(hostname) else {
            return Err(IngressResolveError::NotFound);
        };
        self.fetch_and_apply_hostname(&key)
    }

    /// Reconcile a fresh [`ApiIngressLookup`] into the cache and live [`ServicePool`] map.
    pub(super) fn apply_lookup_to_cache(
        &self,
        cache_key: &str,
        lookup: ApiIngressLookup,
    ) -> Result<ResolvedService, IngressResolveError> {
        let now = Instant::now();

        // Fail-closed checks even on HTTP 200 if server marks routable=false or custom domain unverified.
        let fail_closed = if !lookup.routable {
            Some(match lookup.ownership_state {
                ApiOwnershipState::PendingOwnership => IngressResolveError::CustomDomainUnverified,
                ApiOwnershipState::Revoked => IngressResolveError::CustomDomainRevoked,
                _ => IngressResolveError::NotFound,
            })
        } else if lookup.domain_kind == ApiDomainKind::Custom
            && lookup.ownership_state != ApiOwnershipState::Verified
        {
            Some(match lookup.ownership_state {
                ApiOwnershipState::Revoked => IngressResolveError::CustomDomainRevoked,
                _ => IngressResolveError::CustomDomainUnverified,
            })
        } else {
            None
        };
        if let Some(err) = fail_closed {
            let svc_id = lookup.target.service_id();
            self.store_negative_cache(
                cache_key,
                Some(svc_id.as_ref()),
                err.clone(),
                Some((lookup.directory_epoch, lookup.directory_version)),
                now,
            );
            return Err(err);
        }

        let now_ms = current_unix_ms();
        let (resolved, restart) = {
            let mut st = self.state.write().unwrap();
            let restart = record_epoch_version(
                &mut st,
                &self.variant_routing_gen,
                lookup.directory_epoch,
                lookup.directory_version,
            );

            let host_has_newer = st
                .by_host
                .get(cache_key)
                .and_then(CachedLookupEntry::directory_version)
                .is_some_and(|v| v > lookup.directory_version);

            let (service_id, tenant_id, policy, scale_from_zero) = match &lookup.target {
                ApiIngressTarget::ReplicaPool(t) => (
                    t.service_id.clone(),
                    t.tenant_id,
                    t.balancing_policy.clone(),
                    t.scale_from_zero || (t.auto_resume && t.owner_job_id.is_some()),
                ),
                ApiIngressTarget::SingleJob(_) => (
                    lookup.target.service_id().into_owned(),
                    lookup.tenant_id,
                    BalancingPolicy::RoundRobin,
                    false,
                ),
            };

            let mut tenant_mismatch = st
                .pools_by_service
                .get(&service_id)
                .is_some_and(|existing| existing.tenant_id() != tenant_id);
            if !tenant_mismatch
                && let ApiIngressTarget::ReplicaPool(ref target) = lookup.target
                && let Some(ref vr) = target.variant_routing
            {
                for entry in &vr.variants {
                    if entry.target.tenant_id != target.tenant_id
                        || st
                            .pools_by_service
                            .get(&entry.target.service_id)
                            .is_some_and(|existing| existing.tenant_id() != entry.target.tenant_id)
                    {
                        tenant_mismatch = true;
                        break;
                    }
                }
            }
            if tenant_mismatch {
                // Fail closed without mutating the existing pool, recording `cache_key` under
                // `hostnames_by_service`, or advancing `applied_version_by_service`.
                if !host_has_newer && make_room(&mut st.by_host, cache_key, now) {
                    st.by_host.insert(
                        cache_key.to_owned(),
                        CachedLookupEntry::Negative {
                            error: IngressResolveError::NotFound,
                            directory_version: Some(lookup.directory_version),
                            expires_at: now + self.config.negative_ttl,
                        },
                    );
                }
                drop(st);
                notify_directory_restart(restart);
                return Err(IngressResolveError::NotFound);
            }

            st.hostnames_by_service
                .entry(service_id.clone())
                .or_default()
                .insert(cache_key.to_owned());

            let service_has_newer = st
                .applied_version_by_service
                .get(&service_id)
                .is_some_and(|&v| lookup.directory_version < v);

            let (resolved, should_cache) = if service_has_newer {
                let resolved = if host_has_newer
                    && let Some(CachedLookupEntry::Positive { resolved, .. }) =
                        st.by_host.get(cache_key)
                {
                    resolved.clone()
                } else {
                    let pool = match st.pools_by_service.get(&service_id) {
                        Some(existing) => Arc::clone(existing),
                        None => Arc::new(ServicePool::new(
                            service_id.clone(),
                            tenant_id,
                            policy,
                            scale_from_zero,
                        )),
                    };
                    ResolvedService {
                        service_id,
                        tenant_id,
                        exposure: lookup.exposure_mode,
                        matched_hostname: lookup.hostname.clone(),
                        is_custom_domain: lookup.domain_kind == ApiDomainKind::Custom,
                        cert_id: lookup.cert_id,
                        pool,
                    }
                };
                (resolved, false)
            } else {
                let pool = match st.pools_by_service.get(&service_id) {
                    Some(existing) => {
                        let pool = Arc::clone(existing);
                        if matches!(&lookup.target, ApiIngressTarget::ReplicaPool(_)) {
                            pool.set_policy(policy);
                            pool.set_scale_from_zero(scale_from_zero);
                        }
                        pool
                    }
                    None => {
                        let pool = Arc::new(ServicePool::new(
                            service_id.clone(),
                            tenant_id,
                            policy,
                            scale_from_zero,
                        ));
                        st.pools_by_service
                            .insert(service_id.clone(), Arc::clone(&pool));
                        pool
                    }
                };

                match &lookup.target {
                    ApiIngressTarget::ReplicaPool(target) => {
                        pool.set_hold_settings(
                            target.hold_timeout_ms.map(Duration::from_millis),
                            target.max_held.map(|n| n as usize),
                        );
                        reconcile_replica_pool(&pool, target, now_ms);
                        st.single_job_services.remove(&service_id);
                        if target.auto_resume
                            && let Some(job_id) = target.owner_job_id
                        {
                            st.auto_resume_targets.insert(
                                service_id.clone(),
                                AutoResumeTarget {
                                    job_id,
                                    tenant_id: target.tenant_id,
                                },
                            );
                        } else {
                            st.auto_resume_targets.remove(&service_id);
                        }
                        if let Some(ref vr) = target.variant_routing {
                            let mut vr_cfg = VariantRoutingConfig {
                                rules: vr.rules.iter().map(to_service_router_rule).collect(),
                                variants: HashMap::with_capacity(vr.variants.len()),
                                default_variant: vr.default_variant.clone(),
                                fallback_to_primary_pool: false,
                            };
                            for entry in &vr.variants {
                                let v_svc_id = &entry.target.service_id;
                                let variant_has_newer = st
                                    .applied_version_by_service
                                    .get(v_svc_id)
                                    .is_some_and(|&v| lookup.directory_version < v);
                                let vpool = if variant_has_newer {
                                    match st.pools_by_service.get(v_svc_id) {
                                        Some(existing) => Arc::clone(existing),
                                        None => {
                                            let p = Arc::new(ServicePool::new(
                                                v_svc_id.clone(),
                                                entry.target.tenant_id,
                                                entry.target.balancing_policy.clone(),
                                                entry.target.scale_from_zero,
                                            ));
                                            st.pools_by_service
                                                .insert(v_svc_id.clone(), Arc::clone(&p));
                                            p
                                        }
                                    }
                                } else {
                                    let p = match st.pools_by_service.get(v_svc_id) {
                                        Some(existing) => {
                                            let p = Arc::clone(existing);
                                            p.set_policy(entry.target.balancing_policy.clone());
                                            p.set_scale_from_zero(entry.target.scale_from_zero);
                                            p
                                        }
                                        None => {
                                            let p = Arc::new(ServicePool::new(
                                                v_svc_id.clone(),
                                                entry.target.tenant_id,
                                                entry.target.balancing_policy.clone(),
                                                entry.target.scale_from_zero,
                                            ));
                                            st.pools_by_service
                                                .insert(v_svc_id.clone(), Arc::clone(&p));
                                            p
                                        }
                                    };
                                    p.set_hold_settings(
                                        entry.target.hold_timeout_ms.map(Duration::from_millis),
                                        entry.target.max_held.map(|n| n as usize),
                                    );
                                    reconcile_replica_pool(&p, &entry.target, now_ms);
                                    st.single_job_services.remove(v_svc_id);
                                    st.applied_version_by_service
                                        .insert(v_svc_id.clone(), lookup.directory_version);
                                    p
                                };
                                st.hostnames_by_service
                                    .entry(v_svc_id.clone())
                                    .or_default()
                                    .insert(cache_key.to_owned());
                                vr_cfg.variants.insert(entry.variant.clone(), vpool);
                            }
                            st.variant_routing_by_service
                                .insert(service_id.clone(), vr_cfg);
                            self.variant_routing_gen.fetch_add(1, Ordering::AcqRel);
                        } else if st.variant_routing_by_service.remove(&service_id).is_some() {
                            self.variant_routing_gen.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    ApiIngressTarget::SingleJob(target) => {
                        reconcile_single_job_pool(&pool, target);
                        st.single_job_services.insert(service_id.clone());
                        st.auto_resume_targets.remove(&service_id);
                        if st.variant_routing_by_service.remove(&service_id).is_some() {
                            self.variant_routing_gen.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                }
                st.applied_version_by_service
                    .insert(service_id.clone(), lookup.directory_version);

                let resolved = ResolvedService {
                    service_id,
                    tenant_id,
                    exposure: lookup.exposure_mode,
                    matched_hostname: lookup.hostname.clone(),
                    is_custom_domain: lookup.domain_kind == ApiDomainKind::Custom,
                    cert_id: lookup.cert_id,
                    pool,
                };
                (resolved, !host_has_newer)
            };

            if should_cache {
                let expires_at = now + self.config.positive_ttl;
                // A positive entry is a real route, so it is stored even when the sweep frees nothing.
                make_room(&mut st.by_host, cache_key, now);
                st.by_host.insert(
                    cache_key.to_owned(),
                    CachedLookupEntry::Positive {
                        resolved: resolved.clone(),
                        directory_version: lookup.directory_version,
                        raw: Box::new(lookup),
                        expires_at,
                    },
                );
            }
            (resolved, restart)
        };
        notify_directory_restart(restart);
        Ok(resolved)
    }

    /// A fresh positive or negative cache entry for a normalized `key`, without network I/O.
    fn cached_resolution(&self, key: &str) -> Option<Result<ResolvedService, IngressResolveError>> {
        let now = Instant::now();
        let st = self.state.read().unwrap();
        match st.by_host.get(key)? {
            CachedLookupEntry::Positive {
                resolved,
                expires_at,
                ..
            } if now < *expires_at => Some(Ok(resolved.clone())),
            CachedLookupEntry::Negative {
                error, expires_at, ..
            } if now < *expires_at => Some(Err(error.clone())),
            _ => None,
        }
    }

    pub(super) fn store_negative_cache(
        &self,
        cache_key: &str,
        service_id: Option<&str>,
        error: IngressResolveError,
        stamp: Option<(u64, u64)>,
        now: Instant,
    ) {
        let restart = {
            let mut st = self.state.write().unwrap();
            let restart = stamp.and_then(|(epoch, ver)| {
                record_epoch_version(&mut st, &self.variant_routing_gen, epoch, ver)
            });
            let stale = stamp.is_some_and(|(_, ver)| {
                let host_has_newer = st
                    .by_host
                    .get(cache_key)
                    .and_then(CachedLookupEntry::directory_version)
                    .is_some_and(|existing_ver| existing_ver > ver);
                let service_has_newer = service_id.is_some_and(|svc| {
                    st.applied_version_by_service
                        .get(svc)
                        .is_some_and(|&applied_ver| ver < applied_ver)
                });
                host_has_newer || service_has_newer
            });
            if !stale && make_room(&mut st.by_host, cache_key, now) {
                st.by_host.insert(
                    cache_key.to_owned(),
                    CachedLookupEntry::Negative {
                        error,
                        directory_version: stamp.map(|(_, ver)| ver),
                        expires_at: now + self.config.negative_ttl,
                    },
                );
            }
            restart
        };
        notify_directory_restart(restart);
    }

    /// Query the API directly for normalized `key` outside any cache lock and apply the result.
    fn fetch_and_apply_hostname(&self, key: &str) -> Result<ResolvedService, IngressResolveError> {
        match self.fetch_lookup_raw(key) {
            Ok(lookup) => self.apply_lookup_to_cache(key, lookup),
            Err(ApiClientError::ApiError {
                status: 403,
                ref code,
                directory_epoch,
                directory_version,
            }) if code == "forbidden" => {
                let stamp = directory_epoch.zip(directory_version);
                if self
                    .config
                    .client
                    .bearer_token
                    .as_deref()
                    .is_some_and(|t| t.starts_with("rvrt_"))
                {
                    // A scoped router token (`rvrt_...`) receives `403 forbidden` for any host
                    // outside its `(tenant_id, service_id)` scope (unknown, unverified, revoked,
                    // or another service), while a revoked/invalid token receives `401`.
                    self.store_negative_cache(
                        key,
                        None,
                        IngressResolveError::NotFound,
                        stamp,
                        Instant::now(),
                    );
                    Err(IngressResolveError::NotFound)
                } else {
                    // Auth/RBAC rejection (e.g., wrong bearer token): fail closed without
                    // misclassifying as `CustomDomainUnverified` or polluting the negative cache.
                    if let Some((epoch, ver)) = stamp {
                        self.observe_directory_version(epoch, ver);
                    }
                    Err(IngressResolveError::Unavailable)
                }
            }
            Err(ApiClientError::ApiError {
                status,
                code,
                directory_epoch,
                directory_version,
            }) if matches!(status, 400 | 403 | 404) => {
                let mapped = map_lookup_error(status, &code);
                self.store_negative_cache(
                    key,
                    None,
                    mapped.clone(),
                    directory_epoch.zip(directory_version),
                    Instant::now(),
                );
                Err(mapped)
            }
            Err(ApiClientError::ApiError {
                directory_epoch: Some(epoch),
                directory_version: Some(ver),
                ..
            }) => {
                self.observe_directory_version(epoch, ver);
                Err(IngressResolveError::Unavailable)
            }
            Err(_) => {
                // Fail closed on transient 5xx / transport / malformed errors without polluting
                // negative cache.
                Err(IngressResolveError::Unavailable)
            }
        }
    }
}

impl IngressDirectory for ApiIngressDirectory {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        let Some(key) = normalize_cache_key(hostname) else {
            return Err(IngressResolveError::NotFound);
        };

        if let Some(hit) = self.cached_resolution(&key) {
            return hit;
        }

        // Cache miss / expired: query API outside any cache lock.
        self.fetch_and_apply_hostname(&key)
    }

    fn get_service_pool(&self, service_id: &str) -> Option<Arc<ServicePool>> {
        self.state
            .read()
            .unwrap()
            .pools_by_service
            .get(service_id)
            .cloned()
    }

    fn resolve_hostname_cached(
        &self,
        hostname: &str,
    ) -> Option<Result<ResolvedService, IngressResolveError>> {
        match normalize_cache_key(hostname) {
            Some(key) => self.cached_resolution(&key),
            None => Some(Err(IngressResolveError::NotFound)),
        }
    }
}

impl VariantRoutingSource for ApiIngressDirectory {
    fn variant_routing_gen(&self) -> u64 {
        self.variant_routing_gen.load(Ordering::Acquire)
    }

    fn variant_routing_for_service(&self, service_id: &str) -> Option<VariantRoutingConfig> {
        ApiIngressDirectory::variant_routing_for_service(self, service_id)
    }
}

impl AcmeChallengeLookup for ApiIngressDirectory {
    fn lookup_challenge(&self, host: Option<&str>, token: &str) -> Option<String> {
        let host = host?;
        self.lookup_acme_http01(host, token).ok().flatten()
    }
}

/// Reconcile a live [`ServicePool`] against a fresh [`ApiReplicaPoolTarget`] snapshot:
/// - removes replicas that disappeared from the API response,
/// - adds/activates healthy replicas,
/// - marks draining replicas via [`ServicePool::begin_replica_drain`] (or inserts newly-draining
///   replicas atomically without an active window),
/// - marks unhealthy replicas ineligible without discarding active leases,
/// - updates guest-reported load scores,
/// - preserves existing `Arc<ReplicaRuntime>` and active `InFlightLease` counters!
fn reconcile_replica_pool(pool: &ServicePool, target: &ApiReplicaPoolTarget, now_ms: u64) {
    let drain_timeout = Duration::from_millis(target.drain_timeout_ms);
    let mut desired_ids: HashSet<JobId> = HashSet::with_capacity(target.replicas.len());
    for rep in &target.replicas {
        desired_ids.insert(rep.job_id);
    }

    // Track which replicas already exist in the pool before reconciliation.
    let existing_snapshot = pool.replica_snapshot();
    let mut existing_ids: HashSet<JobId> = HashSet::with_capacity(existing_snapshot.len());
    for (existing_id, _, _) in existing_snapshot {
        if !desired_ids.contains(&existing_id) {
            pool.remove_replica(existing_id);
        } else {
            existing_ids.insert(existing_id);
        }
    }

    for rep in &target.replicas {
        match rep.state {
            ApiReplicaState::Healthy => {
                pool.upsert_replica_state(rep.job_id, rep.endpoint, true, None);
            }
            ApiReplicaState::Draining => {
                if existing_ids.contains(&rep.job_id) {
                    // Existing replica transitioning to draining: keep its live ReplicaRuntime
                    // (and any active InFlightLease) and mark it draining via begin_replica_drain.
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, true, Some(drain_timeout));
                    pool.begin_replica_drain(rep.job_id, drain_timeout);
                } else {
                    // Newly observed replica already in draining state: insert directly as draining
                    // so no concurrent request can ever select it during a race window.
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, true, Some(drain_timeout));
                }
            }
            ApiReplicaState::Unhealthy => {
                if existing_ids.contains(&rep.job_id) {
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, false, None);
                    pool.set_replica_health(rep.job_id, ReplicaHealth::Unhealthy);
                } else {
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, false, None);
                }
            }
        }

        if let Some(score) = rep.reported_load_score {
            pool.update_reported_load(rep.job_id, score, now_ms);
        }
    }
}

fn reconcile_single_job_pool(pool: &ServicePool, target: &ApiSingleJobTarget) {
    for (existing_id, _, _) in pool.replica_snapshot() {
        if existing_id != target.job_id || target.endpoint.is_none() {
            pool.remove_replica(existing_id);
        }
    }
    if let Some(endpoint) = target.endpoint {
        pool.add_replica(target.job_id, endpoint);
    }
}

fn map_lookup_error(status: u16, code: &str) -> IngressResolveError {
    match (status, code) {
        (403, "reserved_domain") => IngressResolveError::ReservedPlatformDomain,
        (403, "domain_not_verified") => IngressResolveError::CustomDomainUnverified,
        (403, "domain_revoked") => IngressResolveError::CustomDomainRevoked,
        (403, _) => IngressResolveError::CustomDomainUnverified,
        _ => IngressResolveError::NotFound,
    }
}
