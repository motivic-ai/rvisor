//! `rvisor-infra-svid` mTLS 1.3 helpers for `rvisor-infra-registry`.
//!
//! Loads X.509-SVID PEM certificate chains, PKCS#8 Ed25519 private keys, and trust bundles from
//! disk with fail-closed startup validation (leaf-key public-key binding, SPIFFE trust-domain
//! check, and chain verification against the trust bundle) and builds TLS 1.3 `rustls` configs
//! for:
//! - Inbound `RegistryHttpServer` mTLS 1.3 listeners ([`build_registry_server_tls`], enforcing
//!   an explicit `SvidRoleKind` allowlist in the configured trust domain and optional region).
//! - Outbound `LogClientLiveRootSource` live-job root queries ([`build_log_client_tls`],
//!   authorizing `SvidRoleKind::Log` servers in the configured trust domain, region, and optional
//!   log shard).
//! - Outbound `VolumeServiceRootSource` GC root walks ([`build_volume_client_tls`], authorizing
//!   `SvidRoleKind::Log` servers in the configured trust domain, region, and optional volume
//!   shard cluster).
//! - Outbound `DataServiceLiveRootSource` spilled-root walks ([`build_data_client_tls`],
//!   authorizing `SvidRoleKind::Log` servers in the configured trust domain, region, and exact
//!   data shard — default `"data"`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rvisor_blob::{BlobId, hash_data};
use rvisor_infra_log::LogMtlsConnector;
use rvisor_infra_svid::{
    Ed25519KeyMaterial, LeafSvid, ParsedCert, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, SvidRotationWorker, SvidServerCertVerifier, TrustBundle, TrustBundleStore,
    build_mtls_client_config, build_mtls_server_config, extract_peer_svid, now_unix_secs,
};

use crate::error::RegistryError;

/// Default on-disk X.509-SVID PEM hot-reload polling interval in milliseconds (`5_000 ms`).
pub const DEFAULT_SVID_RELOAD_INTERVAL_MS: u64 = 5_000;

/// Default on-disk X.509-SVID PEM hot-reload polling interval (`5 s`).
pub const DEFAULT_SVID_RELOAD_INTERVAL: Duration =
    Duration::from_millis(DEFAULT_SVID_RELOAD_INTERVAL_MS);

/// Default SNI server name used when dialing `rvisor-infra-log` over TLS 1.3 mTLS.
pub const DEFAULT_LOG_TLS_SERVER_NAME: &str = rvisor_infra_log::DEFAULT_LOG_TLS_SERVER_NAME;

/// Default SNI server name used when dialing `rvisor-infra-volume` over TLS 1.3 mTLS.
pub const DEFAULT_VOLUME_TLS_SERVER_NAME: &str = "rvisor-volume.internal";

/// Default SPIFFE `SvidRole::Log` shard segment expected when dialing `rvisor-infra-data`
/// over TLS 1.3 mTLS (`spiffe://<trust_domain>/region/<region>/log/data/<node>`).
pub const DEFAULT_DATA_SVID_SHARD: &str = rvisor_infra_data::DEFAULT_DATA_SVID_SHARD;

/// Default SNI server name used when dialing `rvisor-infra-data` over TLS 1.3 mTLS.
pub const DEFAULT_DATA_TLS_SERVER_NAME: &str = rvisor_infra_data::DEFAULT_TLS_SERVER_NAME;

/// Default inbound client SVID roles authorized to call `rvisor-infra-registry` over mTLS 1.3.
pub const DEFAULT_REGISTRY_CLIENT_ROLES: &[SvidRoleKind] = &[
    SvidRoleKind::Worker,
    SvidRoleKind::Api,
    SvidRoleKind::Scheduler,
    SvidRoleKind::Autoscaler,
];

#[derive(Debug, Default)]
struct PemReloadState {
    last_fp: Option<[BlobId; 3]>,
    last_err: Option<String>,
}

/// Loaded, verified X.509-SVID identity material ready to wire into `rvisor-infra-registry`
/// mTLS 1.3 servers and clients.
#[derive(Clone)]
pub struct RegistrySvidPemMaterial {
    /// Verified SPIFFE identity extracted from the leaf certificate.
    pub svid_id: SvidId,
    /// Dynamic certificate resolver backed by the loaded leaf + intermediate chain and key.
    pub resolver: Arc<RotatingSvidStore>,
    /// Verified trust-anchor bundle store for peer certificate verification.
    pub trust_bundle: TrustBundleStore,
    reload_state: Arc<Mutex<PemReloadState>>,
}

/// Background Unix `SIGHUP` handler that immediately reloads on-disk X.509-SVID PEM
/// credentials without restarting listeners or connectors.
///
/// Dropping this handle closes the signal iterator and joins the background thread cleanly.
#[cfg(unix)]
pub struct SvidSighupReloader {
    signal_handle: signal_hook::iterator::Handle,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl std::fmt::Debug for SvidSighupReloader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SvidSighupReloader")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

#[cfg(unix)]
impl SvidSighupReloader {
    /// Stop the background `SIGHUP` listener and join its thread.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.signal_handle.close();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
impl Drop for SvidSighupReloader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for RegistrySvidPemMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistrySvidPemMaterial")
            .field("svid_id", &self.svid_id)
            .finish_non_exhaustive()
    }
}

fn read_pem_file_bytes(path: &Path, label: &str) -> Result<Vec<u8>, RegistryError> {
    fs::read(path).map_err(|e| {
        RegistryError::InvalidInput(format!("failed to read {label} {}: {e}", path.display()))
    })
}

fn parse_svid_pem_bytes(
    cert_pem: &[u8],
    cert_chain_path: &Path,
    key_pem: &[u8],
    private_key_path: &Path,
    bundle_pem: &[u8],
    trust_bundle_path: &Path,
    trust_domain: &str,
) -> Result<(LeafSvid, TrustBundle), RegistryError> {
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }

    let cert_chain_der: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            RegistryError::InvalidInput(format!(
                "invalid PEM certificate in {}: {e}",
                cert_chain_path.display()
            ))
        })?;
    if cert_chain_der.is_empty() {
        return Err(RegistryError::InvalidInput(format!(
            "SVID cert chain {} contains no certificates",
            cert_chain_path.display()
        )));
    }

    let key_der = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "invalid PEM private key in {}: {e}",
            private_key_path.display()
        ))
    })?;
    let pkcs8_der: PrivatePkcs8KeyDer<'static> = match key_der {
        PrivateKeyDer::Pkcs8(k) => k,
        _ => {
            return Err(RegistryError::InvalidInput(format!(
                "SVID private key {} must be PKCS#8-encoded",
                private_key_path.display()
            )));
        }
    };
    let private_key_pkcs8_der = pkcs8_der.secret_pkcs8_der().to_vec();
    let key_mat =
        Ed25519KeyMaterial::from_pkcs8_der(private_key_pkcs8_der.clone()).map_err(|e| {
            RegistryError::InvalidInput(format!(
                "SVID private key {} is not a valid Ed25519 PKCS#8 key: {e}",
                private_key_path.display()
            ))
        })?;

    let anchor_ders: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(bundle_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            RegistryError::InvalidInput(format!(
                "invalid PEM anchor in {}: {e}",
                trust_bundle_path.display()
            ))
        })?;
    if anchor_ders.is_empty() {
        return Err(RegistryError::InvalidInput(format!(
            "SVID trust bundle {} contains no certificates",
            trust_bundle_path.display()
        )));
    }

    let leaf_parsed = ParsedCert::from_der(cert_chain_der[0].as_ref()).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "failed to parse leaf X.509-SVID certificate in {}: {e}",
            cert_chain_path.display()
        ))
    })?;
    if key_mat.public_key() != &leaf_parsed.public_key {
        return Err(RegistryError::InvalidInput(format!(
            "SVID private key {} does not match leaf certificate public key in {}",
            private_key_path.display(),
            cert_chain_path.display()
        )));
    }
    let svid_id = leaf_parsed.spiffe_id().map_err(|e| {
        RegistryError::InvalidInput(format!(
            "leaf certificate in {} lacks a valid SPIFFE URI SAN: {e}",
            cert_chain_path.display()
        ))
    })?;
    if svid_id.trust_domain != trust_domain {
        return Err(RegistryError::InvalidInput(format!(
            "leaf SVID trust domain {:?} does not match configured trust domain {trust_domain:?}",
            svid_id.trust_domain
        )));
    }

    let bundle = TrustBundle::from_der_anchors(trust_domain, &anchor_ders).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "failed to construct SVID trust bundle from {}: {e}",
            trust_bundle_path.display()
        ))
    })?;
    let intermediates: Vec<&[u8]> = cert_chain_der[1..].iter().map(|c| c.as_ref()).collect();
    bundle
        .verify_leaf_chain(cert_chain_der[0].as_ref(), &intermediates, now_unix_secs())
        .map_err(|e| {
            RegistryError::InvalidInput(format!(
                "SVID leaf certificate {} failed trust-bundle verification: {e}",
                cert_chain_path.display()
            ))
        })?;

    let leaf = LeafSvid {
        svid_id,
        cert_chain_der,
        private_key_pkcs8_der,
        not_before_unix_secs: leaf_parsed.not_before_unix_secs,
        not_after_unix_secs: leaf_parsed.not_after_unix_secs,
    };
    let _ = leaf.to_certified_key().map_err(|e| {
        RegistryError::InvalidInput(format!("failed to construct TLS CertifiedKey: {e}"))
    })?;
    Ok((leaf, bundle))
}

impl RegistrySvidPemMaterial {
    /// Re-read and validate the PEM certificate chain, private key, and trust bundle from disk,
    /// atomically swapping [`Self::trust_bundle`] and [`Self::resolver`] without restarting any
    /// listeners or connectors.
    ///
    /// Fails closed if the reloaded leaf carries a different SPIFFE identity than [`Self::svid_id`];
    /// active credentials remain untouched on error.
    pub fn reload_from_pem_files(
        &self,
        cert_chain_path: &Path,
        private_key_path: &Path,
        trust_bundle_path: &Path,
    ) -> Result<(), RegistryError> {
        let mut state = self.reload_state.lock().unwrap_or_else(|p| p.into_inner());
        let cert_pem = read_pem_file_bytes(cert_chain_path, "SVID cert chain")?;
        let key_pem = read_pem_file_bytes(private_key_path, "SVID private key")?;
        let bundle_pem = read_pem_file_bytes(trust_bundle_path, "SVID trust bundle")?;
        let fp = [
            hash_data(&cert_pem),
            hash_data(&key_pem),
            hash_data(&bundle_pem),
        ];
        let (leaf, bundle) = parse_svid_pem_bytes(
            &cert_pem,
            cert_chain_path,
            &key_pem,
            private_key_path,
            &bundle_pem,
            trust_bundle_path,
            &self.svid_id.trust_domain,
        )?;
        if leaf.svid_id != self.svid_id {
            return Err(RegistryError::InvalidInput(format!(
                "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                leaf.svid_id, self.svid_id
            )));
        }
        self.trust_bundle.update(bundle);
        self.resolver.update(&leaf).map_err(|e| {
            RegistryError::InvalidInput(format!("failed to update SVID resolver: {e}"))
        })?;
        state.last_fp = Some(fp);
        state.last_err = None;
        Ok(())
    }

    /// Spawn a background [`SvidRotationWorker`] polling `cert_chain_path`, `private_key_path`,
    /// and `trust_bundle_path` every `interval` and hot-swapping [`Self::trust_bundle`] and
    /// [`Self::resolver`] whenever the files change cleanly.
    pub fn spawn_pem_reloader(
        &self,
        cert_chain_path: PathBuf,
        private_key_path: PathBuf,
        trust_bundle_path: PathBuf,
        interval: Duration,
    ) -> Result<SvidRotationWorker, RegistryError> {
        if interval.is_zero() {
            return Err(RegistryError::InvalidInput(
                "SVID PEM reload interval must be > 0".into(),
            ));
        }
        let expected_svid_id = self.svid_id.clone();
        let resolver = Arc::clone(&self.resolver);
        let trust_bundle = self.trust_bundle.clone();
        // Share `reload_state` so periodic ticks, SIGHUP reloads, and manual reloads are strictly
        // serialized; `last_fp` starts as `None` so a rotation landing before the first tick is
        // never masked by a premature fingerprint.
        let reload_state = Arc::clone(&self.reload_state);

        SvidRotationWorker::spawn(interval, move || {
            let mut state = reload_state.lock().unwrap_or_else(|p| p.into_inner());
            let attempt = || -> Result<Option<[BlobId; 3]>, RegistryError> {
                let cert_pem = read_pem_file_bytes(&cert_chain_path, "SVID cert chain")?;
                let key_pem = read_pem_file_bytes(&private_key_path, "SVID private key")?;
                let bundle_pem = read_pem_file_bytes(&trust_bundle_path, "SVID trust bundle")?;
                let fp = [
                    hash_data(&cert_pem),
                    hash_data(&key_pem),
                    hash_data(&bundle_pem),
                ];
                if state.last_fp == Some(fp) {
                    return Ok(None);
                }
                let (leaf, bundle) = parse_svid_pem_bytes(
                    &cert_pem,
                    &cert_chain_path,
                    &key_pem,
                    &private_key_path,
                    &bundle_pem,
                    &trust_bundle_path,
                    &expected_svid_id.trust_domain,
                )?;
                if leaf.svid_id != expected_svid_id {
                    return Err(RegistryError::InvalidInput(format!(
                        "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                        leaf.svid_id, expected_svid_id
                    )));
                }
                let bundle_changed = state.last_fp.is_none_or(|prev| prev[2] != fp[2]);
                let leaf_changed = state
                    .last_fp
                    .is_none_or(|prev| prev[0] != fp[0] || prev[1] != fp[1]);
                if bundle_changed {
                    trust_bundle.update(bundle);
                }
                if leaf_changed {
                    resolver.update(&leaf).map_err(|e| {
                        RegistryError::InvalidInput(format!("failed to update SVID resolver: {e}"))
                    })?;
                }
                Ok(Some(fp))
            };

            match attempt() {
                Ok(Some(fp)) => {
                    state.last_fp = Some(fp);
                    state.last_err = None;
                }
                Ok(None) => {
                    state.last_err = None;
                }
                Err(err) => {
                    let msg = err.to_string();
                    if state.last_err.as_deref() != Some(msg.as_str()) {
                        eprintln!(
                            "rvisor-infra-registry: SVID PEM hot-reload skipped (keeping active credentials): {msg}"
                        );
                        state.last_err = Some(msg);
                    }
                }
            }
        })
        .map_err(|e| {
            RegistryError::InvalidInput(format!("failed to spawn SVID PEM reloader: {e}"))
        })
    }

    /// Spawn a background Unix `SIGHUP` handler that immediately re-reads, validates, and swaps
    /// `cert_chain_path`, `private_key_path`, and `trust_bundle_path` on every `SIGHUP`.
    ///
    /// Serialized with [`Self::reload_from_pem_files`] and [`Self::spawn_pem_reloader`].
    /// Dropping the returned [`SvidSighupReloader`] closes the signal handler and joins its thread.
    #[cfg(unix)]
    pub fn spawn_sighup_reloader(
        &self,
        cert_chain_path: PathBuf,
        private_key_path: PathBuf,
        trust_bundle_path: PathBuf,
    ) -> Result<SvidSighupReloader, RegistryError> {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGHUP])
            .map_err(|e| {
                RegistryError::InvalidInput(format!("failed to register SIGHUP handler: {e}"))
            })?;
        let signal_handle = signals.handle();
        let expected_svid_id = self.svid_id.clone();
        let resolver = Arc::clone(&self.resolver);
        let trust_bundle = self.trust_bundle.clone();
        let reload_state = Arc::clone(&self.reload_state);

        let thread = std::thread::Builder::new()
            .name("registry-svid-sighup".into())
            .spawn(move || {
                for _sig in signals.forever() {
                    let mut state = reload_state.lock().unwrap_or_else(|p| p.into_inner());
                    let attempt = || -> Result<[BlobId; 3], RegistryError> {
                        let cert_pem = read_pem_file_bytes(&cert_chain_path, "SVID cert chain")?;
                        let key_pem = read_pem_file_bytes(&private_key_path, "SVID private key")?;
                        let bundle_pem =
                            read_pem_file_bytes(&trust_bundle_path, "SVID trust bundle")?;
                        let fp = [
                            hash_data(&cert_pem),
                            hash_data(&key_pem),
                            hash_data(&bundle_pem),
                        ];
                        let (leaf, bundle) = parse_svid_pem_bytes(
                            &cert_pem,
                            &cert_chain_path,
                            &key_pem,
                            &private_key_path,
                            &bundle_pem,
                            &trust_bundle_path,
                            &expected_svid_id.trust_domain,
                        )?;
                        if leaf.svid_id != expected_svid_id {
                            return Err(RegistryError::InvalidInput(format!(
                                "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                                leaf.svid_id, expected_svid_id
                            )));
                        }
                        trust_bundle.update(bundle);
                        resolver.update(&leaf).map_err(|e| {
                            RegistryError::InvalidInput(format!(
                                "failed to update SVID resolver: {e}"
                            ))
                        })?;
                        Ok(fp)
                    };

                    match attempt() {
                        Ok(fp) => {
                            state.last_fp = Some(fp);
                            state.last_err = None;
                            eprintln!(
                                "rvisor-infra-registry: reloaded SVID PEM on SIGHUP (identity={})",
                                expected_svid_id
                            );
                        }
                        Err(err) => {
                            eprintln!(
                                "rvisor-infra-registry: SIGHUP SVID PEM reload failed (keeping active credentials): {err}"
                            );
                        }
                    }
                }
            })
            .map_err(|e| {
                signal_handle.close();
                RegistryError::InvalidInput(format!(
                    "failed to spawn SIGHUP SVID PEM reloader thread: {e}"
                ))
            })?;

        Ok(SvidSighupReloader {
            signal_handle,
            thread: Some(thread),
        })
    }
}

/// Load and validate an X.509-SVID certificate chain, PKCS#8 Ed25519 private key, and trust
/// bundle from PEM files.
///
/// Fails closed if:
/// - any file cannot be read or contains invalid/empty PEM blocks,
/// - the private key is not PKCS#8 Ed25519 or does not match the leaf certificate's public key,
/// - the leaf certificate lacks a valid SPIFFE SAN matching `trust_domain`, or
/// - the leaf chain does not verify against the trust bundle at the current wall-clock time.
pub fn load_svid_from_pem_files(
    cert_chain_path: &Path,
    private_key_path: &Path,
    trust_bundle_path: &Path,
    trust_domain: &str,
) -> Result<RegistrySvidPemMaterial, RegistryError> {
    let cert_pem = read_pem_file_bytes(cert_chain_path, "SVID cert chain")?;
    let key_pem = read_pem_file_bytes(private_key_path, "SVID private key")?;
    let bundle_pem = read_pem_file_bytes(trust_bundle_path, "SVID trust bundle")?;
    let (leaf, bundle) = parse_svid_pem_bytes(
        &cert_pem,
        cert_chain_path,
        &key_pem,
        private_key_path,
        &bundle_pem,
        trust_bundle_path,
        trust_domain,
    )?;
    let svid_id = leaf.svid_id.clone();
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).map_err(|e| {
        RegistryError::InvalidInput(format!("failed to initialize SVID resolver: {e}"))
    })?);
    let trust_bundle = TrustBundleStore::new(bundle);

    Ok(RegistrySvidPemMaterial {
        svid_id,
        resolver,
        trust_bundle,
        reload_state: Arc::new(Mutex::new(PemReloadState::default())),
    })
}

/// Parse a comma-separated list of [`SvidRoleKind`] names (case-insensitive) for inbound
/// registry mTLS authorization.
///
/// Supported role names: `worker`, `switch`, `edge`, `api`, `scheduler`, `log`, `membership`,
/// `autoscaler`. Rejects empty input, empty segments, whitespace-padded segments, and unknown
/// roles.
pub fn parse_client_roles(raw: &str) -> Result<Vec<SvidRoleKind>, RegistryError> {
    if raw.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS client roles list must be non-empty".into(),
        ));
    }
    let mut roles = Vec::new();
    for segment in raw.split(',') {
        if segment.is_empty() || segment.trim() != segment {
            return Err(RegistryError::InvalidInput(format!(
                "invalid mTLS client roles list {raw:?}: empty or whitespace-padded segment"
            )));
        }
        let kind = match segment.to_ascii_lowercase().as_str() {
            "worker" => SvidRoleKind::Worker,
            "switch" => SvidRoleKind::Switch,
            "edge" => SvidRoleKind::Edge,
            "api" => SvidRoleKind::Api,
            "scheduler" => SvidRoleKind::Scheduler,
            "log" => SvidRoleKind::Log,
            "membership" => SvidRoleKind::Membership,
            "autoscaler" => SvidRoleKind::Autoscaler,
            other => {
                return Err(RegistryError::InvalidInput(format!(
                    "unknown mTLS client role {other:?} (expected one of: worker, switch, edge, api, scheduler, log, membership, autoscaler)"
                )));
            }
        };
        if !roles.contains(&kind) {
            roles.push(kind);
        }
    }
    Ok(roles)
}

/// Build a TLS 1.3 mTLS [`ServerConfig`] for [`crate::RegistryHttpServer`].
///
/// Authorizes client certificates whose SPIFFE identity belongs to `trust_domain`, optionally
/// scoped to `region`, with one of `allowed_roles`.
pub fn build_registry_server_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: impl Into<String>,
    region: Option<String>,
    allowed_roles: &[SvidRoleKind],
) -> Result<Arc<ServerConfig>, RegistryError> {
    let trust_domain = trust_domain.into();
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.as_deref() == Some("") {
        return Err(RegistryError::InvalidInput(
            "mTLS region must be non-empty when set".into(),
        ));
    }
    if allowed_roles.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS allowed_roles must be non-empty".into(),
        ));
    }

    let policy = match region {
        Some(region) => PeerPolicy::roles_in_region(trust_domain, region, allowed_roles.to_vec()),
        None => PeerPolicy::roles_in_trust_domain(trust_domain, allowed_roles.to_vec()),
    };
    build_mtls_server_config(resolver, trust_bundle, policy).map_err(|e| {
        RegistryError::InvalidInput(format!("failed to build registry server mTLS config: {e}"))
    })
}

/// Wrapper around [`SvidServerCertVerifier`] enforcing an exact `SvidRole::Log { region, shard }`
/// match during the TLS 1.3 handshake.
#[derive(Debug)]
struct LogShardServerVerifier {
    inner: SvidServerCertVerifier,
    expected_region: String,
    expected_shard: String,
    service_label: &'static str,
}

impl ServerCertVerifier for LogShardServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        let peer = extract_peer_svid(Some(std::slice::from_ref(end_entity))).map_err(|e| {
            rustls::Error::General(format!(
                "failed extracting {} server SVID: {e}",
                self.service_label
            ))
        })?;
        match peer.role() {
            Ok(SvidRole::Log { region, shard, .. })
                if region == self.expected_region && shard == self.expected_shard =>
            {
                Ok(verified)
            }
            Ok(SvidRole::Log { region, shard, .. }) => Err(rustls::Error::General(format!(
                "{} server SVID ({region}/{shard}) does not match expected ({}/{})",
                self.service_label, self.expected_region, self.expected_shard
            ))),
            Ok(other) => Err(rustls::Error::General(format!(
                "{} server SVID role {:?} is not Log",
                self.service_label,
                other.kind()
            ))),
            Err(e) => Err(rustls::Error::General(format!(
                "invalid {} server SVID role: {e}",
                self.service_label
            ))),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

fn build_log_shard_client_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: String,
    region: String,
    expected_shard: String,
    service_label: &'static str,
) -> Result<Arc<ClientConfig>, RegistryError> {
    let policy = PeerPolicy::roles_in_region(trust_domain, region.clone(), [SvidRoleKind::Log]);
    let verifier = Arc::new(LogShardServerVerifier {
        inner: SvidServerCertVerifier::new(trust_bundle, policy),
        expected_region: region,
        expected_shard,
        service_label,
    });
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| {
            RegistryError::InvalidInput(format!(
                "failed to build {service_label} client mTLS config: {e}"
            ))
        })?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(resolver);
    cfg.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(cfg))
}

/// Build a TLS 1.3 mTLS [`LogMtlsConnector`] for [`crate::LogClientLiveRootSource`] targeting
/// `rvisor-infra-log` shards in `(trust_domain, region)` (and optional exact `expected_shard`).
///
/// Backed by `material.resolver` and `material.trust_bundle` via
/// [`LogMtlsConnector::from_rotating_stores`] so SVID and trust-bundle hot-reloads take effect
/// automatically on subsequent connections. Enforces that the remote server presents a valid
/// X.509-SVID with role [`SvidRoleKind::Log`] in `trust_domain` and `region`, and (when
/// `expected_shard` is `Some`) an exact shard match.
pub fn build_log_client_tls(
    material: &RegistrySvidPemMaterial,
    trust_domain: impl Into<String>,
    region: impl Into<String>,
    expected_shard: Option<String>,
) -> Result<LogMtlsConnector, RegistryError> {
    let trust_domain = trust_domain.into();
    let region = region.into();
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS region must be non-empty".into(),
        ));
    }
    if expected_shard.as_deref() == Some("") {
        return Err(RegistryError::InvalidInput(
            "mTLS log shard must be non-empty when set".into(),
        ));
    }
    LogMtlsConnector::from_rotating_stores(
        trust_domain,
        region,
        expected_shard,
        Arc::clone(&material.resolver),
        material.trust_bundle.clone(),
    )
    .map_err(|e| {
        RegistryError::InvalidInput(format!("failed to build log client mTLS config: {e}"))
    })
}

/// Build a TLS 1.3 mTLS [`ClientConfig`] for [`crate::VolumeServiceRootSource`] targeting an
/// `rvisor-infra-volume` cluster in `(trust_domain, region)` (and optional exact `cluster` shard).
///
/// Enforces that the remote server presents a valid X.509-SVID with role [`SvidRoleKind::Log`]
/// in `trust_domain` and `region`, and (when `expected_cluster` is `Some`) an exact shard match.
pub fn build_volume_client_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: impl Into<String>,
    region: impl Into<String>,
    expected_cluster: Option<String>,
) -> Result<Arc<ClientConfig>, RegistryError> {
    let trust_domain = trust_domain.into();
    let region = region.into();
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS region must be non-empty".into(),
        ));
    }
    if expected_cluster.as_deref() == Some("") {
        return Err(RegistryError::InvalidInput(
            "mTLS volume cluster must be non-empty when set".into(),
        ));
    }

    match expected_cluster {
        None => {
            let policy = PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Log]);
            build_mtls_client_config(resolver, trust_bundle, policy).map_err(|e| {
                RegistryError::InvalidInput(format!(
                    "failed to build volume client mTLS config: {e}"
                ))
            })
        }
        Some(cluster) => build_log_shard_client_tls(
            resolver,
            trust_bundle,
            trust_domain,
            region,
            cluster,
            "volume",
        ),
    }
}

/// Build a TLS 1.3 mTLS [`ClientConfig`] for [`crate::DataServiceLiveRootSource`] targeting
/// `rvisor-infra-data` members in `(trust_domain, region, expected_shard)`.
///
/// Enforces that the remote server presents a valid X.509-SVID with role
/// `SvidRole::Log { region, shard, .. }` matching `trust_domain`, `region`, and `expected_shard`
/// (typically [`DEFAULT_DATA_SVID_SHARD`], `"data"`), preventing non-data log shards from
/// impersonating `rvisor-infra-data`.
pub fn build_data_client_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: impl Into<String>,
    region: impl Into<String>,
    expected_shard: impl Into<String>,
) -> Result<Arc<ClientConfig>, RegistryError> {
    let trust_domain = trust_domain.into();
    let region = region.into();
    let expected_shard = expected_shard.into();
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS region must be non-empty".into(),
        ));
    }
    if expected_shard.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS data shard must be non-empty".into(),
        ));
    }
    build_log_shard_client_tls(
        resolver,
        trust_bundle,
        trust_domain,
        region,
        expected_shard,
        "data",
    )
}

/// Parse an owned TLS SNI [`ServerName`] from a non-empty hostname or IP literal.
pub fn parse_server_name(server_name: &str) -> Result<ServerName<'static>, RegistryError> {
    if server_name.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS server_name must be non-empty".into(),
        ));
    }
    ServerName::try_from(server_name.to_owned()).map_err(|e| {
        RegistryError::InvalidInput(format!("invalid mTLS server_name {server_name:?}: {e}"))
    })
}
