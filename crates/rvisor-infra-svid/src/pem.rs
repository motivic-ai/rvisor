//! Canonical PEM-file X.509-SVID loader, atomic PEM writer, and `SIGHUP` hot-reloader.
//!
//! Used by service binaries (`rvisor-infra-volume`, `rvisor-infra-registry`, `rvisor-infra-data`,
//! `rvisor-infra-log`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-worker`) to load
//! `--tls-cert`, `--tls-key`, `--tls-trust-bundle`, and `--tls-trust-domain` from disk with
//! fail-closed validation and hot-reload rotated leaves and trust bundles on `SIGHUP` without
//! dropping active connections.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

use ring::digest::{Context as DigestContext, SHA256};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::ca::{Ed25519KeyMaterial, LeafSvid, TrustBundle, TrustBundleStore, now_unix_secs};
use crate::identity::{SvidId, SvidRoleKind, validate_trust_domain};
use crate::tls::RotatingSvidStore;
use crate::x509::ParsedCert;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Filesystem paths and SPIFFE trust domain for an on-disk PEM X.509-SVID bundle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SvidPemPaths {
    /// Path to the PEM-encoded leaf (+ intermediate) certificate chain (`CERTIFICATE` blocks).
    pub cert_chain: PathBuf,
    /// Path to the PEM-encoded PKCS#8 Ed25519 private key (`PRIVATE KEY` block).
    pub private_key: PathBuf,
    /// Path to the PEM-encoded SPIFFE trust anchor bundle (`CERTIFICATE` blocks).
    pub trust_bundle: PathBuf,
    /// Expected SPIFFE trust domain (e.g. `rvisor.internal`).
    pub trust_domain: String,
}

impl SvidPemPaths {
    /// Constructs a new [`SvidPemPaths`] configuration.
    pub fn new(
        cert_chain: impl Into<PathBuf>,
        private_key: impl Into<PathBuf>,
        trust_bundle: impl Into<PathBuf>,
        trust_domain: impl Into<String>,
    ) -> Self {
        Self {
            cert_chain: cert_chain.into(),
            private_key: private_key.into(),
            trust_bundle: trust_bundle.into(),
            trust_domain: trust_domain.into(),
        }
    }

    /// Validates that all paths and the SPIFFE trust domain are non-empty and well-formed.
    pub fn validate(&self) -> Result<(), PemSvidError> {
        if self.cert_chain.as_os_str().is_empty() {
            return Err(PemSvidError::InvalidConfig(
                "SVID cert_chain path must be non-empty".into(),
            ));
        }
        if self.private_key.as_os_str().is_empty() {
            return Err(PemSvidError::InvalidConfig(
                "SVID private_key path must be non-empty".into(),
            ));
        }
        if self.trust_bundle.as_os_str().is_empty() {
            return Err(PemSvidError::InvalidConfig(
                "SVID trust_bundle path must be non-empty".into(),
            ));
        }
        if self.trust_domain.is_empty() {
            return Err(PemSvidError::InvalidConfig(
                "SVID trust_domain must be non-empty".into(),
            ));
        }
        validate_trust_domain(&self.trust_domain)
            .map_err(|e| PemSvidError::InvalidConfig(e.to_string()))?;
        Ok(())
    }
}

/// Structured errors returned by PEM SVID loading, validation, atomic writes, and `SIGHUP`
/// hot-reloading.
#[derive(Debug)]
pub enum PemSvidError {
    /// Invalid configuration (empty path or invalid trust domain).
    InvalidConfig(String),
    /// Filesystem I/O error while reading or writing a PEM file.
    Io {
        /// Path involved in the I/O operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        source: io::Error,
    },
    /// PEM certificate chain or trust bundle is empty or malformed.
    InvalidPem {
        /// Path of the offending PEM file.
        path: PathBuf,
        /// Human-readable parse error.
        detail: String,
    },
    /// Private key PEM is missing, not PKCS#8, or not a valid Ed25519 key.
    InvalidKey {
        /// Path of the offending key file.
        path: PathBuf,
        /// Human-readable key error.
        detail: String,
    },
    /// Private key public key does not match the leaf certificate's subject public key.
    KeyCertMismatch {
        /// Path of the private key file.
        key_path: PathBuf,
        /// Path of the leaf certificate chain file.
        cert_path: PathBuf,
    },
    /// Leaf certificate lacks a valid SPIFFE URI SAN.
    InvalidSpiffeId {
        /// Path of the leaf certificate chain file.
        path: PathBuf,
        /// Human-readable SPIFFE URI error.
        detail: String,
    },
    /// Leaf certificate SPIFFE trust domain does not match the configured trust domain.
    TrustDomainMismatch {
        /// Configured trust domain.
        expected: String,
        /// Trust domain found in the leaf certificate's SPIFFE URI SAN.
        actual: String,
    },
    /// Leaf certificate chain failed cryptographic or validity-window verification against the
    /// loaded trust bundle.
    ChainVerificationFailed(String),
    /// Hot-reload rejected the newly loaded SVID (e.g. unexpected SPIFFE role kind).
    ReloadFailed(String),
    /// Failed to register the OS signal handler or spawn the background reloader thread.
    SignalRegistration(String),
}

impl fmt::Display for PemSvidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid PEM SVID config: {msg}"),
            Self::Io { path, source } => {
                write!(f, "I/O error on PEM SVID file {}: {source}", path.display())
            }
            Self::InvalidPem { path, detail } => {
                write!(f, "invalid PEM in {}: {detail}", path.display())
            }
            Self::InvalidKey { path, detail } => {
                write!(f, "invalid private key in {}: {detail}", path.display())
            }
            Self::KeyCertMismatch {
                key_path,
                cert_path,
            } => write!(
                f,
                "private key {} does not match leaf certificate public key in {}",
                key_path.display(),
                cert_path.display()
            ),
            Self::InvalidSpiffeId { path, detail } => {
                write!(
                    f,
                    "invalid SPIFFE ID in leaf certificate {}: {detail}",
                    path.display()
                )
            }
            Self::TrustDomainMismatch { expected, actual } => write!(
                f,
                "leaf SVID trust domain {actual:?} does not match configured trust domain {expected:?}"
            ),
            Self::ChainVerificationFailed(msg) => {
                write!(f, "leaf SVID chain verification failed: {msg}")
            }
            Self::ReloadFailed(msg) => write!(f, "SVID hot-reload failed: {msg}"),
            Self::SignalRegistration(msg) => {
                write!(f, "SIGHUP reloader registration failed: {msg}")
            }
        }
    }
}

impl std::error::Error for PemSvidError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Verified X.509-SVID material loaded from on-disk PEM files, ready to wire into `rustls`
/// mTLS 1.3 servers, clients, and [`PemSvidReloader`].
#[derive(Clone, Debug)]
pub struct LoadedSvidPem {
    /// Verified SPIFFE identity extracted from the leaf certificate.
    pub svid_id: SvidId,
    /// Parsed leaf SVID (chain + PKCS#8 private key + validity timestamps).
    pub leaf: LeafSvid,
    /// Hot-swappable leaf SVID resolver (`ResolvesServerCert` + `ResolvesClientCert`).
    pub resolver: Arc<RotatingSvidStore>,
    /// Hot-swappable SPIFFE trust-anchor bundle store.
    pub trust_bundle: TrustBundleStore,
    /// SHA-256 digest of the three PEM files read during this load.
    source_digest: [u8; 32],
}

/// Loads and validates a PEM-encoded X.509-SVID certificate chain, PKCS#8 Ed25519 private key,
/// and SPIFFE trust bundle from disk at the current wall-clock time (fail closed).
pub fn load_svid_from_pem_files(paths: &SvidPemPaths) -> Result<LoadedSvidPem, PemSvidError> {
    let now = u64::try_from(now_unix_secs()).unwrap_or(0);
    load_svid_from_pem_files_at(paths, now)
}

/// Loads and validates a PEM-encoded X.509-SVID certificate chain, PKCS#8 Ed25519 private key,
/// and SPIFFE trust bundle from disk at `now_unix_secs` (fail closed).
pub fn load_svid_from_pem_files_at(
    paths: &SvidPemPaths,
    now_unix_secs: u64,
) -> Result<LoadedSvidPem, PemSvidError> {
    let now_i64 = validate_paths_and_timestamp(paths, now_unix_secs)?;
    let raw = read_pem_files(paths)?;
    let source_digest = digest_pem_files(&raw);
    let (leaf, bundle) = validate_pem_buffers(paths, &raw, now_i64)?;
    let svid_id = leaf.svid_id.clone();
    let resolver =
        Arc::new(
            RotatingSvidStore::new(&leaf).map_err(|e| PemSvidError::InvalidKey {
                path: paths.private_key.clone(),
                detail: format!("failed to initialize SVID resolver: {e}"),
            })?,
        );
    let trust_bundle = TrustBundleStore::new(bundle);
    Ok(LoadedSvidPem {
        svid_id,
        leaf,
        resolver,
        trust_bundle,
        source_digest,
    })
}

fn validate_paths_and_timestamp(
    paths: &SvidPemPaths,
    now_unix_secs: u64,
) -> Result<i64, PemSvidError> {
    paths.validate()?;
    i64::try_from(now_unix_secs).map_err(|_| {
        PemSvidError::InvalidConfig(format!("timestamp {now_unix_secs} exceeds i64::MAX"))
    })
}

struct RawPemFiles {
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
    bundle_pem: Vec<u8>,
}

fn read_pem_files(paths: &SvidPemPaths) -> Result<RawPemFiles, PemSvidError> {
    let cert_pem = fs::read(&paths.cert_chain).map_err(|source| PemSvidError::Io {
        path: paths.cert_chain.clone(),
        source,
    })?;
    let key_pem = fs::read(&paths.private_key).map_err(|source| PemSvidError::Io {
        path: paths.private_key.clone(),
        source,
    })?;
    let bundle_pem = fs::read(&paths.trust_bundle).map_err(|source| PemSvidError::Io {
        path: paths.trust_bundle.clone(),
        source,
    })?;
    Ok(RawPemFiles {
        cert_pem,
        key_pem,
        bundle_pem,
    })
}

fn digest_pem_files(raw: &RawPemFiles) -> [u8; 32] {
    let mut ctx = DigestContext::new(&SHA256);
    for bytes in [
        raw.cert_pem.as_slice(),
        raw.key_pem.as_slice(),
        raw.bundle_pem.as_slice(),
    ] {
        ctx.update(&(bytes.len() as u64).to_le_bytes());
        ctx.update(bytes);
    }
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn validate_pem_buffers(
    paths: &SvidPemPaths,
    raw: &RawPemFiles,
    now_i64: i64,
) -> Result<(LeafSvid, TrustBundle), PemSvidError> {
    let cert_chain_der: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(&raw.cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| PemSvidError::InvalidPem {
                path: paths.cert_chain.clone(),
                detail: e.to_string(),
            })?;
    if cert_chain_der.is_empty() {
        return Err(PemSvidError::InvalidPem {
            path: paths.cert_chain.clone(),
            detail: "certificate chain contains no PEM CERTIFICATE blocks".into(),
        });
    }

    let key_der =
        PrivateKeyDer::from_pem_slice(&raw.key_pem).map_err(|e| PemSvidError::InvalidKey {
            path: paths.private_key.clone(),
            detail: e.to_string(),
        })?;
    let pkcs8_der = match key_der {
        PrivateKeyDer::Pkcs8(k) => k,
        _ => {
            return Err(PemSvidError::InvalidKey {
                path: paths.private_key.clone(),
                detail: "private key must be PKCS#8-encoded (PRIVATE KEY)".into(),
            });
        }
    };
    let private_key_pkcs8_der = pkcs8_der.secret_pkcs8_der().to_vec();
    let key_mat =
        Ed25519KeyMaterial::from_pkcs8_der(private_key_pkcs8_der.clone()).map_err(|e| {
            PemSvidError::InvalidKey {
                path: paths.private_key.clone(),
                detail: e.to_string(),
            }
        })?;

    let anchor_ders: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&raw.bundle_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| PemSvidError::InvalidPem {
            path: paths.trust_bundle.clone(),
            detail: e.to_string(),
        })?;
    if anchor_ders.is_empty() {
        return Err(PemSvidError::InvalidPem {
            path: paths.trust_bundle.clone(),
            detail: "trust bundle contains no PEM CERTIFICATE blocks".into(),
        });
    }

    let leaf_parsed =
        ParsedCert::from_der(cert_chain_der[0].as_ref()).map_err(|e| PemSvidError::InvalidPem {
            path: paths.cert_chain.clone(),
            detail: format!("failed to parse leaf X.509-SVID certificate: {e}"),
        })?;

    if key_mat.public_key() != &leaf_parsed.public_key {
        return Err(PemSvidError::KeyCertMismatch {
            key_path: paths.private_key.clone(),
            cert_path: paths.cert_chain.clone(),
        });
    }

    let svid_id = leaf_parsed
        .spiffe_id()
        .map_err(|e| PemSvidError::InvalidSpiffeId {
            path: paths.cert_chain.clone(),
            detail: e.to_string(),
        })?;
    if svid_id.trust_domain != paths.trust_domain {
        return Err(PemSvidError::TrustDomainMismatch {
            expected: paths.trust_domain.clone(),
            actual: svid_id.trust_domain,
        });
    }

    let trust_bundle = TrustBundle::from_der_anchors(&paths.trust_domain, &anchor_ders)
        .map_err(|e| PemSvidError::ChainVerificationFailed(format!("invalid trust bundle: {e}")))?;

    let intermediates: Vec<&[u8]> = cert_chain_der[1..].iter().map(|c| c.as_ref()).collect();
    trust_bundle
        .verify_leaf_chain(cert_chain_der[0].as_ref(), &intermediates, now_i64)
        .map_err(|e| PemSvidError::ChainVerificationFailed(e.to_string()))?;

    let leaf = LeafSvid {
        svid_id,
        cert_chain_der,
        private_key_pkcs8_der,
        not_before_unix_secs: leaf_parsed.not_before_unix_secs,
        not_after_unix_secs: leaf_parsed.not_after_unix_secs,
    };

    // Ensure the leaf can be converted into a rustls CertifiedKey before any store is mutated.
    let _ = leaf
        .to_certified_key()
        .map_err(|e| PemSvidError::InvalidKey {
            path: paths.private_key.clone(),
            detail: format!("failed to build rustls signing key: {e}"),
        })?;

    Ok((leaf, trust_bundle))
}

/// Outcome of a successful PEM SVID reload attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PemReloadOutcome {
    /// PEM files were loaded, validated, and swapped into both active stores.
    Swapped(SvidId),
    /// All three PEM files matched the last successful load; neither store was touched.
    Unchanged,
}

/// Trigger that initiated a background PEM SVID reload attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PemReloadTrigger {
    /// Process received `SIGHUP` (always attempts an unconditional reload).
    Sighup,
    /// Polling interval elapsed (reloads only when on-disk PEM files changed).
    Interval,
}

#[derive(Debug)]
struct ReloaderState {
    last_digest: Option<[u8; 32]>,
}

type ReloadValidator = Arc<dyn Fn(&LeafSvid, &TrustBundle) -> Result<(), String> + Send + Sync>;

#[cfg(test)]
type StoreUpdateHook = Arc<dyn Fn() + Send + Sync>;

/// Serialized, change-aware atomic hot-reloader for on-disk PEM X.509-SVID files and trust
/// bundles.
///
/// Re-reads and fully validates the certificate chain, private key, and trust bundle under a
/// single mutex BEFORE mutating either store. On any validation failure, both the active
/// [`TrustBundleStore`] and [`RotatingSvidStore`] and the remembered file digest remain untouched.
#[derive(Clone)]
pub struct PemSvidReloader {
    paths: SvidPemPaths,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    expected_role: Option<SvidRoleKind>,
    validator: Option<ReloadValidator>,
    #[cfg(test)]
    after_trust_bundle_update: Option<StoreUpdateHook>,
    state: Arc<Mutex<ReloaderState>>,
    reloads_succeeded: Arc<AtomicU64>,
    reloads_failed: Arc<AtomicU64>,
}

impl fmt::Debug for PemSvidReloader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PemSvidReloader")
            .field("paths", &self.paths)
            .field("resolver", &self.resolver)
            .field("trust_bundle", &self.trust_bundle)
            .field("expected_role", &self.expected_role)
            .field("has_validator", &self.validator.is_some())
            .field("reloads_succeeded", &self.reloads_succeeded())
            .field("reloads_failed", &self.reloads_failed())
            .finish()
    }
}

impl PemSvidReloader {
    /// Creates a new reloader bound to `paths` and the stores returned by
    /// [`load_svid_from_pem_files`].
    pub fn from_loaded(paths: SvidPemPaths, loaded: &LoadedSvidPem) -> Self {
        Self {
            paths,
            resolver: Arc::clone(&loaded.resolver),
            trust_bundle: loaded.trust_bundle.clone(),
            expected_role: None,
            validator: None,
            #[cfg(test)]
            after_trust_bundle_update: None,
            state: Arc::new(Mutex::new(ReloaderState {
                last_digest: Some(loaded.source_digest),
            })),
            reloads_succeeded: Arc::new(AtomicU64::new(0)),
            reloads_failed: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Requires every reloaded leaf certificate to carry a canonical SPIFFE identity with
    /// [`SvidRoleKind`] equal to `role`.
    pub fn with_expected_role(mut self, role: SvidRoleKind) -> Self {
        self.expected_role = Some(role);
        self
    }

    /// Installs a caller-supplied validation check invoked with the freshly loaded and
    /// crate-validated [`LeafSvid`] and [`TrustBundle`] before either store is touched.
    ///
    /// Runs after [`Self::with_expected_role`]. Returning `Err(message)` rejects the reload with
    /// [`PemSvidError::ReloadFailed`], increments [`Self::reloads_failed`], and leaves both stores
    /// and the remembered file digest untouched.
    pub fn with_validator<F>(mut self, validator: F) -> Self
    where
        F: Fn(&LeafSvid, &TrustBundle) -> Result<(), String> + Send + Sync + 'static,
    {
        self.validator = Some(Arc::new(validator));
        self
    }

    #[cfg(test)]
    fn with_after_trust_bundle_update_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.after_trust_bundle_update = Some(Arc::new(hook));
        self
    }

    /// Unconditionally reloads the PEM files from disk at the current wall-clock time.
    pub fn reload_now(&self) -> Result<SvidId, PemSvidError> {
        let now = u64::try_from(now_unix_secs()).unwrap_or(0);
        self.reload_now_at(now)
    }

    /// Unconditionally reloads the PEM files from disk, validating chain signatures and validity
    /// windows at `now_unix_secs`.
    ///
    /// Serialized across concurrent callers. On failure, increments [`Self::reloads_failed`] and
    /// leaves both [`TrustBundleStore`], [`RotatingSvidStore`], and the remembered file digest
    /// untouched. On success, updates [`TrustBundleStore`] first (so newly added roots are trusted
    /// before the new leaf is presented), then swaps [`RotatingSvidStore`], records the new file
    /// digest, increments [`Self::reloads_succeeded`], and returns the new [`SvidId`].
    pub fn reload_now_at(&self, now_unix_secs: u64) -> Result<SvidId, PemSvidError> {
        match self.reload_inner(now_unix_secs, false)? {
            PemReloadOutcome::Swapped(svid_id) => Ok(svid_id),
            PemReloadOutcome::Unchanged => unreachable!("unconditional reload always swaps"),
        }
    }

    /// Reloads the PEM files from disk at the current wall-clock time only if at least one of the
    /// three files differs from the last successful load.
    pub fn reload_if_changed(&self) -> Result<PemReloadOutcome, PemSvidError> {
        let now = u64::try_from(now_unix_secs()).unwrap_or(0);
        self.reload_if_changed_at(now)
    }

    /// Reloads the PEM files from disk, validating at `now_unix_secs`, only if at least one of the
    /// three files differs from the last successful load.
    ///
    /// Returns [`PemReloadOutcome::Unchanged`] without touching either store or the reload
    /// counters when all three files match the last successful load.
    pub fn reload_if_changed_at(
        &self,
        now_unix_secs: u64,
    ) -> Result<PemReloadOutcome, PemSvidError> {
        self.reload_inner(now_unix_secs, true)
    }

    fn reload_inner(
        &self,
        now_unix_secs: u64,
        only_if_changed: bool,
    ) -> Result<PemReloadOutcome, PemSvidError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let now_i64 = match validate_paths_and_timestamp(&self.paths, now_unix_secs) {
            Ok(ts) => ts,
            Err(err) => {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        let raw = match read_pem_files(&self.paths) {
            Ok(v) => v,
            Err(err) => {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        let digest = digest_pem_files(&raw);
        if only_if_changed && state.last_digest == Some(digest) {
            return Ok(PemReloadOutcome::Unchanged);
        }

        let (leaf, bundle) = match validate_pem_buffers(&self.paths, &raw, now_i64) {
            Ok(v) => v,
            Err(err) => {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        if let Some(expected_role) = self.expected_role {
            let role_check = leaf
                .svid_id
                .role()
                .map_err(|e| {
                    PemSvidError::ReloadFailed(format!(
                        "reloaded leaf {} does not match expected role {expected_role:?}: {e}",
                        leaf.svid_id
                    ))
                })
                .and_then(|role| {
                    if role.kind() == expected_role {
                        Ok(())
                    } else {
                        Err(PemSvidError::ReloadFailed(format!(
                            "reloaded leaf {} has role {:?}, expected {expected_role:?}",
                            leaf.svid_id,
                            role.kind()
                        )))
                    }
                });
            if let Err(err) = role_check {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        }

        if let Some(ref validator) = self.validator
            && let Err(msg) = validator(&leaf, &bundle)
        {
            self.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(PemSvidError::ReloadFailed(msg));
        }

        // Update trust anchors first so peers presenting leaves under a newly added root are
        // accepted before we begin presenting our own new leaf.
        self.trust_bundle.update(bundle);
        #[cfg(test)]
        if let Some(ref hook) = self.after_trust_bundle_update {
            hook();
        }
        if let Err(err) = self.resolver.update(&leaf) {
            self.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(PemSvidError::ReloadFailed(format!(
                "failed to swap active leaf SVID: {err}"
            )));
        }

        state.last_digest = Some(digest);
        self.reloads_succeeded.fetch_add(1, Ordering::Relaxed);
        Ok(PemReloadOutcome::Swapped(leaf.svid_id))
    }

    /// Returns the shared hot-swappable leaf SVID resolver.
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.resolver
    }

    /// Returns the shared hot-swappable SPIFFE trust-bundle store.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
    }

    /// Returns the configured on-disk PEM paths and trust domain.
    pub fn paths(&self) -> &SvidPemPaths {
        &self.paths
    }

    /// Returns the number of successful reloads performed by this reloader (and its clones).
    pub fn reloads_succeeded(&self) -> u64 {
        self.reloads_succeeded.load(Ordering::Relaxed)
    }

    /// Returns the number of failed reload attempts performed by this reloader (and its clones).
    pub fn reloads_failed(&self) -> u64 {
        self.reloads_failed.load(Ordering::Relaxed)
    }
}

/// RAII handle for a background PEM SVID hot-reloader thread.
///
/// Dropping this handle unregisters the `SIGHUP` handler, wakes the watcher thread immediately
/// (even when waiting on a long polling interval), and joins it with zero leaks.
#[cfg(unix)]
pub struct PemSvidReloadHandle {
    stop: Arc<AtomicBool>,
    sig_id: Option<signal_hook::SigId>,
    wake_tx: Option<std::os::unix::net::UnixStream>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl fmt::Debug for PemSvidReloadHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PemSvidReloadHandle")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

#[cfg(unix)]
impl PemSvidReloadHandle {
    /// Explicitly stops the background reloader thread and waits for it to exit.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(sig_id) = self.sig_id.take() {
            signal_hook::low_level::unregister(sig_id);
        }
        if let Some(mut wake_tx) = self.wake_tx.take() {
            use std::io::Write;
            let _ = wake_tx.write(&[0u8]);
            drop(wake_tx);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
impl Drop for PemSvidReloadHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Registers a Unix `SIGHUP` handler and spawns a single background thread that drives `reloader`
/// on both `SIGHUP` (unconditional reload) and an optional periodic `interval` (change-aware
/// reload), invoking `on_event` after each attempt until the returned [`PemSvidReloadHandle`] is
/// dropped or stopped.
#[cfg(unix)]
pub fn spawn_pem_reloader<F>(
    reloader: PemSvidReloader,
    interval: Option<Duration>,
    mut on_event: F,
) -> Result<PemSvidReloadHandle, PemSvidError>
where
    F: FnMut(PemReloadTrigger, Result<&PemReloadOutcome, &PemSvidError>) + Send + 'static,
{
    if let Some(iv) = interval
        && iv.is_zero()
    {
        return Err(PemSvidError::InvalidConfig(
            "PEM reload interval must be greater than zero".into(),
        ));
    }

    let (mut wake_rx, wake_tx) = std::os::unix::net::UnixStream::pair().map_err(|e| {
        PemSvidError::SignalRegistration(format!("failed to create reloader wake pipe: {e}"))
    })?;
    wake_tx.set_nonblocking(true).map_err(|e| {
        PemSvidError::SignalRegistration(format!("failed to configure reloader wake pipe: {e}"))
    })?;
    let sig_tx = wake_tx.try_clone().map_err(|e| {
        PemSvidError::SignalRegistration(format!("failed to clone reloader wake pipe: {e}"))
    })?;
    let sig_id = signal_hook::low_level::pipe::register(signal_hook::consts::SIGHUP, sig_tx)
        .map_err(|e| PemSvidError::SignalRegistration(e.to_string()))?;

    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);

    let thread = std::thread::Builder::new()
        .name("svid-pem-reloader".to_owned())
        .spawn(move || {
            use std::io::Read;

            const MAX_WAIT_SLICE: Duration = Duration::from_secs(3600);
            let mut buf = [0u8; 64];
            let mut next_tick = interval.and_then(|iv| Instant::now().checked_add(iv));
            let mut nonblocking = false;

            loop {
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }

                if let Some(deadline) = next_tick {
                    let now = Instant::now();
                    if now >= deadline {
                        if !nonblocking && wake_rx.set_nonblocking(true).is_ok() {
                            nonblocking = true;
                        }
                    } else {
                        if nonblocking && wake_rx.set_nonblocking(false).is_ok() {
                            nonblocking = false;
                        }
                        let wait = (deadline - now).clamp(Duration::from_micros(1), MAX_WAIT_SLICE);
                        let _ = wake_rx.set_read_timeout(Some(wait));
                    }
                }

                match wake_rx.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        let res = reloader.reload_now().map(PemReloadOutcome::Swapped);
                        on_event(PemReloadTrigger::Sighup, res.as_ref());
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut =>
                    {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        if let (Some(iv), Some(deadline)) = (interval, next_tick)
                            && Instant::now() >= deadline
                        {
                            let res = reloader.reload_if_changed();
                            on_event(PemReloadTrigger::Interval, res.as_ref());
                            next_tick = Instant::now().checked_add(iv);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        continue;
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| {
            signal_hook::low_level::unregister(sig_id);
            PemSvidError::SignalRegistration(format!("failed to spawn PEM reloader thread: {e}"))
        })?;

    Ok(PemSvidReloadHandle {
        stop,
        sig_id: Some(sig_id),
        wake_tx: Some(wake_tx),
        thread: Some(thread),
    })
}

/// Registers a Unix `SIGHUP` handler and spawns a background thread that reloads PEM SVID files
/// via `reloader` on every `SIGHUP` until the returned [`PemSvidReloadHandle`] is dropped.
#[cfg(unix)]
pub fn spawn_sighup_reloader(
    reloader: PemSvidReloader,
) -> Result<PemSvidReloadHandle, PemSvidError> {
    spawn_sighup_reloader_with_hook(reloader, |_| {})
}

/// Like [`spawn_sighup_reloader`], invoking `on_event` after each `SIGHUP`-triggered reload
/// attempt so callers can log successes or failures.
#[cfg(unix)]
pub fn spawn_sighup_reloader_with_hook<F>(
    reloader: PemSvidReloader,
    mut on_event: F,
) -> Result<PemSvidReloadHandle, PemSvidError>
where
    F: FnMut(Result<&SvidId, &PemSvidError>) + Send + 'static,
{
    spawn_pem_reloader(reloader, None, move |_trigger, res| match res {
        Ok(PemReloadOutcome::Swapped(svid_id)) => on_event(Ok(svid_id)),
        Ok(PemReloadOutcome::Unchanged) => {}
        Err(err) => on_event(Err(err)),
    })
}

// ============================================================================
// PEM encoding & atomic file writer helpers
// ============================================================================

/// Encodes `der` as an RFC 7468 PEM block with 64-character base64 lines and a trailing newline.
pub fn encode_pem_block(label: &str, der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b64_len = der.len().div_ceil(3) * 4;
    let mut b64 = String::with_capacity(b64_len);
    for chunk in der.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        b64.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
    }

    let lines = b64.len().div_ceil(64);
    let mut out = String::with_capacity(label.len() * 2 + 32 + b64.len() + lines);
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

impl LeafSvid {
    /// Serializes this leaf SVID's certificate chain (`[leaf, intermediate, ...]`) as PEM
    /// `CERTIFICATE` blocks.
    pub fn cert_chain_pem(&self) -> String {
        let mut out = String::new();
        for cert in &self.cert_chain_der {
            out.push_str(&encode_pem_block("CERTIFICATE", cert.as_ref()));
        }
        out
    }

    /// Serializes this leaf SVID's PKCS#8 Ed25519 private key as a PEM `PRIVATE KEY` block.
    pub fn private_key_pem(&self) -> String {
        encode_pem_block("PRIVATE KEY", &self.private_key_pkcs8_der)
    }
}

impl TrustBundle {
    /// Serializes all trust anchor certificates in this bundle as PEM `CERTIFICATE` blocks.
    pub fn to_pem(&self) -> String {
        let mut out = String::new();
        for anchor in self.anchors() {
            out.push_str(&encode_pem_block("CERTIFICATE", &anchor.raw_der));
        }
        out
    }
}

/// Atomically writes `bundle` and `leaf` (certificate chain + PKCS#8 private key) to `paths`
/// using temp-file + rename in each destination directory.
///
/// On Unix, the private key file is written with mode `0o600`.
pub fn write_svid_pem_files(
    paths: &SvidPemPaths,
    leaf: &LeafSvid,
    bundle: &TrustBundle,
) -> Result<(), PemSvidError> {
    paths.validate()?;
    write_file_atomic(&paths.trust_bundle, bundle.to_pem().as_bytes(), false)?;
    write_file_atomic(&paths.private_key, leaf.private_key_pem().as_bytes(), true)?;
    write_file_atomic(&paths.cert_chain, leaf.cert_chain_pem().as_bytes(), false)?;
    Ok(())
}

fn write_file_atomic(path: &Path, contents: &[u8], secret: bool) -> Result<(), PemSvidError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("svid.pem");
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        if secret {
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|source| PemSvidError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        if let Err(source) = file.write_all(contents).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&tmp_path);
            return Err(PemSvidError::Io {
                path: tmp_path,
                source,
            });
        }
    }

    #[cfg(not(unix))]
    {
        let _ = secret;
        if let Err(source) = fs::write(&tmp_path, contents) {
            let _ = fs::remove_file(&tmp_path);
            return Err(PemSvidError::Io {
                path: tmp_path,
                source,
            });
        }
    }

    if let Err(source) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(PemSvidError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicBool as TestAtomicBool;
    use std::sync::{Condvar, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use rustls::SignatureScheme;
    use rustls::client::ResolvesClientCert;
    use rustls::sign::CertifiedKey;

    use crate::ca::{
        DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
        TwoLoopAuthority,
    };
    use crate::identity::SvidRole;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-svid-pem-unit-{prefix}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn paths(&self, trust_domain: &str) -> SvidPemPaths {
            SvidPemPaths::new(
                self.path.join("svid.crt.pem"),
                self.path.join("svid.key.pem"),
                self.path.join("trust-bundle.pem"),
                trust_domain,
            )
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct EventState {
        signaled: bool,
        aborted: bool,
    }

    #[derive(Clone)]
    struct AbortableEvent {
        inner: Arc<(Mutex<EventState>, Condvar)>,
    }

    impl AbortableEvent {
        fn new() -> Self {
            Self {
                inner: Arc::new((
                    Mutex::new(EventState {
                        signaled: false,
                        aborted: false,
                    }),
                    Condvar::new(),
                )),
            }
        }

        fn signal(&self) {
            let (lock, cvar) = &*self.inner;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.signaled = true;
            cvar.notify_all();
        }

        fn abort(&self) {
            let (lock, cvar) = &*self.inner;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.aborted = true;
            cvar.notify_all();
        }

        fn wait_timeout(&self, timeout: Duration, label: &str) -> Result<bool, String> {
            let (lock, cvar) = &*self.inner;
            let deadline = Instant::now() + timeout;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.signaled {
                    return Ok(true);
                }
                if state.aborted {
                    return Ok(false);
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(format!("timed out after {timeout:?} waiting for {label}"));
                };
                let (next, res) = cvar
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
                if res.timed_out() && !state.signaled && !state.aborted {
                    return Err(format!("timed out after {timeout:?} waiting for {label}"));
                }
            }
        }
    }

    struct AbortGuard {
        event: AbortableEvent,
        armed: bool,
    }

    impl AbortGuard {
        fn new(event: AbortableEvent) -> Self {
            Self { event, armed: true }
        }

        fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for AbortGuard {
        fn drop(&mut self) {
            if self.armed {
                self.event.abort();
            }
        }
    }

    fn active_certified_key(resolver: &RotatingSvidStore) -> Arc<CertifiedKey> {
        ResolvesClientCert::resolve(resolver, &[], &[SignatureScheme::ED25519])
            .expect("resolver must return active Ed25519 CertifiedKey")
    }

    #[test]
    fn concurrent_reloads_keep_leaf_and_bundle_from_same_generation() {
        const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
        const HOLD_WINDOW: Duration = Duration::from_millis(50);

        let td = "rvisor.test";
        let now = now_unix_secs();
        let now_u64 = now as u64;

        // Two distinct CAs under the same trust domain so a leaf from CA A only verifies against
        // bundle A and a leaf from CA B only verifies against bundle B.
        let ca_a = TwoLoopAuthority::new(
            td,
            now - 120,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("init CA A");
        let ca_b = TwoLoopAuthority::new(
            td,
            now - 120,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("init CA B");

        let id_a = SvidId::from_role(td, &SvidRole::api("us-west", "api-a")).expect("id_a");
        let id_b = SvidId::from_role(td, &SvidRole::api("us-west", "api-b")).expect("id_b");
        let leaf_a = ca_a
            .issue_leaf(&id_a, now - 60, DEFAULT_LEAF_TTL_SECS)
            .expect("leaf_a");
        let leaf_b = ca_b
            .issue_leaf(&id_b, now - 60, DEFAULT_LEAF_TTL_SECS)
            .expect("leaf_b");
        let bundle_a = ca_a.trust_bundle_store().current();
        let bundle_b = ca_b.trust_bundle_store().current();
        let root_serial_a = bundle_a.anchors()[0].serial.clone();
        let root_serial_b = bundle_b.anchors()[0].serial.clone();
        assert_ne!(root_serial_a, root_serial_b);

        let dir = TestTempDir::new("concurrent");
        let paths = dir.paths(td);
        write_svid_pem_files(&paths, &leaf_a, &bundle_a).expect("write initial gen A");
        let loaded = load_svid_from_pem_files_at(&paths, now_u64).expect("load initial gen A");
        let bundle_before_t1 = loaded.trust_bundle.current();

        let t1_paused = AbortableEvent::new();
        let release_t1 = AbortableEvent::new();
        let mut release_guard = AbortGuard::new(release_t1.clone());
        let paused_once = Arc::new(TestAtomicBool::new(false));

        let paused_once_hook = Arc::clone(&paused_once);
        let t1_paused_hook = t1_paused.clone();
        let release_t1_hook = release_t1.clone();
        let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded)
            .with_after_trust_bundle_update_hook(move || {
                if paused_once_hook.swap(true, Ordering::AcqRel) {
                    return;
                }
                t1_paused_hook.signal();
                release_t1_hook
                    .wait_timeout(WAIT_TIMEOUT, "test to release reload 1")
                    .expect("reload 1 pause wait failed");
            });

        // Start reload 1 on generation A and pause it between trust_bundle.update and
        // resolver.update.
        let (t1_done_tx, t1_done_rx) = mpsc::channel();
        let t1_paused_guard = t1_paused.clone();
        let r1 = reloader.clone();
        let t1 = thread::spawn(move || {
            let mut guard = AbortGuard::new(t1_paused_guard);
            let res = r1.reload_now_at(now_u64);
            guard.disarm();
            let _ = t1_done_tx.send(res);
        });

        match t1_paused.wait_timeout(WAIT_TIMEOUT, "reload 1 to pause between store updates") {
            Ok(true) => {}
            Ok(false) => {
                let err = t1.join().err();
                panic!("reload 1 exited or panicked before pausing between store updates: {err:?}");
            }
            Err(msg) => panic!("{msg}"),
        }

        // Reload 1 has finished reading generation A and updated trust_bundle to generation A.
        assert!(
            !Arc::ptr_eq(&bundle_before_t1, &reloader.trust_bundle().current()),
            "reload 1 must have updated trust_bundle before pausing"
        );
        assert_eq!(
            reloader.trust_bundle().current().anchors()[0]
                .serial
                .as_slice(),
            root_serial_a.as_slice()
        );

        // Write generation B atomically while reload 1 is paused, then start reload 2.
        write_svid_pem_files(&paths, &leaf_b, &bundle_b).expect("write gen B");

        let (t2_started_tx, t2_started_rx) = mpsc::channel();
        let (t2_done_tx, t2_done_rx) = mpsc::channel();
        let r2 = reloader.clone();
        let t2 = thread::spawn(move || {
            let _ = t2_started_tx.send(());
            let res = r2.reload_if_changed_at(now_u64);
            let _ = t2_done_tx.send(res);
        });

        t2_started_rx
            .recv_timeout(WAIT_TIMEOUT)
            .expect("timed out waiting for reload 2 thread to start");

        // While reload 1 is paused between store updates, reload 2 must block and neither store
        // may advance to generation B.
        let t2_early_result = match t2_done_rx.recv_timeout(HOLD_WINDOW) {
            Ok(res) => Some(res),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                release_t1.signal();
                release_guard.disarm();
                let t2_panic = t2.join().err();
                panic!("reload 2 panicked while reload 1 was paused: {t2_panic:?}");
            }
        };
        let bundle_while_paused = reloader.trust_bundle().current();
        let svid_while_paused = reloader.resolver().current_svid_id();

        // Always release reload 1 before asserting so no thread can be left blocked.
        release_t1.signal();
        release_guard.disarm();

        let t1_res = match t1_done_rx.recv_timeout(WAIT_TIMEOUT) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("timed out waiting for reload 1 to finish after release");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let t1_panic = t1.join().err();
                panic!("reload 1 panicked after release: {t1_panic:?}");
            }
        };
        t1.join().expect("join reload 1 thread");

        let t2_res = match t2_early_result {
            Some(res) => {
                t2.join().expect("join reload 2 thread");
                panic!(
                    "reload 2 completed while reload 1 was paused between store updates: {res:?} \
                     (final bundle root is B: {}, final leaf is B: {})",
                    reloader.trust_bundle().current().anchors()[0].serial == root_serial_b,
                    reloader.resolver().current_svid_id() == id_b,
                );
            }
            None => {
                let res = match t2_done_rx.recv_timeout(WAIT_TIMEOUT) {
                    Ok(res) => res,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        panic!("timed out waiting for reload 2 to finish after reload 1 released");
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let t2_panic = t2.join().err();
                        panic!("reload 2 panicked after reload 1 released: {t2_panic:?}");
                    }
                };
                t2.join().expect("join reload 2 thread");
                res
            }
        };

        assert_eq!(
            bundle_while_paused.anchors()[0].serial.as_slice(),
            root_serial_a.as_slice(),
            "trust bundle changed to generation B while reload 1 was paused"
        );
        assert_eq!(
            svid_while_paused, id_a,
            "leaf resolver changed to generation B while reload 1 was paused"
        );

        assert_eq!(t1_res.expect("reload 1 must succeed"), id_a);
        assert_eq!(
            t2_res.expect("reload 2 must succeed"),
            PemReloadOutcome::Swapped(id_b.clone())
        );

        // Both stores must now hold generation B and verify coherently (never a mix of A and B).
        let ck = active_certified_key(reloader.resolver());
        let active_id = reloader.resolver().current_svid_id();
        let final_bundle = reloader.trust_bundle().current();
        assert_eq!(final_bundle.anchors().len(), 1);
        let intermediates: Vec<&[u8]> = ck.cert[1..].iter().map(|c| c.as_ref()).collect();
        let verified_id = final_bundle
            .verify_leaf_chain(ck.cert[0].as_ref(), &intermediates, now)
            .expect("active leaf and active trust bundle must come from the same CA generation");
        assert_eq!(verified_id, id_b);
        assert_eq!(active_id, id_b);
        assert_eq!(
            final_bundle.anchors()[0].serial.as_slice(),
            root_serial_b.as_slice()
        );
        assert_eq!(reloader.reloads_succeeded(), 2);
        assert_eq!(reloader.reloads_failed(), 0);
    }
}
