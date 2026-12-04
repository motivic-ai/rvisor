//! Canonical PEM-file X.509-SVID loader, atomic PEM writer, and `SIGHUP` hot-reloader.
//!
//! Used by service binaries (`rvisor-infra-volume`, `rvisor-infra-registry`, `rvisor-infra-data`,
//! `rvisor-infra-log`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-worker`) to load
//! `--tls-cert`, `--tls-key`, `--tls-trust-bundle`, and `--tls-trust-domain` from disk with
//! fail-closed validation and hot-reload rotated leaves and trust bundles on `SIGHUP` without
//! dropping active connections.

mod codec;
mod reloader;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use ring::digest::{Context as DigestContext, SHA256};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::ca::{Ed25519KeyMaterial, LeafSvid, TrustBundle, TrustBundleStore, now_unix_secs};
use crate::identity::{SvidId, validate_trust_domain};
use crate::tls::RotatingSvidStore;
use crate::x509::ParsedCert;

pub use codec::{encode_pem_block, write_svid_pem_files};
pub use reloader::{PemReloadOutcome, PemReloadTrigger, PemSvidReloader};
#[cfg(unix)]
pub use reloader::{
    PemSvidReloadHandle, spawn_pem_reloader, spawn_sighup_reloader, spawn_sighup_reloader_with_hook,
};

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
    pub(super) source_digest: [u8; 32],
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

pub(super) fn validate_paths_and_timestamp(
    paths: &SvidPemPaths,
    now_unix_secs: u64,
) -> Result<i64, PemSvidError> {
    paths.validate()?;
    i64::try_from(now_unix_secs).map_err(|_| {
        PemSvidError::InvalidConfig(format!("timestamp {now_unix_secs} exceeds i64::MAX"))
    })
}

pub(super) struct RawPemFiles {
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
    bundle_pem: Vec<u8>,
}

pub(super) fn read_pem_files(paths: &SvidPemPaths) -> Result<RawPemFiles, PemSvidError> {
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

pub(super) fn digest_pem_files(raw: &RawPemFiles) -> [u8; 32] {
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

pub(super) fn validate_pem_buffers(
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
