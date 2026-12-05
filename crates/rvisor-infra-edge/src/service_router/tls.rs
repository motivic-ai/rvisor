use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rustls::server::ResolvesServerCert;
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{ServerConfig, SignatureAlgorithm, SignatureScheme};
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use rvisor_protocol::ProjectId;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::api_client::{AsyncRemoteSignerPool, RemoteSignScheme, SignRequest};
use crate::proxy_tier::IngressDirectory;
use crate::service_domains::{
    matches_wildcard_service_domain, normalize_dns_hostname, normalize_service_domain,
};
use crate::sni_proxy::{PROXY_V2_SIGNATURE, ProxyV2Header};

use super::config::{ServiceTlsConfig, TlsKeySource};
use super::http_helpers::resolve_service_host;

pub(super) fn build_rustls_server_config(
    tls_cfg: &ServiceTlsConfig,
    service_id: &str,
    tenant_id: ProjectId,
    service_hosts: Option<Arc<dyn IngressDirectory>>,
) -> io::Result<(Arc<ServerConfig>, Arc<ServiceCertResolver>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let alpn = if tls_cfg.alpn_protocols.is_empty() {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        tls_cfg.alpn_protocols.clone()
    };

    let (default_cert, _default_cert_id) = build_certified_key(
        provider.as_ref(),
        &tls_cfg.key_source,
        tls_cfg.remote_sign_timeout,
    )?;

    let normalized_service_domain = match &tls_cfg.service_domain {
        Some(raw) => Some(normalize_service_domain(raw).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tls service_domain: {e}"),
            )
        })?),
        None => None,
    };

    let mut custom_certs = HashMap::with_capacity(tls_cfg.custom_domain_certs.len());
    for (raw_host, ks) in &tls_cfg.custom_domain_certs {
        let norm_host = normalize_dns_hostname(raw_host).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tls custom domain `{raw_host}`: {e}"),
            )
        })?;
        let (certified_key, cert_id) =
            build_certified_key(provider.as_ref(), ks, tls_cfg.remote_sign_timeout)?;
        custom_certs.insert(
            norm_host,
            StoredDomainCert {
                cert_id,
                certified_key,
            },
        );
    }

    let any_remote_signer = matches!(tls_cfg.key_source, TlsKeySource::RemoteSigner { .. })
        || tls_cfg
            .custom_domain_certs
            .values()
            .any(|ks| matches!(ks, TlsKeySource::RemoteSigner { .. }));

    let resolver = Arc::new(ServiceCertResolver {
        provider: Arc::clone(&provider),
        remote_sign_timeout: tls_cfg.remote_sign_timeout,
        service_id: service_id.to_owned(),
        tenant_id,
        service_domain: normalized_service_domain,
        service_hosts,
        default_cert,
        custom_certs: RwLock::new(custom_certs),
    });

    // Remote signing pool strictly enforces RFC 8446 §4.4.3 TLS 1.3 CertificateVerify prefix.
    let versions: &[&rustls::SupportedProtocolVersion] = if any_remote_signer {
        &[&rustls::version::TLS13]
    } else {
        &[&rustls::version::TLS13, &rustls::version::TLS12]
    };

    let mut server_cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("tls cfg: {e}")))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>);

    server_cfg.alpn_protocols = alpn;
    server_cfg.send_tls13_tickets = 0;
    Ok((Arc::new(server_cfg), resolver))
}

pub(super) fn build_certified_key(
    provider: &rustls::crypto::CryptoProvider,
    key_source: &TlsKeySource,
    remote_sign_timeout: Duration,
) -> io::Result<(Arc<CertifiedKey>, Option<u64>)> {
    match key_source {
        TlsKeySource::LocalDer {
            cert_chain_der,
            private_key_der,
        } => {
            if cert_chain_der.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "empty TLS certificate chain",
                ));
            }
            let certs: Vec<CertificateDer<'static>> = cert_chain_der
                .iter()
                .map(|c| CertificateDer::from(c.clone()))
                .collect();
            let key_der = load_private_key_der(provider, private_key_der)?;
            let signing_key = provider
                .key_provider
                .load_private_key(key_der)
                .map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("tls key: {e}"))
                })?;
            let certified = CertifiedKey::new(certs, signing_key);
            certified.end_entity_cert().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("tls cert: {e}"))
            })?;
            if let Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::KeyMismatch)) =
                certified.keys_match()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "TLS certificate public key does not match private key",
                ));
            }
            Ok((Arc::new(certified), None))
        }
        TlsKeySource::RemoteSigner {
            cert_chain_der,
            signer_pool,
            tenant_id,
            hostname,
            cert_id,
        } => {
            if cert_chain_der.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "empty TLS certificate chain for remote signer",
                ));
            }
            let certs: Vec<CertificateDer<'static>> = cert_chain_der
                .iter()
                .map(|c| CertificateDer::from(c.clone()))
                .collect();
            let scheme = detect_remote_sign_scheme(&cert_chain_der[0]);
            let signing_key = Arc::new(RemotePoolSigningKey {
                pool: Arc::clone(signer_pool),
                tenant_id: *tenant_id,
                hostname: hostname.clone(),
                cert_id: *cert_id,
                scheme,
                timeout: remote_sign_timeout,
            });
            Ok((
                Arc::new(CertifiedKey::new(certs, signing_key)),
                Some(*cert_id),
            ))
        }
    }
}

fn load_private_key_der(
    provider: &rustls::crypto::CryptoProvider,
    der: &[u8],
) -> io::Result<PrivateKeyDer<'static>> {
    let pkcs8 = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der.to_vec()));
    if provider
        .key_provider
        .load_private_key(pkcs8.clone_key())
        .is_ok()
    {
        return Ok(pkcs8);
    }
    let sec1 = PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der.to_vec()));
    if provider
        .key_provider
        .load_private_key(sec1.clone_key())
        .is_ok()
    {
        return Ok(sec1);
    }
    let pkcs1 = PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der.to_vec()));
    if provider
        .key_provider
        .load_private_key(pkcs1.clone_key())
        .is_ok()
    {
        return Ok(pkcs1);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsupported or invalid DER private key (expected PKCS#8, SEC1, or PKCS#1)",
    ))
}

/// Inspect leaf X.509 DER bytes to identify the P-256, P-384 or Ed25519 remote signing scheme.
pub(super) fn detect_remote_sign_scheme(leaf_cert_der: &[u8]) -> RemoteSignScheme {
    // prime256v1 OID (1.2.840.10045.3.1.7): 06 08 2a 86 48 ce 3d 03 01 07
    const OID_P256: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    // secp384r1 OID (1.3.132.0.34): 06 05 2b 81 04 00 22
    const OID_P384: &[u8] = &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22];
    // id-Ed25519 OID (1.3.101.112): 06 03 2b 65 70
    const OID_ED25519: &[u8] = &[0x06, 0x03, 0x2b, 0x65, 0x70];

    if leaf_cert_der.windows(OID_P256.len()).any(|w| w == OID_P256) {
        RemoteSignScheme::EcdsaP256Sha256
    } else if leaf_cert_der.windows(OID_P384.len()).any(|w| w == OID_P384) {
        RemoteSignScheme::EcdsaP384Sha384
    } else if leaf_cert_der
        .windows(OID_ED25519.len())
        .any(|w| w == OID_ED25519)
    {
        RemoteSignScheme::Ed25519
    } else {
        RemoteSignScheme::EcdsaP256Sha256
    }
}

struct StoredDomainCert {
    cert_id: Option<u64>,
    certified_key: Arc<CertifiedKey>,
}

pub(super) struct ServiceCertResolver {
    provider: Arc<rustls::crypto::CryptoProvider>,
    remote_sign_timeout: Duration,
    service_id: String,
    tenant_id: ProjectId,
    service_domain: Option<String>,
    service_hosts: Option<Arc<dyn IngressDirectory>>,
    default_cert: Arc<CertifiedKey>,
    custom_certs: RwLock<HashMap<String, StoredDomainCert>>,
}

impl fmt::Debug for ServiceCertResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let custom_count = self.custom_certs.read().unwrap().len();
        f.debug_struct("ServiceCertResolver")
            .field("service_id", &self.service_id)
            .field("service_domain", &self.service_domain)
            .field("has_service_hosts", &self.service_hosts.is_some())
            .field("custom_cert_count", &custom_count)
            .finish()
    }
}

impl ServiceCertResolver {
    pub(super) fn upsert_custom_cert(
        &self,
        hostname: &str,
        key_source: &TlsKeySource,
    ) -> io::Result<()> {
        let norm_host = normalize_dns_hostname(hostname).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid custom domain `{hostname}`: {e}"),
            )
        })?;
        let (certified_key, cert_id) =
            build_certified_key(self.provider.as_ref(), key_source, self.remote_sign_timeout)?;
        self.custom_certs.write().unwrap().insert(
            norm_host,
            StoredDomainCert {
                cert_id,
                certified_key,
            },
        );
        Ok(())
    }

    pub(super) fn remove_custom_cert(&self, hostname: &str) -> bool {
        let Ok(norm_host) = normalize_dns_hostname(hostname) else {
            return false;
        };
        self.custom_certs
            .write()
            .unwrap()
            .remove(&norm_host)
            .is_some()
    }
}

impl ResolvesServerCert for ServiceCertResolver {
    fn resolve(&self, client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // 1. Directory-backed mode (Issue #210): fail closed on missing SNI and on unknown,
        //    unverified, revoked or foreign hosts.
        if let Some(ref hosts) = self.service_hosts {
            let norm_sni = normalize_dns_hostname(client_hello.server_name()?).ok()?;
            let resolved =
                resolve_service_host(hosts.as_ref(), &self.service_id, self.tenant_id, &norm_sni)
                    .ok()?;
            if !resolved.is_custom_domain {
                if let Some(ref svc_domain) = self.service_domain
                    && !matches_wildcard_service_domain(&norm_sni, svc_domain)
                {
                    return None;
                }
                return Some(Arc::clone(&self.default_cert));
            }
            // A custom domain serves its own cert, never the wildcard.
            let guard = self.custom_certs.read().unwrap();
            let stored = guard.get(&norm_sni)?;
            if let (Some(stored_id), Some(expected_id)) = (stored.cert_id, resolved.cert_id)
                && stored_id != expected_id
            {
                return None;
            }
            return Some(Arc::clone(&stored.certified_key));
        }

        // 2. Multi-certificate SNI mode without a directory (wildcard domain + custom certs).
        let custom_guard = self.custom_certs.read().unwrap();
        let has_custom = !custom_guard.is_empty();
        if self.service_domain.is_some() || has_custom {
            let sni = client_hello.server_name()?;
            let norm_sni = normalize_dns_hostname(sni).ok()?;
            if let Some(stored) = custom_guard.get(&norm_sni) {
                return Some(Arc::clone(&stored.certified_key));
            }
            drop(custom_guard);
            if let Some(ref svc_domain) = self.service_domain
                && matches_wildcard_service_domain(&norm_sni, svc_domain)
            {
                return Some(Arc::clone(&self.default_cert));
            }
            return None;
        }
        drop(custom_guard);

        // Fail closed when neither a directory, service_domain, nor custom cert is configured.
        None
    }
}

struct RemotePoolSigningKey {
    pool: Arc<AsyncRemoteSignerPool>,
    tenant_id: ProjectId,
    hostname: String,
    cert_id: u64,
    scheme: RemoteSignScheme,
    timeout: Duration,
}

impl fmt::Debug for RemotePoolSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemotePoolSigningKey")
            .field("tenant_id", &self.tenant_id)
            .field("hostname", &self.hostname)
            .field("cert_id", &self.cert_id)
            .field("scheme", &self.scheme)
            .finish()
    }
}

impl SigningKey for RemotePoolSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let rustls_scheme = rustls_sign_scheme(self.scheme);
        if offered.contains(&rustls_scheme) {
            Some(Box::new(RemotePoolSigner {
                pool: Arc::clone(&self.pool),
                tenant_id: self.tenant_id,
                hostname: self.hostname.clone(),
                cert_id: self.cert_id,
                scheme: self.scheme,
                rustls_scheme,
                timeout: self.timeout,
            }))
        } else {
            None
        }
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        match self.scheme {
            RemoteSignScheme::EcdsaP256Sha256 | RemoteSignScheme::EcdsaP384Sha384 => {
                SignatureAlgorithm::ECDSA
            }
            RemoteSignScheme::Ed25519 => SignatureAlgorithm::ED25519,
        }
    }
}

pub(super) fn rustls_sign_scheme(scheme: RemoteSignScheme) -> SignatureScheme {
    match scheme {
        RemoteSignScheme::EcdsaP256Sha256 => SignatureScheme::ECDSA_NISTP256_SHA256,
        RemoteSignScheme::EcdsaP384Sha384 => SignatureScheme::ECDSA_NISTP384_SHA384,
        RemoteSignScheme::Ed25519 => SignatureScheme::ED25519,
    }
}

struct RemotePoolSigner {
    pool: Arc<AsyncRemoteSignerPool>,
    tenant_id: ProjectId,
    hostname: String,
    cert_id: u64,
    scheme: RemoteSignScheme,
    rustls_scheme: SignatureScheme,
    timeout: Duration,
}

impl fmt::Debug for RemotePoolSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemotePoolSigner")
            .field("tenant_id", &self.tenant_id)
            .field("hostname", &self.hostname)
            .field("cert_id", &self.cert_id)
            .field("scheme", &self.scheme)
            .finish()
    }
}

impl Signer for RemotePoolSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let ticket = self
            .pool
            .submit(SignRequest {
                hostname: self.hostname.clone(),
                tenant_id: self.tenant_id,
                cert_id: self.cert_id,
                scheme: self.scheme,
                payload: message.to_vec(),
            })
            .map_err(|e| rustls::Error::General(format!("remote signer submit: {e}")))?;

        let wait_result = match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| ticket.recv_timeout(self.timeout))
            }
            _ => ticket.recv_timeout(self.timeout),
        };
        wait_result.map_err(|e| rustls::Error::General(format!("remote signer await: {e}")))
    }

    fn scheme(&self) -> SignatureScheme {
        self.rustls_scheme
    }
}

// ===========================================================================
// 4. Async PROXY Protocol v2 Reader
// ===========================================================================

pub(super) async fn read_proxy_v2_async(stream: &mut TcpStream) -> io::Result<ProxyV2Header> {
    let mut fixed = [0u8; 16];
    stream.read_exact(&mut fixed).await?;
    if fixed[0..12] != PROXY_V2_SIGNATURE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PROXY v2 signature",
        ));
    }
    let payload_len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
    if payload_len > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PROXY v2 header exceeds 4096-byte limit",
        ));
    }
    let mut full = Vec::with_capacity(16 + payload_len);
    full.extend_from_slice(&fixed);
    if payload_len > 0 {
        let mut payload = vec![0u8; payload_len];
        stream.read_exact(&mut payload).await?;
        full.extend_from_slice(&payload);
    }
    ProxyV2Header::decode(&full)
        .map(|(hdr, _)| hdr)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("PROXY v2: {e:?}")))
}
