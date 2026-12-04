//! `rvisor-infra-svid` X.509-SVID mTLS 1.3 helpers for `rvisor-infra-volume`.
//!
//! Covers both client-facing `RVVM` server mTLS (`VolumeServer::with_tls_config`) and
//! inter-node Raft peer mTLS (`RaftConfig::with_peer_mtls` / `BoundRaftNode::bind_with_mtls`),
//! plus PEM file loading for the `rvisor-infra-volume` CLI binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustls::ServerConfig;
use rvisor_infra_log::raft::{DEFAULT_RAFT_TLS_SERVER_NAME, RaftPeerMtlsConfig};
use rvisor_infra_svid::pem::{
    LoadedSvidPem, PemReloadOutcome, PemSvidError, PemSvidReloader, SvidPemPaths,
};
#[cfg(unix)]
use rvisor_infra_svid::pem::{PemSvidReloadHandle, spawn_sighup_reloader_with_hook};
use rvisor_infra_svid::{
    MtlsTcpAcceptor, MtlsTcpConnector, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, SvidRotationWorker, TrustBundleStore, build_mtls_client_config,
    build_mtls_server_config,
};

use crate::error::VolumeError;

/// Default TLS 1.3 connect/handshake timeout for `rvisor-infra-volume` Raft peer mTLS links.
pub const DEFAULT_VOLUME_MTLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default on-disk X.509-SVID PEM hot-reload polling interval in milliseconds (`5_000 ms`).
pub const DEFAULT_SVID_RELOAD_INTERVAL_MS: u64 = 5_000;

/// Default on-disk X.509-SVID PEM hot-reload polling interval (`5 s`).
pub const DEFAULT_SVID_RELOAD_INTERVAL: Duration =
    Duration::from_millis(DEFAULT_SVID_RELOAD_INTERVAL_MS);

/// Loaded X.509-SVID leaf material and trust bundle ready for `RVVM` and Raft peer mTLS 1.3.
#[derive(Clone, Debug)]
pub struct VolumeSvidPemMaterial {
    /// Parsed SPIFFE identity embedded in the loaded leaf certificate.
    pub svid_id: SvidId,
    /// Hot-swappable leaf SVID resolver (`ResolvesServerCert` + `ResolvesClientCert`).
    pub resolver: Arc<RotatingSvidStore>,
    /// Shared SPIFFE trust-bundle store used to verify peer chains.
    pub trust_bundle: TrustBundleStore,
    loaded: LoadedSvidPem,
    reloader: PemSvidReloader,
}

/// Background Unix `SIGHUP` handler that immediately reloads on-disk X.509-SVID PEM
/// credentials without restarting listeners or connectors.
///
/// Dropping this handle unregisters the signal handler and joins the background thread cleanly.
#[cfg(unix)]
#[derive(Debug)]
pub struct SvidSighupReloader {
    handle: PemSvidReloadHandle,
}

#[cfg(unix)]
impl SvidSighupReloader {
    /// Stop the background `SIGHUP` listener and join its thread.
    pub fn stop(self) {
        self.handle.stop();
    }
}

fn map_pem_error(err: PemSvidError) -> VolumeError {
    match err {
        PemSvidError::ChainVerificationFailed(msg) => VolumeError::InvalidArgument(format!(
            "local mTLS leaf certificate chain failed trust-bundle verification: {msg}"
        )),
        other => VolumeError::InvalidArgument(other.to_string()),
    }
}

fn build_identity_reloader(
    paths: SvidPemPaths,
    loaded: &LoadedSvidPem,
    expected_svid_id: SvidId,
) -> PemSvidReloader {
    PemSvidReloader::from_loaded(paths, loaded).with_validator(move |leaf, _bundle| {
        if leaf.svid_id != expected_svid_id {
            return Err(format!(
                "reloaded leaf SPIFFE ID `{}` does not match startup identity `{}`",
                leaf.svid_id, expected_svid_id
            ));
        }
        Ok(())
    })
}

impl VolumeSvidPemMaterial {
    fn reloader_for(
        &self,
        cert_chain_path: PathBuf,
        key_path: PathBuf,
        trust_bundle_path: PathBuf,
    ) -> PemSvidReloader {
        let paths = SvidPemPaths::new(
            cert_chain_path,
            key_path,
            trust_bundle_path,
            self.svid_id.trust_domain.clone(),
        );
        if self.reloader.paths() == &paths {
            return self.reloader.clone();
        }
        build_identity_reloader(paths, &self.loaded, self.svid_id.clone())
    }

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
        let reloader = self.reloader_for(
            cert_chain_path.to_path_buf(),
            key_path.to_path_buf(),
            trust_bundle_path.to_path_buf(),
        );
        reloader.reload_now().map(|_| ()).map_err(map_pem_error)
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
        let reloader = self.reloader_for(cert_chain_path, key_path, trust_bundle_path);
        let mut last_err: Option<String> = None;

        SvidRotationWorker::spawn(interval, move || match reloader.reload_if_changed() {
            Ok(PemReloadOutcome::Swapped(_)) | Ok(PemReloadOutcome::Unchanged) => {
                last_err = None;
            }
            Err(err) => {
                let msg = err.to_string();
                if last_err.as_deref() != Some(msg.as_str()) {
                    eprintln!(
                        "rvisor-infra-volume: SVID PEM hot-reload skipped (keeping active credentials): {msg}"
                    );
                    last_err = Some(msg);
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
        let reloader = self.reloader_for(cert_chain_path, key_path, trust_bundle_path);
        let handle = spawn_sighup_reloader_with_hook(reloader, |res| match res {
            Ok(svid_id) => {
                eprintln!(
                    "rvisor-infra-volume: reloaded SVID PEM on SIGHUP (identity={svid_id})"
                );
            }
            Err(err) => {
                eprintln!(
                    "rvisor-infra-volume: SIGHUP SVID PEM reload failed (keeping active credentials): {err}"
                );
            }
        })
        .map_err(map_pem_error)?;
        Ok(SvidSighupReloader { handle })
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
    let paths = SvidPemPaths::new(cert_chain_path, key_path, trust_bundle_path, trust_domain);
    let loaded = rvisor_infra_svid::load_svid_from_pem_files(&paths).map_err(map_pem_error)?;
    let svid_id = loaded.svid_id.clone();
    let resolver = Arc::clone(&loaded.resolver);
    let trust_bundle = loaded.trust_bundle.clone();
    let reloader = build_identity_reloader(paths, &loaded, svid_id.clone());

    Ok(VolumeSvidPemMaterial {
        svid_id,
        resolver,
        trust_bundle,
        loaded,
        reloader,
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
