//! `rvisor-infra-svid` X.509-SVID mTLS 1.3 helpers for `rvisor-infra-volume`.
//!
//! Covers both client-facing `RVVM` server mTLS (`VolumeServer::with_tls_config`) and
//! inter-node Raft peer mTLS (`RaftConfig::with_peer_mtls` / `BoundRaftNode::bind_with_mtls`),
//! plus PEM file loading for the `rvisor-infra-volume` CLI binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rvisor_blob::{BlobId, hash_data};
use rvisor_infra_log::raft::{DEFAULT_RAFT_TLS_SERVER_NAME, RaftPeerMtlsConfig};
use rvisor_infra_svid::{
    Ed25519KeyMaterial, LeafSvid, MtlsTcpAcceptor, MtlsTcpConnector, ParsedCert, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, SvidRotationWorker, TrustBundle,
    TrustBundleStore, build_mtls_client_config, build_mtls_server_config, now_unix_secs,
};

use crate::error::VolumeError;

/// Default TLS 1.3 connect/handshake timeout for `rvisor-infra-volume` Raft peer mTLS links.
pub const DEFAULT_VOLUME_MTLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Loaded X.509-SVID leaf material and trust bundle ready for `RVVM` and Raft peer mTLS 1.3.
#[derive(Clone, Debug)]
pub struct VolumeSvidPemMaterial {
    /// Parsed SPIFFE identity embedded in the loaded leaf certificate.
    pub svid_id: SvidId,
    /// Hot-swappable leaf SVID resolver (`ResolvesServerCert` + `ResolvesClientCert`).
    pub resolver: Arc<RotatingSvidStore>,
    /// Shared SPIFFE trust-bundle store used to verify peer chains.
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

fn read_pem_file_bytes(path: &Path, label: &str) -> Result<Vec<u8>, VolumeError> {
    fs::read(path).map_err(|e| {
        VolumeError::InvalidArgument(format!("failed to read {label} {}: {e}", path.display()))
    })
}

fn parse_svid_pem_bytes(
    cert_bytes: &[u8],
    cert_chain_path: &Path,
    key_bytes: &[u8],
    key_path: &Path,
    bundle_bytes: &[u8],
    trust_bundle_path: &Path,
    trust_domain: &str,
) -> Result<(LeafSvid, TrustBundle), VolumeError> {
    if trust_domain.is_empty() {
        return Err(VolumeError::InvalidArgument(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }

    let mut cert_chain_der: Vec<CertificateDer<'static>> = Vec::new();
    for item in CertificateDer::pem_slice_iter(cert_bytes) {
        let der = item.map_err(|e| {
            VolumeError::InvalidArgument(format!(
                "invalid PEM certificate in {}: {e}",
                cert_chain_path.display()
            ))
        })?;
        cert_chain_der.push(der);
    }
    if cert_chain_der.is_empty() {
        return Err(VolumeError::InvalidArgument(format!(
            "mTLS cert chain {} contains no certificates",
            cert_chain_path.display()
        )));
    }

    let key_der = PrivatePkcs8KeyDer::from_pem_slice(key_bytes).map_err(|e| {
        VolumeError::InvalidArgument(format!(
            "invalid PKCS#8 mTLS private key in {}: {e}",
            key_path.display()
        ))
    })?;
    let private_key_pkcs8_der = key_der.secret_pkcs8_der().to_vec();
    let key_mat =
        Ed25519KeyMaterial::from_pkcs8_der(private_key_pkcs8_der.clone()).map_err(|e| {
            VolumeError::InvalidArgument(format!(
                "invalid Ed25519 PKCS#8 key in {}: {e}",
                key_path.display()
            ))
        })?;

    let mut anchor_ders: Vec<CertificateDer<'static>> = Vec::new();
    for item in CertificateDer::pem_slice_iter(bundle_bytes) {
        let der = item.map_err(|e| {
            VolumeError::InvalidArgument(format!(
                "invalid PEM trust anchor in {}: {e}",
                trust_bundle_path.display()
            ))
        })?;
        anchor_ders.push(der);
    }
    if anchor_ders.is_empty() {
        return Err(VolumeError::InvalidArgument(format!(
            "mTLS trust bundle {} contains no anchor certificates",
            trust_bundle_path.display()
        )));
    }

    let leaf_parsed = ParsedCert::from_der(cert_chain_der[0].as_ref()).map_err(|e| {
        VolumeError::InvalidArgument(format!(
            "failed to parse leaf X.509-SVID certificate in {}: {e}",
            cert_chain_path.display()
        ))
    })?;
    if key_mat.public_key() != &leaf_parsed.public_key {
        return Err(VolumeError::InvalidArgument(format!(
            "mTLS private key {} does not match leaf certificate public key in {}",
            key_path.display(),
            cert_chain_path.display()
        )));
    }
    let svid_id = leaf_parsed.spiffe_id().map_err(|e| {
        VolumeError::InvalidArgument(format!(
            "leaf certificate in {} lacks a valid SPIFFE URI SAN: {e}",
            cert_chain_path.display()
        ))
    })?;
    if svid_id.trust_domain != trust_domain {
        return Err(VolumeError::InvalidArgument(format!(
            "leaf SVID trust domain `{}` does not match configured trust domain `{trust_domain}`",
            svid_id.trust_domain
        )));
    }

    let trust_bundle_val = TrustBundle::from_der_anchors(trust_domain, &anchor_ders)
        .map_err(|e| VolumeError::InvalidArgument(format!("invalid mTLS trust bundle: {e}")))?;
    let intermediates: Vec<&[u8]> = cert_chain_der[1..].iter().map(|c| c.as_ref()).collect();
    trust_bundle_val
        .verify_leaf_chain(cert_chain_der[0].as_ref(), &intermediates, now_unix_secs())
        .map_err(|e| {
            VolumeError::InvalidArgument(format!(
                "local mTLS leaf certificate chain failed trust-bundle verification: {e}"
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
        VolumeError::InvalidArgument(format!("failed to construct TLS CertifiedKey: {e}"))
    })?;
    Ok((leaf, trust_bundle_val))
}

impl VolumeSvidPemMaterial {
    /// Re-read and validate the PEM certificate chain, private key, and trust bundle from disk,
    /// atomically swapping [`Self::trust_bundle`] and [`Self::resolver`] without restarting any
    /// listeners or connectors.
    ///
    /// Fails closed if the reloaded leaf carries a different SPIFFE identity than [`Self::svid_id`],
    /// if the key does not match the leaf public key, or if the chain does not verify against the
    /// reloaded trust bundle; existing credentials remain untouched on error.
    pub fn reload_from_pem_files(
        &self,
        cert_chain_path: &Path,
        key_path: &Path,
        trust_bundle_path: &Path,
    ) -> Result<(), VolumeError> {
        let mut state = self.reload_state.lock().unwrap_or_else(|p| p.into_inner());
        let cert_bytes = read_pem_file_bytes(cert_chain_path, "mTLS cert chain")?;
        let key_bytes = read_pem_file_bytes(key_path, "PKCS#8 mTLS private key")?;
        let bundle_bytes = read_pem_file_bytes(trust_bundle_path, "mTLS trust bundle")?;
        let fp = [
            hash_data(&cert_bytes),
            hash_data(&key_bytes),
            hash_data(&bundle_bytes),
        ];
        let (leaf, trust_bundle_val) = parse_svid_pem_bytes(
            &cert_bytes,
            cert_chain_path,
            &key_bytes,
            key_path,
            &bundle_bytes,
            trust_bundle_path,
            &self.svid_id.trust_domain,
        )?;
        if leaf.svid_id != self.svid_id {
            return Err(VolumeError::InvalidArgument(format!(
                "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                leaf.svid_id, self.svid_id
            )));
        }
        self.trust_bundle.update(trust_bundle_val);
        self.resolver.update(&leaf).map_err(|e| {
            VolumeError::InvalidArgument(format!("failed to update SVID resolver: {e}"))
        })?;
        state.last_fp = Some(fp);
        state.last_err = None;
        Ok(())
    }

    /// Spawn a background [`SvidRotationWorker`] polling `cert_chain_path`, `key_path`, and
    /// `trust_bundle_path` every `interval` and hot-swapping [`Self::trust_bundle`] and
    /// [`Self::resolver`] whenever the files change cleanly.
    ///
    /// Dropping the returned [`SvidRotationWorker`] stops and joins the background thread.
    pub fn spawn_pem_reloader(
        &self,
        cert_chain_path: PathBuf,
        key_path: PathBuf,
        trust_bundle_path: PathBuf,
        interval: Duration,
    ) -> Result<SvidRotationWorker, VolumeError> {
        if interval.is_zero() {
            return Err(VolumeError::InvalidArgument(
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
            let attempt = || -> Result<Option<[BlobId; 3]>, VolumeError> {
                let cert_bytes = read_pem_file_bytes(&cert_chain_path, "mTLS cert chain")?;
                let key_bytes = read_pem_file_bytes(&key_path, "PKCS#8 mTLS private key")?;
                let bundle_bytes = read_pem_file_bytes(&trust_bundle_path, "mTLS trust bundle")?;
                let fp = [
                    hash_data(&cert_bytes),
                    hash_data(&key_bytes),
                    hash_data(&bundle_bytes),
                ];
                if state.last_fp == Some(fp) {
                    return Ok(None);
                }
                let (leaf, trust_bundle_val) = parse_svid_pem_bytes(
                    &cert_bytes,
                    &cert_chain_path,
                    &key_bytes,
                    &key_path,
                    &bundle_bytes,
                    &trust_bundle_path,
                    &expected_svid_id.trust_domain,
                )?;
                if leaf.svid_id != expected_svid_id {
                    return Err(VolumeError::InvalidArgument(format!(
                        "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                        leaf.svid_id, expected_svid_id
                    )));
                }
                let bundle_changed = state.last_fp.is_none_or(|prev| prev[2] != fp[2]);
                let leaf_changed = state
                    .last_fp
                    .is_none_or(|prev| prev[0] != fp[0] || prev[1] != fp[1]);
                if bundle_changed {
                    trust_bundle.update(trust_bundle_val);
                }
                if leaf_changed {
                    resolver.update(&leaf).map_err(|e| {
                        VolumeError::InvalidArgument(format!("failed to update SVID resolver: {e}"))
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
                            "rvisor-infra-volume: SVID PEM hot-reload skipped (keeping active credentials): {msg}"
                        );
                        state.last_err = Some(msg);
                    }
                }
            }
        })
        .map_err(|e| {
            VolumeError::InvalidArgument(format!("failed to spawn SVID PEM reloader: {e}"))
        })
    }

    /// Spawn a background Unix `SIGHUP` handler that immediately re-reads, validates, and swaps
    /// `cert_chain_path`, `key_path`, and `trust_bundle_path` on every `SIGHUP`.
    ///
    /// Serialized with [`Self::reload_from_pem_files`] and [`Self::spawn_pem_reloader`].
    /// Dropping the returned [`SvidSighupReloader`] closes the signal handler and joins its thread.
    #[cfg(unix)]
    pub fn spawn_sighup_reloader(
        &self,
        cert_chain_path: PathBuf,
        key_path: PathBuf,
        trust_bundle_path: PathBuf,
    ) -> Result<SvidSighupReloader, VolumeError> {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGHUP])
            .map_err(|e| {
                VolumeError::InvalidArgument(format!("failed to register SIGHUP handler: {e}"))
            })?;
        let signal_handle = signals.handle();
        let expected_svid_id = self.svid_id.clone();
        let resolver = Arc::clone(&self.resolver);
        let trust_bundle = self.trust_bundle.clone();
        let reload_state = Arc::clone(&self.reload_state);

        let thread = std::thread::Builder::new()
            .name("volume-svid-sighup".into())
            .spawn(move || {
                for _sig in signals.forever() {
                    let mut state = reload_state.lock().unwrap_or_else(|p| p.into_inner());
                    let attempt = || -> Result<[BlobId; 3], VolumeError> {
                        let cert_bytes = read_pem_file_bytes(&cert_chain_path, "mTLS cert chain")?;
                        let key_bytes =
                            read_pem_file_bytes(&key_path, "PKCS#8 mTLS private key")?;
                        let bundle_bytes =
                            read_pem_file_bytes(&trust_bundle_path, "mTLS trust bundle")?;
                        let fp = [
                            hash_data(&cert_bytes),
                            hash_data(&key_bytes),
                            hash_data(&bundle_bytes),
                        ];
                        let (leaf, trust_bundle_val) = parse_svid_pem_bytes(
                            &cert_bytes,
                            &cert_chain_path,
                            &key_bytes,
                            &key_path,
                            &bundle_bytes,
                            &trust_bundle_path,
                            &expected_svid_id.trust_domain,
                        )?;
                        if leaf.svid_id != expected_svid_id {
                            return Err(VolumeError::InvalidArgument(format!(
                                "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                                leaf.svid_id, expected_svid_id
                            )));
                        }
                        trust_bundle.update(trust_bundle_val);
                        resolver.update(&leaf).map_err(|e| {
                            VolumeError::InvalidArgument(format!(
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
                                "rvisor-infra-volume: reloaded SVID PEM on SIGHUP (identity={})",
                                expected_svid_id
                            );
                        }
                        Err(err) => {
                            eprintln!(
                                "rvisor-infra-volume: SIGHUP SVID PEM reload failed (keeping active credentials): {err}"
                            );
                        }
                    }
                }
            })
            .map_err(|e| {
                signal_handle.close();
                VolumeError::InvalidArgument(format!(
                    "failed to spawn SIGHUP SVID PEM reloader thread: {e}"
                ))
            })?;

        Ok(SvidSighupReloader {
            signal_handle,
            thread: Some(thread),
        })
    }
}

/// Load a PEM-encoded X.509-SVID certificate chain, PKCS#8 Ed25519 private key, and SPIFFE
/// trust anchor bundle from disk, validating key-to-leaf binding and chain verification at
/// startup (fail closed).
pub fn load_svid_from_pem_files(
    cert_chain_path: &Path,
    key_path: &Path,
    trust_bundle_path: &Path,
    trust_domain: &str,
) -> Result<VolumeSvidPemMaterial, VolumeError> {
    let cert_bytes = read_pem_file_bytes(cert_chain_path, "mTLS cert chain")?;
    let key_bytes = read_pem_file_bytes(key_path, "PKCS#8 mTLS private key")?;
    let bundle_bytes = read_pem_file_bytes(trust_bundle_path, "mTLS trust bundle")?;
    let (leaf, trust_bundle_val) = parse_svid_pem_bytes(
        &cert_bytes,
        cert_chain_path,
        &key_bytes,
        key_path,
        &bundle_bytes,
        trust_bundle_path,
        trust_domain,
    )?;
    let svid_id = leaf.svid_id.clone();
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).map_err(|e| {
        VolumeError::InvalidArgument(format!("failed to initialize SVID resolver: {e}"))
    })?);
    let trust_bundle = TrustBundleStore::new(trust_bundle_val);

    Ok(VolumeSvidPemMaterial {
        svid_id,
        resolver,
        trust_bundle,
        reload_state: Arc::new(Mutex::new(PemReloadState::default())),
    })
}

/// Builder for `rvisor-infra-volume` mTLS 1.3 configurations covering both inter-node Raft peer
/// transport (`RaftPeerMtlsConfig`) and client-facing `RVVM` server listeners (`ServerConfig`).
#[derive(Clone, Debug)]
pub struct VolumeRaftMtlsConfig {
    /// Hot-swappable local leaf X.509-SVID resolver.
    pub resolver: Arc<RotatingSvidStore>,
    /// Shared SPIFFE trust-bundle store.
    pub trust_bundle: TrustBundleStore,
    /// SPIFFE trust domain (e.g. `rvisor.internal`).
    pub trust_domain: String,
    /// Deployment region enforced on peer SPIFFE identities (e.g. `us-west-2`).
    pub region: String,
    /// Optional exact volume cluster/shard identifier required on `SvidRole::Log { shard, .. }`
    /// Raft peers so nodes from another Raft group cannot peer with this volume cluster.
    pub expected_cluster: Option<String>,
    /// TLS SNI server name sent on outbound Raft peer connections.
    pub server_name: String,
    /// Connect and TLS handshake timeout for Raft peer connections.
    pub handshake_timeout: Duration,
}

impl VolumeRaftMtlsConfig {
    /// Create a new [`VolumeRaftMtlsConfig`] with [`DEFAULT_RAFT_TLS_SERVER_NAME`] and
    /// [`DEFAULT_VOLUME_MTLS_HANDSHAKE_TIMEOUT`].
    pub fn new(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        trust_domain: impl Into<String>,
        region: impl Into<String>,
    ) -> Self {
        Self {
            resolver,
            trust_bundle,
            trust_domain: trust_domain.into(),
            region: region.into(),
            expected_cluster: None,
            server_name: DEFAULT_RAFT_TLS_SERVER_NAME.to_owned(),
            handshake_timeout: DEFAULT_VOLUME_MTLS_HANDSHAKE_TIMEOUT,
        }
    }

    /// Require every Raft peer to present a `SvidRole::Log` SVID matching `cluster` as its
    /// shard/cluster segment.
    pub fn with_cluster(mut self, cluster: impl Into<String>) -> Self {
        self.expected_cluster = Some(cluster.into());
        self
    }

    /// Override the TLS SNI server name used on outbound Raft peer connections.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = server_name.into();
        self
    }

    /// Override the connect and TLS handshake timeout on Raft peer connections.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Construct a [`RaftPeerMtlsConfig`] enforcing SPIFFE trust domain, region, `SvidRoleKind::Log`,
    /// and (when configured) exact `expected_cluster` match on both inbound and outbound Raft peer
    /// connections.
    pub fn build_raft_peer_mtls(&self) -> Result<RaftPeerMtlsConfig, VolumeError> {
        self.validate_common()?;
        let server_policy = PeerPolicy::roles_in_region(
            self.trust_domain.clone(),
            self.region.clone(),
            [SvidRoleKind::Log],
        );
        let client_policy = PeerPolicy::roles_in_region(
            self.trust_domain.clone(),
            self.region.clone(),
            [SvidRoleKind::Log],
        );
        let server_cfg = build_mtls_server_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            server_policy,
        )
        .map_err(|e| {
            VolumeError::InvalidArgument(format!("failed to build Raft peer server TLS: {e}"))
        })?;
        let client_cfg = build_mtls_client_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            client_policy,
        )
        .map_err(|e| {
            VolumeError::InvalidArgument(format!("failed to build Raft peer client TLS: {e}"))
        })?;

        let acceptor =
            MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(self.handshake_timeout);
        let connector = MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(self.handshake_timeout)
            .with_handshake_timeout(self.handshake_timeout);

        let expected_domain = self.trust_domain.clone();
        let expected_region = self.region.clone();
        let expected_cluster = self.expected_cluster.clone();

        Ok(
            RaftPeerMtlsConfig::new(acceptor, connector, self.server_name.clone())
                .with_peer_verifier(move |peer: &SvidId| {
                    if peer.trust_domain != expected_domain {
                        return Err(format!(
                            "unexpected Raft peer trust domain `{}` (expected `{expected_domain}`)",
                            peer.trust_domain
                        ));
                    }
                    let role = peer
                        .role()
                        .map_err(|e| format!("invalid Raft peer SPIFFE role: {e}"))?;
                    match role {
                        SvidRole::Log { region, shard, .. } => {
                            if region != expected_region {
                                return Err(format!(
                                    "unexpected Raft peer region `{region}` (expected `{expected_region}`)"
                                ));
                            }
                            if let Some(ref want_cluster) = expected_cluster
                                && shard != *want_cluster
                            {
                                return Err(format!(
                                    "unexpected Raft peer cluster `{shard}` (expected `{want_cluster}`)"
                                ));
                            }
                            Ok(())
                        }
                        other => Err(format!(
                            "unauthorized Raft peer role `{:?}` (expected Log)",
                            other.kind()
                        )),
                    }
                }),
        )
    }

    /// Construct a `rustls::ServerConfig` for [`crate::VolumeServer::with_tls_config`] enforcing
    /// SPIFFE trust domain, region, and `allowed_client_roles`.
    pub fn build_rvvm_server_tls(
        &self,
        allowed_client_roles: impl IntoIterator<Item = SvidRoleKind>,
    ) -> Result<Arc<ServerConfig>, VolumeError> {
        self.validate_common()?;
        let roles: Vec<SvidRoleKind> = allowed_client_roles.into_iter().collect();
        if roles.is_empty() {
            return Err(VolumeError::InvalidArgument(
                "RVVM server mTLS requires at least one allowed client role".into(),
            ));
        }
        let policy =
            PeerPolicy::roles_in_region(self.trust_domain.clone(), self.region.clone(), roles);
        build_mtls_server_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            policy,
        )
        .map_err(|e| VolumeError::InvalidArgument(format!("failed to build RVVM server TLS: {e}")))
    }

    fn validate_common(&self) -> Result<(), VolumeError> {
        if self.trust_domain.is_empty() {
            return Err(VolumeError::InvalidArgument(
                "mTLS trust_domain must be non-empty".into(),
            ));
        }
        if self.region.is_empty() {
            return Err(VolumeError::InvalidArgument(
                "mTLS region must be non-empty".into(),
            ));
        }
        if self.server_name.is_empty() {
            return Err(VolumeError::InvalidArgument(
                "mTLS server_name must be non-empty".into(),
            ));
        }
        if self.expected_cluster.as_deref() == Some("") {
            return Err(VolumeError::InvalidArgument(
                "mTLS expected_cluster must be non-empty when set".into(),
            ));
        }
        if self.handshake_timeout.is_zero() {
            return Err(VolumeError::InvalidArgument(
                "mTLS handshake_timeout must be > 0".into(),
            ));
        }
        Ok(())
    }
}
