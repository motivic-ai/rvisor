//! `rvisor-infra-svid` mTLS 1.3 helpers for `rvisor-worker-pager`.
//!
//! Loads X.509-SVID PEM certificate chains, PKCS#8 Ed25519 private keys, and trust bundles from
//! disk with fail-closed startup validation (leaf-key public-key binding, SPIFFE trust-domain
//! check, and chain verification against the trust bundle) and builds TLS 1.3 `rustls` configs
//! for:
//! - Outbound `RVVM` shared-volume relay connections ([`build_volume_relay_client_tls`],
//!   authorizing `SvidRoleKind::Log` servers in the configured trust domain, region, and optional
//!   volume shard cluster).
//! - Cross-worker `RVPM` dirty-extent streaming ([`build_peer_stream_mtls_configs`], authorizing
//!   `SvidRoleKind::Worker` peers in the configured trust domain and region).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rvisor_blob::{BlobId, hash_data};
use rvisor_infra_svid::{
    Ed25519KeyMaterial, LeafSvid, ParsedCert, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, SvidRotationWorker, SvidServerCertVerifier, TrustBundle, TrustBundleStore,
    build_mtls_client_config, build_mtls_server_config, extract_peer_svid, now_unix_secs,
};

use crate::error::PagerError;

/// Default SNI server name used when dialing `rvisor-infra-volume` over TLS 1.3 mTLS.
pub const DEFAULT_VOLUME_TLS_SERVER_NAME: &str = "rvisor-volume.internal";

/// Default on-disk X.509-SVID PEM hot-reload polling interval in milliseconds (`5_000 ms`).
pub const DEFAULT_SVID_RELOAD_INTERVAL_MS: u64 = 5_000;

/// Default on-disk X.509-SVID PEM hot-reload polling interval (`5 s`).
pub const DEFAULT_SVID_RELOAD_INTERVAL: Duration =
    Duration::from_millis(DEFAULT_SVID_RELOAD_INTERVAL_MS);

#[derive(Debug, Default)]
struct PemReloadState {
    last_fp: Option<[BlobId; 3]>,
    last_err: Option<String>,
}

/// Loaded, verified X.509-SVID identity material ready to wire into `rvisor-worker-pager`
/// mTLS 1.3 clients and servers.
#[derive(Clone)]
pub struct PagerSvidPemMaterial {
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

impl std::fmt::Debug for PagerSvidPemMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PagerSvidPemMaterial")
            .field("svid_id", &self.svid_id)
            .finish_non_exhaustive()
    }
}

fn read_pem_file_bytes(path: &Path, label: &str) -> Result<Vec<u8>, PagerError> {
    fs::read(path).map_err(|e| {
        PagerError::InvalidConfig(format!("failed to read {label} {}: {e}", path.display()))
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
) -> Result<(LeafSvid, TrustBundle), PagerError> {
    if trust_domain.is_empty() {
        return Err(PagerError::InvalidConfig(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }

    let cert_chain_der: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            PagerError::InvalidConfig(format!(
                "invalid PEM certificate in {}: {e}",
                cert_chain_path.display()
            ))
        })?;
    if cert_chain_der.is_empty() {
        return Err(PagerError::InvalidConfig(format!(
            "SVID cert chain {} contains no certificates",
            cert_chain_path.display()
        )));
    }

    let key_der = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| {
        PagerError::InvalidConfig(format!(
            "invalid PEM private key in {}: {e}",
            private_key_path.display()
        ))
    })?;
    let pkcs8_der: PrivatePkcs8KeyDer<'static> = match key_der {
        PrivateKeyDer::Pkcs8(k) => k,
        _ => {
            return Err(PagerError::InvalidConfig(format!(
                "SVID private key {} must be PKCS#8-encoded",
                private_key_path.display()
            )));
        }
    };
    let private_key_pkcs8_der = pkcs8_der.secret_pkcs8_der().to_vec();
    let key_mat =
        Ed25519KeyMaterial::from_pkcs8_der(private_key_pkcs8_der.clone()).map_err(|e| {
            PagerError::InvalidConfig(format!(
                "SVID private key {} is not a valid Ed25519 PKCS#8 key: {e}",
                private_key_path.display()
            ))
        })?;

    let anchor_ders: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(bundle_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            PagerError::InvalidConfig(format!(
                "invalid PEM anchor in {}: {e}",
                trust_bundle_path.display()
            ))
        })?;
    if anchor_ders.is_empty() {
        return Err(PagerError::InvalidConfig(format!(
            "SVID trust bundle {} contains no certificates",
            trust_bundle_path.display()
        )));
    }

    let leaf_parsed = ParsedCert::from_der(cert_chain_der[0].as_ref()).map_err(|e| {
        PagerError::InvalidConfig(format!(
            "failed to parse leaf X.509-SVID certificate in {}: {e}",
            cert_chain_path.display()
        ))
    })?;
    if key_mat.public_key() != &leaf_parsed.public_key {
        return Err(PagerError::InvalidConfig(format!(
            "SVID private key {} does not match leaf certificate public key in {}",
            private_key_path.display(),
            cert_chain_path.display()
        )));
    }
    let svid_id = leaf_parsed.spiffe_id().map_err(|e| {
        PagerError::InvalidConfig(format!(
            "leaf certificate in {} lacks a valid SPIFFE URI SAN: {e}",
            cert_chain_path.display()
        ))
    })?;
    if svid_id.trust_domain != trust_domain {
        return Err(PagerError::InvalidConfig(format!(
            "leaf SVID trust domain {:?} does not match configured trust domain {trust_domain:?}",
            svid_id.trust_domain
        )));
    }

    let bundle = TrustBundle::from_der_anchors(trust_domain, &anchor_ders).map_err(|e| {
        PagerError::InvalidConfig(format!(
            "failed to construct SVID trust bundle from {}: {e}",
            trust_bundle_path.display()
        ))
    })?;
    let intermediates: Vec<&[u8]> = cert_chain_der[1..].iter().map(|c| c.as_ref()).collect();
    bundle
        .verify_leaf_chain(cert_chain_der[0].as_ref(), &intermediates, now_unix_secs())
        .map_err(|e| {
            PagerError::InvalidConfig(format!(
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
        PagerError::InvalidConfig(format!("failed to construct TLS CertifiedKey: {e}"))
    })?;
    Ok((leaf, bundle))
}

impl PagerSvidPemMaterial {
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
    ) -> Result<(), PagerError> {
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
            return Err(PagerError::InvalidConfig(format!(
                "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                leaf.svid_id, self.svid_id
            )));
        }
        self.trust_bundle.update(bundle);
        self.resolver.update(&leaf).map_err(|e| {
            PagerError::InvalidConfig(format!("failed to update SVID resolver: {e}"))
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
    ) -> Result<SvidRotationWorker, PagerError> {
        if interval.is_zero() {
            return Err(PagerError::InvalidConfig(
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
            let attempt = || -> Result<Option<[BlobId; 3]>, PagerError> {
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
                    return Err(PagerError::InvalidConfig(format!(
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
                        PagerError::InvalidConfig(format!("failed to update SVID resolver: {e}"))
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
                            "rvisor-worker-pager: SVID PEM hot-reload skipped (keeping active credentials): {msg}"
                        );
                        state.last_err = Some(msg);
                    }
                }
            }
        })
        .map_err(|e| {
            PagerError::InvalidConfig(format!("failed to spawn SVID PEM reloader: {e}"))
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
    ) -> Result<SvidSighupReloader, PagerError> {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGHUP])
            .map_err(|e| {
                PagerError::InvalidConfig(format!("failed to register SIGHUP handler: {e}"))
            })?;
        let signal_handle = signals.handle();
        let expected_svid_id = self.svid_id.clone();
        let resolver = Arc::clone(&self.resolver);
        let trust_bundle = self.trust_bundle.clone();
        let reload_state = Arc::clone(&self.reload_state);

        let thread = std::thread::Builder::new()
            .name("pager-svid-sighup".into())
            .spawn(move || {
                for _sig in signals.forever() {
                    let mut state = reload_state.lock().unwrap_or_else(|p| p.into_inner());
                    let attempt = || -> Result<[BlobId; 3], PagerError> {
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
                            return Err(PagerError::InvalidConfig(format!(
                                "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                                leaf.svid_id, expected_svid_id
                            )));
                        }
                        trust_bundle.update(bundle);
                        resolver.update(&leaf).map_err(|e| {
                            PagerError::InvalidConfig(format!(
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
                                "rvisor-worker-pager: reloaded SVID PEM on SIGHUP (identity={})",
                                expected_svid_id
                            );
                        }
                        Err(err) => {
                            eprintln!(
                                "rvisor-worker-pager: SIGHUP SVID PEM reload failed (keeping active credentials): {err}"
                            );
                        }
                    }
                }
            })
            .map_err(|e| {
                signal_handle.close();
                PagerError::InvalidConfig(format!(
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
) -> Result<PagerSvidPemMaterial, PagerError> {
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
        PagerError::InvalidConfig(format!("failed to initialize SVID resolver: {e}"))
    })?);
    let trust_bundle = TrustBundleStore::new(bundle);

    Ok(PagerSvidPemMaterial {
        svid_id,
        resolver,
        trust_bundle,
        reload_state: Arc::new(Mutex::new(PemReloadState::default())),
    })
}

/// Wrapper around [`SvidServerCertVerifier`] enforcing an exact `SvidRole::Log { region, shard }`
/// match during the TLS 1.3 handshake.
#[derive(Debug)]
struct VolumeClusterServerVerifier {
    inner: SvidServerCertVerifier,
    expected_region: String,
    expected_cluster: String,
}

impl ServerCertVerifier for VolumeClusterServerVerifier {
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
            rustls::Error::General(format!("failed extracting volume server SVID: {e}"))
        })?;
        match peer.role() {
            Ok(SvidRole::Log { region, shard, .. })
                if region == self.expected_region && shard == self.expected_cluster =>
            {
                Ok(verified)
            }
            Ok(SvidRole::Log { region, shard, .. }) => Err(rustls::Error::General(format!(
                "volume server SVID ({region}/{shard}) does not match expected ({}/{})",
                self.expected_region, self.expected_cluster
            ))),
            Ok(other) => Err(rustls::Error::General(format!(
                "volume server SVID role {:?} is not Log",
                other.kind()
            ))),
            Err(e) => Err(rustls::Error::General(format!(
                "invalid volume server SVID role: {e}"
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

/// Build a TLS 1.3 mTLS [`ClientConfig`] for [`crate::SocketVolumeRelayBackend`] targeting an
/// `rvisor-infra-volume` cluster in `(trust_domain, region)` (and optional exact `cluster` shard).
///
/// Enforces that the remote server presents a valid X.509-SVID with role [`SvidRoleKind::Log`]
/// in `trust_domain` and `region`, and (when `expected_cluster` is `Some`) an exact shard match.
pub fn build_volume_relay_client_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: impl Into<String>,
    region: impl Into<String>,
    expected_cluster: Option<String>,
) -> Result<Arc<ClientConfig>, PagerError> {
    let trust_domain = trust_domain.into();
    let region = region.into();
    if trust_domain.is_empty() {
        return Err(PagerError::InvalidConfig(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.is_empty() {
        return Err(PagerError::InvalidConfig(
            "mTLS region must be non-empty".into(),
        ));
    }
    if expected_cluster.as_deref() == Some("") {
        return Err(PagerError::InvalidConfig(
            "mTLS volume cluster must be non-empty when set".into(),
        ));
    }

    let policy = PeerPolicy::roles_in_region(trust_domain, region.clone(), [SvidRoleKind::Log]);
    match expected_cluster {
        None => build_mtls_client_config(resolver, trust_bundle, policy).map_err(|e| {
            PagerError::InvalidConfig(format!("failed to build volume relay mTLS: {e}"))
        }),
        Some(cluster) => {
            let verifier = Arc::new(VolumeClusterServerVerifier {
                inner: SvidServerCertVerifier::new(trust_bundle, policy),
                expected_region: region,
                expected_cluster: cluster,
            });
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut cfg = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| {
                    PagerError::InvalidConfig(format!("failed to build volume relay mTLS: {e}"))
                })?
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_client_cert_resolver(resolver);
            cfg.resumption = rustls::client::Resumption::disabled();
            Ok(Arc::new(cfg))
        }
    }
}

/// Build matching TLS 1.3 mTLS `(ServerConfig, ClientConfig)` for cross-worker `RVPM` peer
/// streaming (`PeerStreamServer` / `PeerStreamClient`), authorizing only `SvidRoleKind::Worker`
/// peers in `(trust_domain, region)`.
pub fn build_peer_stream_mtls_configs(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: impl Into<String>,
    region: impl Into<String>,
) -> Result<(Arc<ServerConfig>, Arc<ClientConfig>), PagerError> {
    let trust_domain = trust_domain.into();
    let region = region.into();
    if trust_domain.is_empty() {
        return Err(PagerError::InvalidConfig(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.is_empty() {
        return Err(PagerError::InvalidConfig(
            "mTLS region must be non-empty".into(),
        ));
    }

    let server_policy =
        PeerPolicy::roles_in_region(trust_domain.clone(), region.clone(), [SvidRoleKind::Worker]);
    let client_policy = PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Worker]);

    let server_cfg =
        build_mtls_server_config(Arc::clone(&resolver), trust_bundle.clone(), server_policy)
            .map_err(|e| {
                PagerError::InvalidConfig(format!("failed to build peer stream server mTLS: {e}"))
            })?;
    let client_cfg =
        build_mtls_client_config(resolver, trust_bundle, client_policy).map_err(|e| {
            PagerError::InvalidConfig(format!("failed to build peer stream client mTLS: {e}"))
        })?;
    Ok((server_cfg, client_cfg))
}

/// Parse an owned TLS SNI [`ServerName`] from a non-empty hostname or IP literal.
pub fn parse_server_name(server_name: &str) -> Result<ServerName<'static>, PagerError> {
    if server_name.is_empty() {
        return Err(PagerError::InvalidConfig(
            "mTLS server_name must be non-empty".into(),
        ));
    }
    ServerName::try_from(server_name.to_owned()).map_err(|e| {
        PagerError::InvalidConfig(format!("invalid mTLS server_name {server_name:?}: {e}"))
    })
}
