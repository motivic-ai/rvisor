//! Ephemeral TLS 1.3 certificate material, local `rustls` configs, and a real loopback
//! TCP remote-signing service (`RemoteSignerServer` + `RemoteSigningKey`) measuring
//! the exact handshake cost of keeping certificate private keys off the shared proxy.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use rcgen::{CertifiedKey, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::client::ClientConfig;
use rustls::server::ResolvesServerCert;
use rustls::sign::{CertifiedKey as RustlsCertifiedKey, Signer, SigningKey};
use rustls::{RootCertStore, ServerConfig, SignatureAlgorithm, SignatureScheme};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};

/// Default service hostname used across all benchmark candidates.
pub const BENCH_SNI_HOST: &str = "svc.apps.rvisor.test";

/// Ephemeral TLS certificate bundle shared across every candidate in the same run.
#[derive(Clone)]
pub struct TlsMaterial {
    pub cert_der: CertificateDer<'static>,
    pub key_pkcs8_der: Vec<u8>,
    pub combined_pem: String,
    pub server_name: ServerName<'static>,
}

impl TlsMaterial {
    /// Generate a fresh ECDSA P-256 certificate for `BENCH_SNI_HOST` and `*.apps.rvisor.test`.
    pub fn generate() -> Self {
        let mut params = rcgen::CertificateParams::new(vec![
            BENCH_SNI_HOST.to_owned(),
            "*.apps.rvisor.test".to_owned(),
            "localhost".to_owned(),
        ])
        .expect("rcgen params");
        params.distinguished_name = rcgen::DistinguishedName::new();
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("rcgen P-256 key");
        let cert = params.self_signed(&key_pair).expect("rcgen self_signed");
        let ck = CertifiedKey { cert, key_pair };
        let cert_der = ck.cert.der().clone();
        let key_pkcs8_der = ck.key_pair.serialize_der();
        let combined_pem = format!("{}\n{}\n", ck.cert.pem(), ck.key_pair.serialize_pem());
        let server_name = ServerName::try_from(BENCH_SNI_HOST.to_owned()).expect("valid SNI");
        Self {
            cert_der,
            key_pkcs8_der,
            combined_pem,
            server_name,
        }
    }

    /// Build a TLS 1.3-only `ClientConfig` negotiating ALPN `h2`.
    pub fn client_config_h2(&self) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots
            .add(self.cert_der.clone())
            .expect("add ephemeral root cert");
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg.resumption = rustls::client::Resumption::disabled();
        Arc::new(cfg)
    }

    /// Build a TLS 1.3-only `ServerConfig` with local in-process private key and ALPN `h2`.
    pub fn server_config_local_h2(&self) -> Arc<ServerConfig> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_der.clone()));
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(vec![self.cert_der.clone()], key)
            .expect("server cert");
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg.send_tls13_tickets = 0;
        Arc::new(cfg)
    }

    /// Build a TLS 1.3-only `ServerConfig` delegating every `CertificateVerify` signature
    /// over a real loopback TCP RPC channel to `RemoteSignerServer`.
    pub fn server_config_remote_signer_h2(&self, signer_addr: SocketAddr) -> Arc<ServerConfig> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let remote_key = Arc::new(RemoteSigningKey::new(signer_addr, 16));
        let certified = Arc::new(RustlsCertifiedKey::new(
            vec![self.cert_der.clone()],
            remote_key,
        ));
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(StaticCertResolver(certified)));
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg.send_tls13_tickets = 0;
        Arc::new(cfg)
    }
}

#[derive(Debug)]
struct StaticCertResolver(Arc<RustlsCertifiedKey>);

impl ResolvesServerCert for StaticCertResolver {
    fn resolve(
        &self,
        _client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<RustlsCertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}

/// Out-of-band remote signing server over loopback TCP (`127.0.0.1:0`), holding the
/// tenant's private key off the shared proxy process (analogous to worker/control-plane signing).
///
/// Wire protocol per RPC over a persistent TCP stream:
///   Request:  `[len: u32 BE][message bytes]`
///   Response: `[len: u32 BE][ASN.1 DER ECDSA-P256-SHA256 signature bytes]`
pub struct RemoteSignerServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    sign_count: Arc<AtomicU64>,
    accept_thread: Option<JoinHandle<()>>,
}

impl RemoteSignerServer {
    pub fn start(key_pkcs8_der: &[u8]) -> io::Result<Self> {
        let key_pair = Arc::new(
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key_pkcs8_der)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid P-256 pkcs8"))?,
        );
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let sign_count = Arc::new(AtomicU64::new(0));
        let stop_bg = Arc::clone(&stop);
        let count_bg = Arc::clone(&sign_count);

        let accept_thread = thread::Builder::new()
            .name("bench-remote-signer".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nodelay(true);
                            let kp = Arc::clone(&key_pair);
                            let cnt = Arc::clone(&count_bg);
                            let stop_c = Arc::clone(&stop_bg);
                            let _ = thread::Builder::new()
                                .name("bench-remote-signer-conn".into())
                                .spawn(move || {
                                    let rng = SystemRandom::new();
                                    let mut len_buf = [0u8; 4];
                                    while !stop_c.load(Ordering::Acquire) {
                                        if stream.read_exact(&mut len_buf).is_err() {
                                            break;
                                        }
                                        let msg_len = u32::from_be_bytes(len_buf) as usize;
                                        if msg_len == 0 || msg_len > 65_536 {
                                            break;
                                        }
                                        let mut msg = vec![0u8; msg_len];
                                        if stream.read_exact(&mut msg).is_err() {
                                            break;
                                        }
                                        let Ok(sig) = kp.sign(&rng, &msg) else {
                                            break;
                                        };
                                        let sig_bytes = sig.as_ref();
                                        let resp_len = (sig_bytes.len() as u32).to_be_bytes();
                                        if stream.write_all(&resp_len).is_err()
                                            || stream.write_all(sig_bytes).is_err()
                                        {
                                            break;
                                        }
                                        cnt.fetch_add(1, Ordering::Relaxed);
                                    }
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            addr,
            stop,
            sign_count,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn sign_count(&self) -> u64 {
        self.sign_count.load(Ordering::Relaxed)
    }
}

impl Drop for RemoteSignerServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

/// Pool of persistent TCP connections to [`RemoteSignerServer`] implementing `rustls::sign::SigningKey`.
#[derive(Debug)]
struct RemoteSigningKey {
    addr: SocketAddr,
    conns: Arc<Mutex<Vec<TcpStream>>>,
}

impl RemoteSigningKey {
    fn new(addr: SocketAddr, initial_pool: usize) -> Self {
        let mut pool = Vec::with_capacity(initial_pool);
        for _ in 0..initial_pool {
            if let Ok(s) = TcpStream::connect(addr) {
                let _ = s.set_nodelay(true);
                pool.push(s);
            }
        }
        Self {
            addr,
            conns: Arc::new(Mutex::new(pool)),
        }
    }

    fn sign_rpc(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let mut stream = {
            let mut guard = self.conns.lock().unwrap();
            guard.pop()
        };
        let mut stream = match stream.take() {
            Some(s) => s,
            None => {
                let s = TcpStream::connect(self.addr)
                    .map_err(|e| rustls::Error::General(format!("remote signer connect: {e}")))?;
                let _ = s.set_nodelay(true);
                s
            }
        };

        let req_len = (message.len() as u32).to_be_bytes();
        if stream.write_all(&req_len).is_err() || stream.write_all(message).is_err() {
            return Err(rustls::Error::General("remote signer write failed".into()));
        }
        let mut resp_len_buf = [0u8; 4];
        if stream.read_exact(&mut resp_len_buf).is_err() {
            return Err(rustls::Error::General(
                "remote signer read len failed".into(),
            ));
        }
        let resp_len = u32::from_be_bytes(resp_len_buf) as usize;
        if resp_len == 0 || resp_len > 4096 {
            return Err(rustls::Error::General(
                "remote signer invalid sig len".into(),
            ));
        }
        let mut sig = vec![0u8; resp_len];
        if stream.read_exact(&mut sig).is_err() {
            return Err(rustls::Error::General(
                "remote signer read sig failed".into(),
            ));
        }

        // Return healthy persistent connection to pool.
        let mut guard = self.conns.lock().unwrap();
        if guard.len() < 64 {
            guard.push(stream);
        }
        Ok(sig)
    }
}

impl SigningKey for RemoteSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        if offered.contains(&SignatureScheme::ECDSA_NISTP256_SHA256) {
            Some(Box::new(RemoteSignerHandle {
                addr: self.addr,
                conns: Arc::clone(&self.conns),
            }))
        } else {
            None
        }
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

#[derive(Debug)]
struct RemoteSignerHandle {
    addr: SocketAddr,
    conns: Arc<Mutex<Vec<TcpStream>>>,
}

impl Signer for RemoteSignerHandle {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let key = RemoteSigningKey {
            addr: self.addr,
            conns: Arc::clone(&self.conns),
        };
        key.sign_rpc(message)
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}
