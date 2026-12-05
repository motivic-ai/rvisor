use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_protocol::ProjectId;

use super::aliases::{DirectoryError, PLATFORM_WILDCARD_TENANT_ID};
use super::hostname::{normalize_hostname, now_unix_ms};
use super::ingress_model::{DomainKind, DomainOwnership, IngressLookupOutcome};
use super::ingress_store::IngressDirectory;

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
    pub tenant_id: ProjectId,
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
    pub tenant_id: ProjectId,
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
    by_key: BTreeMap<(ProjectId, u64), CertificateMaterial>,
    /// Keyed strictly by `(tenant_id, normalized_hostname) -> cert_id` so one tenant
    /// can never overwrite or shadow another tenant's certificate index entry (B6).
    by_hostname: HashMap<(ProjectId, String), u64>,
}

/// Thread-safe certificate & private key source keyed by `(tenant_id, cert_id)` (Issue #105).
///
/// Private key material is handed out ONLY via authorized signer lookups and is never
/// persisted into warden snapshots or returned on public/tenant metadata endpoints.
#[derive(Clone)]
pub struct CertificateKeySource {
    inner: Arc<RwLock<CertStoreInner>>,
    next_cert_id: Arc<AtomicU64>,
}

impl Default for CertificateKeySource {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(CertStoreInner::default())),
            next_cert_id: Arc::new(AtomicU64::new(1)),
        }
    }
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

    /// Allocate the next server-assigned non-zero certificate sequence ID.
    pub fn allocate_cert_id(&self) -> u64 {
        self.next_cert_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Store or update a certificate + private key keyed by `(tenant_id, cert_id)`.
    #[allow(clippy::too_many_arguments)]
    pub fn store_certificate(
        &self,
        tenant_id: ProjectId,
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
        self.next_cert_id
            .fetch_max(cert_id.saturating_add(1), Ordering::Relaxed);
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
        tenant_id: ProjectId,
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
    pub fn get_metadata(&self, tenant_id: ProjectId, cert_id: u64) -> Option<CertificateMetadata> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_key
            .get(&(tenant_id, cert_id))
            .map(CertificateMaterial::metadata)
    }

    /// List public certificate metadata owned by `tenant_id`.
    pub fn list_metadata_for_tenant(&self, tenant_id: ProjectId) -> Vec<CertificateMetadata> {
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
        tenant_id: ProjectId,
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
