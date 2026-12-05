use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, RwLock};

use rvisor_protocol::{JobId, ProjectId};

use super::hostname::{normalize_dns_label, now_unix_ms};

/// Default platform apps wildcard base domain.
pub const DEFAULT_APPS_DOMAIN: &str = "apps.rvisor.local";
/// Sentinel tenant ID owning the platform wildcard TLS certificate.
pub const PLATFORM_WILDCARD_TENANT_ID: ProjectId = 0;
/// Sentinel certificate ID for the default platform wildcard certificate.
pub const PLATFORM_WILDCARD_CERT_ID: u64 = 1;
/// Maximum number of active tunnels a single sandbox job may own.
pub const MAX_TUNNELS_PER_JOB: usize = 16;
/// Global cap on active sandbox tunnels across the entire API server.
pub const MAX_TUNNELS_TOTAL: usize = 16_384;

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
    CertificateNotFound { tenant_id: ProjectId, cert_id: u64 },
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
    pub tenant_id: ProjectId,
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
    by_tenant: BTreeMap<(ProjectId, String), AliasBinding>,
    by_network: HashMap<u64, NetworkAliases>,
}

struct NetworkAliases {
    tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
    pub fn get(&self, tenant_id: ProjectId, raw_alias: &str) -> Option<AliasBinding> {
        let alias = normalize_dns_label(raw_alias).ok()?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.by_tenant.get(&(tenant_id, alias)).cloned()
    }

    /// Delete `(tenant_id, alias)` and return the removed binding if present.
    pub fn delete(&self, tenant_id: ProjectId, raw_alias: &str) -> Option<AliasBinding> {
        let alias = normalize_dns_label(raw_alias).ok()?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let removed = guard.by_tenant.remove(&(tenant_id, alias))?;
        guard.remove_network_alias(&removed);
        Some(removed)
    }

    /// List all aliases owned by `tenant_id`.
    pub fn list_for_tenant(&self, tenant_id: ProjectId) -> Vec<AliasBinding> {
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

    /// Network-scoped lookup returning both the owning [`ProjectId`] and [`JobId`].
    pub fn lookup_by_network_owner(
        &self,
        network_id: u64,
        raw_alias: &str,
    ) -> Option<(ProjectId, JobId)> {
        let alias = normalize_dns_label(raw_alias).ok()?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let network = guard.by_network.get(&network_id)?;
        Some((network.tenant_id, *network.aliases.get(&alias)?))
    }

    /// Return the first lexicographic alias bound to `(tenant_id, job_id)`, if any.
    pub(crate) fn alias_for_job(&self, tenant_id: ProjectId, job_id: JobId) -> Option<String> {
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

    /// Build a `(ProjectId, JobId) -> alias` map for all aliases (or one tenant when filtered).
    pub(crate) fn aliases_by_job(
        &self,
        tenant_filter: Option<ProjectId>,
    ) -> HashMap<(ProjectId, JobId), String> {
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
