use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, ProjectId};

use crate::service_auth::ServiceAuthMode;
use crate::tenancy::{constant_time_eq, encode_hex, fill_random_bytes};

use super::aliases::{
    DEFAULT_APPS_DOMAIN, DirectoryError, MAX_TUNNELS_TOTAL, PLATFORM_WILDCARD_CERT_ID,
    PLATFORM_WILDCARD_TENANT_ID,
};
use super::hostname::{
    is_reserved_control_domain, is_under_domain, normalize_dns_label, normalize_hostname,
    now_unix_ms,
};
use super::ingress_model::{
    AcmeHttp01Challenge, CustomDomainRecord, DirectoryVersion, DomainKind, DomainOwnership,
    ExposureMode, IngressDirectoryInner, IngressLookupOutcome, IngressLookupRecord,
    IngressRouteRecord, IngressServiceLookup, IngressTarget, PatchUpsertOutcome, ReleasedLabels,
    ReplicaAddress, ReplicaPoolPatch, ReplicaState, ServicePoolVersion, TargetInput, VersionSignal,
    effective_service_auth, format_directory_epoch, index_route, remove_route_locked,
};

/// Thread-safe shared-address ingress name & service directory (Issue #105).
#[derive(Clone)]
pub struct IngressDirectory {
    pub(super) inner: Arc<RwLock<IngressDirectoryInner>>,
    pub(super) version_signal: Arc<VersionSignal>,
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

    /// Advance `directory_version` by 1 and wake long-poll waiters (used when
    /// control-plane routing metadata such as server-template variants changes).
    pub fn bump_directory_version(&self) -> u64 {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.directory_version.bump(&self.version_signal)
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
        tenant_id: ProjectId,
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
        _tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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

    /// Whether a routable route of `tenant_id` for `service_id` is either owned by `job_id`
    /// (single-sandbox job tunnel, including while paused with zero active replicas) or lists
    /// `job_id` as a replica of its pool.
    pub(crate) fn service_owns_or_lists_job(
        &self,
        tenant_id: ProjectId,
        service_id: &str,
        job_id: JobId,
    ) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.service_hosts.get(service_id).is_some_and(|hosts| {
            hosts.iter().filter_map(|h| guard.routes.get(h)).any(|r| {
                r.tenant_id == tenant_id
                    && is_route_routable(r, &guard)
                    && (r.owner_job_id == Some(job_id)
                        || matches!(
                            &r.target,
                            IngressTarget::ReplicaPool { replicas, .. }
                                if replicas.iter().any(|rep| rep.job_id == job_id)
                        ))
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_route_replacing_inner(
        &self,
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
    ) -> Option<(ProjectId, ServiceAuthMode, u64, bool)> {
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
    pub fn service_auth(&self, service_id: &str) -> Option<(ProjectId, ServiceAuthMode, u64)> {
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
                    owner_job_id: route.owner_job_id,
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
                            owner_job_id: route.owner_job_id,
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

        let mut owner_tenant: Option<ProjectId> = None;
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
