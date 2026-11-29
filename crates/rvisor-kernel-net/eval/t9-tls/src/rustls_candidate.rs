#![forbid(unsafe_code)]

//! Option A1: `rustls 0.23` TLS 1.3 server handshake + remote `WorkerRemoteSigner` +
//! `dangerous_extract_secrets()` / `dangerous_into_kernel_connection()`.
//!
//! Empirically verifies:
//! 1. Custom `rustls::sign::SigningKey` + `rustls::sign::Signer` delegating `CertificateVerify`
//!    strictly across the warden -> worker boundary (Ed25519 and ECDSA P-256).
//! 2. `ServerConfig` with TLS 1.3 only, `send_tls13_tickets = 0`, `enable_secret_extraction = true`.
//! 3. Exact behavior of `ServerConnection::dangerous_extract_secrets()` and
//!    `UnbufferedServerConnection::dangerous_into_kernel_connection()` including:
//!    - Buffered post-handshake plaintext & trailing partial ciphertext records.
//!    - `ConnectionTrafficSecrets` exposing ONLY derived `(key, iv)`, NOT the HKDF
//!      application traffic secrets needed for RFC 8446 §4.6.3 `KeyUpdate`.
//!    - Optional `KeyLog` capture harness to evaluate the `KeyLog` workaround and expose
//!      its pitfalls (e.g., stale gen-0 secret when a client pipelines `KeyUpdate` after `Finished`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use rustls::crypto::CryptoProvider;
use rustls::server::{ServerConfig, ServerConnection, UnbufferedServerConnection};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::unbuffered::{ConnectionState, EncodeError};
use rustls::{
    ClientConfig, ClientConnection, ConnectionTrafficSecrets, ExtractedSecrets, KeyLog,
    RootCertStore, SignatureAlgorithm, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName};

use crate::crypto_backend::{AeadBackend, SecretBuf, Tls13CipherSuite};
use crate::record_layer::{SerializableTls13State, Tls13RecordLayer};
use crate::worker_signer::RemoteSignerClient;

/// Which `rustls` crypto provider to use for Option A1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RustlsProvider {
    AwsLcRs,
    Ring,
}

impl RustlsProvider {
    pub fn into_provider(self) -> Arc<CryptoProvider> {
        match self {
            Self::AwsLcRs => Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
            Self::Ring => Arc::new(rustls::crypto::ring::default_provider()),
        }
    }

    pub fn aead_backend(self) -> AeadBackend {
        match self {
            Self::AwsLcRs => AeadBackend::AwsLcRs,
            Self::Ring => AeadBackend::Ring,
        }
    }
}

/// Custom `rustls::sign::SigningKey` on the warden side: holds ZERO private key material
/// and forwards `CertificateVerify` signing exclusively to `RemoteSignerClient`.
#[derive(Debug)]
pub struct WardenRemoteSigningKey {
    client: Arc<dyn RemoteSignerClient>,
}

impl WardenRemoteSigningKey {
    pub fn new(client: Arc<dyn RemoteSignerClient>) -> Self {
        Self { client }
    }
}

impl SigningKey for WardenRemoteSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let desired = self.client.scheme().to_rustls();
        if offered.contains(&desired) {
            Some(Box::new(WardenRemoteSigner {
                client: Arc::clone(&self.client),
            }))
        } else {
            None
        }
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        self.client.scheme().rustls_algorithm()
    }
}

#[derive(Debug)]
struct WardenRemoteSigner {
    client: Arc<dyn RemoteSignerClient>,
}

impl Signer for WardenRemoteSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        self.client
            .sign_certificate_verify(message)
            .map_err(|e| rustls::Error::General(format!("remote worker sign failed: {e}")))
    }

    fn scheme(&self) -> SignatureScheme {
        self.client.scheme().to_rustls()
    }
}

type KeyLogEntry = (Option<SecretBuf>, Option<SecretBuf>);

/// Captures `CLIENT_TRAFFIC_SECRET_0` and `SERVER_TRAFFIC_SECRET_0` via `rustls::KeyLog`
/// to empirically evaluate the `KeyLog` workaround for `KeyUpdate` after extraction.
#[derive(Debug, Default)]
pub struct CapturingKeyLog {
    entries: Mutex<HashMap<[u8; 32], KeyLogEntry>>,
}

impl CapturingKeyLog {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Takes the captured `(client_app_traffic_secret_0, server_app_traffic_secret_0)` for `client_random`.
    pub fn take_traffic_secrets(&self, client_random: &[u8; 32]) -> Option<(SecretBuf, SecretBuf)> {
        let mut map = self.entries.lock().unwrap();
        let (c, s) = map.remove(client_random)?;
        Some((c?, s?))
    }

    /// Returns the single captured entry when only one handshake has run against this config.
    pub fn take_only_traffic_secrets(&self) -> Option<([u8; 32], SecretBuf, SecretBuf)> {
        let mut map = self.entries.lock().unwrap();
        if map.len() != 1 {
            return None;
        }
        let (&cr, _) = map.iter().next()?;
        let (c, s) = map.remove(&cr)?;
        Some((cr, c?, s?))
    }
}

impl KeyLog for CapturingKeyLog {
    fn log(&self, label: &str, client_random: &[u8], secret: &[u8]) {
        if client_random.len() != 32 {
            return;
        }
        let cr: [u8; 32] = client_random.try_into().unwrap();
        let mut map = self.entries.lock().unwrap();
        let entry = map.entry(cr).or_insert((None, None));
        match label {
            "CLIENT_TRAFFIC_SECRET_0" => entry.0 = Some(SecretBuf::from_slice(secret)),
            "SERVER_TRAFFIC_SECRET_0" => entry.1 = Some(SecretBuf::from_slice(secret)),
            _ => {}
        }
    }

    fn will_log(&self, label: &str) -> bool {
        matches!(label, "CLIENT_TRAFFIC_SECRET_0" | "SERVER_TRAFFIC_SECRET_0")
    }
}

/// Builds a `rustls::ServerConfig` matching Package T9 requirements:
/// - TLS 1.3 ONLY (`&[&rustls::version::TLS13]`)
/// - `send_tls13_tickets = 0` (Hazard D11.2)
/// - `enable_secret_extraction = true`
/// - Custom remote `SigningKey` backed by `WorkerRemoteSigner`
pub fn build_rustls_server_config(
    provider: RustlsProvider,
    cert_chain: Vec<CertificateDer<'static>>,
    remote_signer: Arc<dyn RemoteSignerClient>,
    key_log: Option<Arc<dyn KeyLog>>,
) -> Arc<ServerConfig> {
    let certified_key = CertifiedKey::new(
        cert_chain,
        Arc::new(WardenRemoteSigningKey::new(remote_signer)),
    );
    let resolver = Arc::new(rustls::sign::SingleCertAndKey::from(certified_key));
    let mut cfg = ServerConfig::builder_with_provider(provider.into_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 protocol version")
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    cfg.send_tls13_tickets = 0;
    cfg.enable_secret_extraction = true;
    if let Some(kl) = key_log {
        cfg.key_log = kl;
    }
    Arc::new(cfg)
}

/// Builds a real `rustls::ClientConfig` trusting `root_cert_der`, restricted to TLS 1.3
/// (optionally pinning a specific cipher suite for tests/benchmarks).
pub fn build_rustls_client_config(
    provider: RustlsProvider,
    root_cert_der: CertificateDer<'static>,
    only_suite: Option<Tls13CipherSuite>,
) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(root_cert_der).expect("add test root cert");

    let mut crypto = (*provider.into_provider()).clone();
    if let Some(suite) = only_suite {
        let target_id = suite.wire_id();
        crypto
            .cipher_suites
            .retain(|cs| u16::from(cs.suite()) == target_id);
    }

    let cfg = ClientConfig::builder_with_provider(Arc::new(crypto))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 client version")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(cfg)
}

/// Converts `rustls::ExtractedSecrets` into `SerializableTls13State`.
///
/// NOTE: `ExtractedSecrets` ONLY provides derived `(key, iv)` via `ConnectionTrafficSecrets`,
/// NOT `client_app_traffic_secret` / `server_app_traffic_secret`. Therefore the resulting state
/// has `has_traffic_secrets = false` and CANNOT process RFC 8446 §4.6.3 `KeyUpdate`.
pub fn extracted_secrets_to_state(extracted: &ExtractedSecrets) -> SerializableTls13State {
    let (write_seq, tx) = &extracted.tx;
    let (read_seq, rx) = &extracted.rx;

    match (rx, tx) {
        (
            ConnectionTrafficSecrets::Aes128Gcm {
                key: rx_k,
                iv: rx_iv,
            },
            ConnectionTrafficSecrets::Aes128Gcm {
                key: tx_k,
                iv: tx_iv,
            },
        ) => SerializableTls13State::from_raw_keys_only(
            Tls13CipherSuite::Aes128GcmSha256,
            rx_k.as_ref(),
            rx_iv.as_ref().try_into().unwrap(),
            *read_seq,
            tx_k.as_ref(),
            tx_iv.as_ref().try_into().unwrap(),
            *write_seq,
        ),
        (
            ConnectionTrafficSecrets::Aes256Gcm {
                key: rx_k,
                iv: rx_iv,
            },
            ConnectionTrafficSecrets::Aes256Gcm {
                key: tx_k,
                iv: tx_iv,
            },
        ) => SerializableTls13State::from_raw_keys_only(
            Tls13CipherSuite::Aes256GcmSha384,
            rx_k.as_ref(),
            rx_iv.as_ref().try_into().unwrap(),
            *read_seq,
            tx_k.as_ref(),
            tx_iv.as_ref().try_into().unwrap(),
            *write_seq,
        ),
        (
            ConnectionTrafficSecrets::Chacha20Poly1305 {
                key: rx_k,
                iv: rx_iv,
            },
            ConnectionTrafficSecrets::Chacha20Poly1305 {
                key: tx_k,
                iv: tx_iv,
            },
        ) => SerializableTls13State::from_raw_keys_only(
            Tls13CipherSuite::ChaCha20Poly1305Sha256,
            rx_k.as_ref(),
            rx_iv.as_ref().try_into().unwrap(),
            *read_seq,
            tx_k.as_ref(),
            tx_iv.as_ref().try_into().unwrap(),
            *write_seq,
        ),
        _ => panic!("mismatched RX/TX ConnectionTrafficSecrets variants"),
    }
}

/// Result of completing an unbuffered `rustls` server handshake and transitioning to our
/// serializable record layer.
pub struct RustlsUnbufferedHandshakeOutput {
    pub record_layer: Tls13RecordLayer,
    /// Any plaintext already decrypted by `rustls` during the `Finished` flight (pipelined AppData).
    pub early_plaintext: Vec<u8>,
    /// Any leftover unparsed ciphertext bytes left in the caller's `incoming_tls` buffer
    /// (e.g. a partial TLS record trailing after `Finished`!).
    pub leftover_ciphertext: Vec<u8>,
    pub negotiated_suite: Tls13CipherSuite,
    pub extracted_rx_seq: u64,
    pub extracted_tx_seq: u64,
}

/// Runs a complete in-memory TLS 1.3 handshake between a `rustls::ClientConnection` and a
/// buffered `rustls::ServerConnection`, extracts secrets via `dangerous_extract_secrets()`,
/// and returns `(ClientConnection, Tls13RecordLayer, pre_extract_plaintext)`.
pub fn handshake_rustls_buffered_in_memory(
    server_cfg: Arc<ServerConfig>,
    client_cfg: Arc<ClientConfig>,
    server_name: &str,
    aead_backend: AeadBackend,
) -> Result<(ClientConnection, Tls13RecordLayer, Vec<u8>), rustls::Error> {
    let sni = ServerName::try_from(server_name.to_owned()).expect("valid server name");
    let mut client = ClientConnection::new(client_cfg, sni)?;
    let mut server = ServerConnection::new(server_cfg)?;

    let mut c2s = Vec::new();
    let mut s2c = Vec::new();

    while client.is_handshaking() || server.is_handshaking() {
        while client.wants_write() {
            client.write_tls(&mut c2s).unwrap();
        }
        if !c2s.is_empty() {
            let mut slice: &[u8] = &c2s;
            server.read_tls(&mut slice).unwrap();
            let consumed = c2s.len() - slice.len();
            c2s.drain(..consumed);
            server.process_new_packets()?;
        }

        while server.wants_write() {
            server.write_tls(&mut s2c).unwrap();
        }
        if !s2c.is_empty() {
            let mut slice: &[u8] = &s2c;
            client.read_tls(&mut slice).unwrap();
            let consumed = s2c.len() - slice.len();
            s2c.drain(..consumed);
            client.process_new_packets()?;
        }
    }

    // Drain any buffered server->client TLS records (must be empty before extraction).
    while server.wants_write() {
        server.write_tls(&mut s2c).unwrap();
    }
    if !s2c.is_empty() {
        let mut slice: &[u8] = &s2c;
        client.read_tls(&mut slice).unwrap();
        client.process_new_packets()?;
    }

    // Drain any already-decrypted plaintext buffered in server.reader() before extraction.
    let mut pre_plaintext = Vec::new();
    let _ = server.reader().read_to_end(&mut pre_plaintext);

    let extracted = server.dangerous_extract_secrets()?;
    let state = extracted_secrets_to_state(&extracted);
    let record_layer =
        Tls13RecordLayer::from_state(state, aead_backend).expect("build record layer");
    Ok((client, record_layer, pre_plaintext))
}

/// Drives an `UnbufferedServerConnection` against `incoming_tls` and `outgoing_tls` until
/// `WriteTraffic` is reached, draining any pipelined `ReadTraffic` and preserving exact
/// `leftover_ciphertext`, then transitions via `dangerous_into_kernel_connection()`.
pub fn drive_unbuffered_rustls_to_record_layer(
    server: &mut UnbufferedServerConnection,
    incoming_tls: &mut Vec<u8>,
    outgoing_tls: &mut Vec<u8>,
    early_plaintext: &mut Vec<u8>,
) -> Result<bool, rustls::Error> {
    loop {
        let status = server.process_tls_records(incoming_tls);
        let discard = status.discard;
        let state = match status.state {
            Ok(s) => s,
            Err(e) => {
                incoming_tls.drain(..discard);
                return Err(e);
            }
        };

        let mut done_handshake = false;
        let mut need_more_input = false;
        match state {
            ConnectionState::EncodeTlsData(mut encoder) => {
                let mut buf = vec![0u8; 4096];
                loop {
                    match encoder.encode(&mut buf) {
                        Ok(n) => {
                            outgoing_tls.extend_from_slice(&buf[..n]);
                            break;
                        }
                        Err(EncodeError::InsufficientSize(is)) => {
                            buf.resize(is.required_size, 0);
                        }
                        Err(EncodeError::AlreadyEncoded) => break,
                    }
                }
            }
            ConnectionState::TransmitTlsData(trans) => {
                trans.done();
            }
            ConnectionState::ReadTraffic(mut reader) => {
                while let Some(rec) = reader.next_record() {
                    let rec = rec?;
                    early_plaintext.extend_from_slice(rec.payload);
                }
            }
            ConnectionState::BlockedHandshake => {
                need_more_input = true;
            }
            ConnectionState::WriteTraffic(_) => {
                done_handshake = true;
            }
            ConnectionState::PeerClosed | ConnectionState::Closed => {
                need_more_input = true;
            }
            _ => {
                need_more_input = true;
            }
        }
        incoming_tls.drain(..discard);

        if done_handshake {
            return Ok(true);
        }
        if need_more_input {
            return Ok(false);
        }
    }
}

/// Extracts secrets from a completed `UnbufferedServerConnection` using
/// `dangerous_into_kernel_connection()`, converts into our `Tls13RecordLayer`, and attaches
/// any untouched `leftover_ciphertext` from the caller's `incoming_tls` buffer.
pub fn extract_unbuffered_rustls(
    server: UnbufferedServerConnection,
    early_plaintext: Vec<u8>,
    leftover_ciphertext: Vec<u8>,
    aead_backend: AeadBackend,
) -> Result<RustlsUnbufferedHandshakeOutput, rustls::Error> {
    let (extracted, kernel_conn) = server.dangerous_into_kernel_connection()?;
    let suite_id = u16::from(kernel_conn.negotiated_cipher_suite().suite());
    let negotiated_suite =
        Tls13CipherSuite::from_wire_id(suite_id).expect("supported TLS 1.3 suite");
    let extracted_rx_seq = extracted.rx.0;
    let extracted_tx_seq = extracted.tx.0;
    let state = extracted_secrets_to_state(&extracted);
    let mut record_layer =
        Tls13RecordLayer::from_state(state, aead_backend).expect("build record layer");
    if !leftover_ciphertext.is_empty() {
        record_layer.push_rx_ciphertext(&leftover_ciphertext);
    }
    Ok(RustlsUnbufferedHandshakeOutput {
        record_layer,
        early_plaintext,
        leftover_ciphertext,
        negotiated_suite,
        extracted_rx_seq,
        extracted_tx_seq,
    })
}

/// Helper: writes plaintext into a `rustls::ClientConnection` and returns wire TLS records.
pub fn client_encrypt(client: &mut ClientConnection, plaintext: &[u8]) -> Vec<u8> {
    client.writer().write_all(plaintext).unwrap();
    let mut wire = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut wire).unwrap();
    }
    wire
}

/// Helper: feeds wire TLS records into a `rustls::ClientConnection` and reads decrypted plaintext.
pub fn client_decrypt(
    client: &mut ClientConnection,
    wire: &[u8],
) -> Result<Vec<u8>, rustls::Error> {
    let mut slice = wire;
    while !slice.is_empty() {
        client.read_tls(&mut slice).unwrap();
        client.process_new_packets()?;
    }
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match client.reader().read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("unexpected client read error: {e}"),
        }
    }
    Ok(out)
}
