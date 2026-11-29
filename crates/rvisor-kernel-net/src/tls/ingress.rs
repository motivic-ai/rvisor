//! Streaming HAProxy PROXY protocol v2 parser and per-port warden ingress TLS router.
//!
//! Shared-address edge proxy legs prepend a binary PROXY protocol v2 preamble carrying
//! the real external client address (IPv4 or IPv6, plus optional TLVs). The warden ALWAYS
//! strips this preamble before dispatching the stream:
//! - [`PortTlsPolicy::Terminate`]: terminates TLS 1.3 inside the warden using
//!   [`crate::tls::signer::RemoteSigner`] for the configured [`CertId`], delivering
//!   plaintext to `guest_port` with the real `client_peer_addr`.
//! - [`PortTlsPolicy::Passthrough`]: forwards raw unmodified TLS ciphertext directly to
//!   `guest_port` with the real `client_peer_addr` (never invoking the worker signer).

use core::fmt;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::Arc;

use crate::addr::JobId;
use crate::tls::crypto::Tls13CipherSuite;
use crate::tls::handshake::{Tls13HandshakeError, Tls13ServerConfig, Tls13ServerHandshake};
use crate::tls::record::{DecryptedRecord, RecordLayerError, Tls13RecordLayer};
use crate::tls::signer::{CertId, RemoteSigner, TlsSignatureScheme};

/// Fixed 12-byte HAProxy PROXY protocol v2 signature.
pub const PROXY_V2_SIG: [u8; 12] = [
    0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
];

/// Fixed PROXY v2 header length prior to variable address + TLV payload.
pub const PROXY_V2_FIXED_HEADER_LEN: usize = 16;

/// Defensive upper bound on PROXY v2 variable payload length (addresses + TLVs).
pub const MAX_PROXY_V2_PAYLOAD_LEN: usize = 4096;

/// Decoded HAProxy PROXY protocol v2 TLV entry (`[type: u8][length: u16 BE][value]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyV2Tlv {
    /// TLV type identifier (e.g. `0x01` = `PP2_TYPE_ALPN`, `0x02` = `PP2_TYPE_AUTHORITY`).
    pub kind: u8,
    /// Raw TLV payload bytes.
    pub value: Vec<u8>,
}

/// Decoded PROXY protocol v2 header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyV2Header {
    /// `LOCAL` command (health checks / unproxied local traffic).
    Local {
        /// Optional TLVs carried after the fixed header.
        tlvs: Vec<ProxyV2Tlv>,
    },
    /// `PROXY` command carrying real client (`src`) and target (`dst`) TCP addresses plus TLVs.
    Proxy {
        /// Real external client socket address.
        client_addr: SocketAddr,
        /// Edge / target destination socket address.
        dest_addr: SocketAddr,
        /// Optional parsed TLVs (stripped from the forwarded stream along with the preamble).
        tlvs: Vec<ProxyV2Tlv>,
    },
}

/// Errors emitted while parsing a PROXY protocol v2 header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyV2Error {
    /// Leading bytes do not match [`PROXY_V2_SIG`].
    InvalidSignature,
    /// Protocol version nibble was not `2`.
    UnsupportedVersion(u8),
    /// Command nibble was neither `LOCAL` (`0x0`) nor `PROXY` (`0x1`).
    InvalidCommand(u8),
    /// Address family / transport byte was not TCP-over-IPv4 (`0x11`) or TCP-over-IPv6 (`0x21`).
    UnsupportedFamilyProtocol(u8),
    /// Address block was shorter than required for the declared family.
    InvalidAddressLength { expected_min: usize, actual: usize },
    /// Variable payload exceeded [`MAX_PROXY_V2_PAYLOAD_LEN`].
    PayloadTooLarge(usize),
    /// Trailing TLV framing was truncated or malformed.
    MalformedTlv,
}

impl fmt::Display for ProxyV2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignature => write!(f, "invalid PROXY v2 signature"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported PROXY protocol version {v}"),
            Self::InvalidCommand(c) => write!(f, "invalid PROXY v2 command 0x{c:x}"),
            Self::UnsupportedFamilyProtocol(fp) => {
                write!(f, "unsupported PROXY v2 family/proto 0x{fp:02x}")
            }
            Self::InvalidAddressLength {
                expected_min,
                actual,
            } => write!(
                f,
                "PROXY v2 address payload too short (expected >= {expected_min}, got {actual})"
            ),
            Self::PayloadTooLarge(len) => write!(f, "PROXY v2 payload length {len} exceeds cap"),
            Self::MalformedTlv => write!(f, "malformed PROXY v2 TLV framing"),
        }
    }
}

impl std::error::Error for ProxyV2Error {}

/// Encodes a slice of [`ProxyV2Tlv`] entries into raw PROXY v2 TLV wire bytes.
pub fn encode_proxy_v2_tlvs(tlvs: &[ProxyV2Tlv]) -> Vec<u8> {
    let total: usize = tlvs.iter().map(|t| 3 + t.value.len()).sum();
    let mut out = Vec::with_capacity(total);
    for tlv in tlvs {
        assert!(
            tlv.value.len() <= u16::MAX as usize,
            "PROXY v2 TLV value exceeds u16::MAX"
        );
        out.push(tlv.kind);
        out.extend_from_slice(&(tlv.value.len() as u16).to_be_bytes());
        out.extend_from_slice(&tlv.value);
    }
    out
}

/// Encodes a PROXY v2 `PROXY` header for TCP over IPv4 or IPv6 with optional raw TLV bytes.
///
/// # Panics
/// Panics if `client_addr` and `dest_addr` do not share the same IP address family or if
/// the combined address + TLV payload exceeds `u16::MAX`.
pub fn encode_proxy_v2(client_addr: SocketAddr, dest_addr: SocketAddr, tlvs: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PROXY_V2_FIXED_HEADER_LEN + 36 + tlvs.len());
    out.extend_from_slice(&PROXY_V2_SIG);
    out.push(0x21); // Version 2, PROXY

    match (client_addr.ip(), dest_addr.ip()) {
        (IpAddr::V4(src_ip), IpAddr::V4(dst_ip)) => {
            out.push(0x11); // AF_INET + STREAM
            let payload_len = u16::try_from(12 + tlvs.len()).expect("PROXY v2 payload overflow");
            out.extend_from_slice(&payload_len.to_be_bytes());
            out.extend_from_slice(&src_ip.octets());
            out.extend_from_slice(&dst_ip.octets());
            out.extend_from_slice(&client_addr.port().to_be_bytes());
            out.extend_from_slice(&dest_addr.port().to_be_bytes());
        }
        (IpAddr::V6(src_ip), IpAddr::V6(dst_ip)) => {
            out.push(0x21); // AF_INET6 + STREAM
            let payload_len = u16::try_from(36 + tlvs.len()).expect("PROXY v2 payload overflow");
            out.extend_from_slice(&payload_len.to_be_bytes());
            out.extend_from_slice(&src_ip.octets());
            out.extend_from_slice(&dst_ip.octets());
            out.extend_from_slice(&client_addr.port().to_be_bytes());
            out.extend_from_slice(&dest_addr.port().to_be_bytes());
        }
        _ => panic!("client_addr and dest_addr must share the same IP family"),
    }

    out.extend_from_slice(tlvs);
    out
}

/// Encodes a PROXY v2 `LOCAL` header with zero payload.
pub fn encode_proxy_v2_local() -> Vec<u8> {
    let mut out = Vec::with_capacity(PROXY_V2_FIXED_HEADER_LEN);
    out.extend_from_slice(&PROXY_V2_SIG);
    out.push(0x20); // Version 2, LOCAL
    out.push(0x00); // UNSPEC
    out.extend_from_slice(&0u16.to_be_bytes());
    out
}

fn parse_tlvs(mut slice: &[u8]) -> Result<Vec<ProxyV2Tlv>, ProxyV2Error> {
    let mut tlvs = Vec::new();
    while !slice.is_empty() {
        if slice.len() < 3 {
            return Err(ProxyV2Error::MalformedTlv);
        }
        let kind = slice[0];
        let len = u16::from_be_bytes([slice[1], slice[2]]) as usize;
        slice = &slice[3..];
        if slice.len() < len {
            return Err(ProxyV2Error::MalformedTlv);
        }
        tlvs.push(ProxyV2Tlv {
            kind,
            value: slice[..len].to_vec(),
        });
        slice = &slice[len..];
    }
    Ok(tlvs)
}

/// Streaming parser for HAProxy PROXY protocol v2 headers.
///
/// Returns:
/// - `Ok(None)` when more bytes are required before the full header + TLVs are buffered.
/// - `Ok(Some((header, consumed_bytes)))` once complete; callers MUST strip `consumed_bytes`
///   from the front of the stream before handing the remainder to TLS or the guest socket.
/// - `Err(err)` immediately on signature mismatch or malformed framing.
pub fn parse_proxy_v2(buf: &[u8]) -> Result<Option<(ProxyV2Header, usize)>, ProxyV2Error> {
    let sig_check_len = buf.len().min(PROXY_V2_SIG.len());
    if buf[..sig_check_len] != PROXY_V2_SIG[..sig_check_len] {
        return Err(ProxyV2Error::InvalidSignature);
    }
    if buf.len() < PROXY_V2_FIXED_HEADER_LEN {
        return Ok(None);
    }

    let ver_cmd = buf[12];
    let version = ver_cmd >> 4;
    if version != 2 {
        return Err(ProxyV2Error::UnsupportedVersion(version));
    }
    let command = ver_cmd & 0x0f;
    let fam_proto = buf[13];
    let payload_len = u16::from_be_bytes([buf[14], buf[15]]) as usize;
    if payload_len > MAX_PROXY_V2_PAYLOAD_LEN {
        return Err(ProxyV2Error::PayloadTooLarge(payload_len));
    }
    let total_len = PROXY_V2_FIXED_HEADER_LEN + payload_len;

    if buf.len() < total_len {
        return Ok(None);
    }

    let payload = &buf[PROXY_V2_FIXED_HEADER_LEN..total_len];
    match command {
        0x00 => {
            let tlvs = parse_tlvs(payload)?;
            Ok(Some((ProxyV2Header::Local { tlvs }, total_len)))
        }
        0x01 => match fam_proto {
            // TCP over IPv4
            0x11 => {
                if payload.len() < 12 {
                    return Err(ProxyV2Error::InvalidAddressLength {
                        expected_min: 12,
                        actual: payload.len(),
                    });
                }
                let src_ip = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
                let dst_ip = Ipv4Addr::new(payload[4], payload[5], payload[6], payload[7]);
                let src_port = u16::from_be_bytes([payload[8], payload[9]]);
                let dst_port = u16::from_be_bytes([payload[10], payload[11]]);
                let tlvs = parse_tlvs(&payload[12..])?;
                Ok(Some((
                    ProxyV2Header::Proxy {
                        client_addr: SocketAddr::new(IpAddr::V4(src_ip), src_port),
                        dest_addr: SocketAddr::new(IpAddr::V4(dst_ip), dst_port),
                        tlvs,
                    },
                    total_len,
                )))
            }
            // TCP over IPv6
            0x21 => {
                if payload.len() < 36 {
                    return Err(ProxyV2Error::InvalidAddressLength {
                        expected_min: 36,
                        actual: payload.len(),
                    });
                }
                let src_octets: [u8; 16] = payload[0..16].try_into().unwrap();
                let dst_octets: [u8; 16] = payload[16..32].try_into().unwrap();
                let src_port = u16::from_be_bytes([payload[32], payload[33]]);
                let dst_port = u16::from_be_bytes([payload[34], payload[35]]);
                let tlvs = parse_tlvs(&payload[36..])?;
                Ok(Some((
                    ProxyV2Header::Proxy {
                        client_addr: SocketAddr::new(
                            IpAddr::V6(Ipv6Addr::from(src_octets)),
                            src_port,
                        ),
                        dest_addr: SocketAddr::new(
                            IpAddr::V6(Ipv6Addr::from(dst_octets)),
                            dst_port,
                        ),
                        tlvs,
                    },
                    total_len,
                )))
            }
            other => Err(ProxyV2Error::UnsupportedFamilyProtocol(other)),
        },
        other => Err(ProxyV2Error::InvalidCommand(other)),
    }
}

// ===========================================================================
// Per-port TLS policy & IngressTlsRouter
// ===========================================================================

/// Per-exposed-port TLS policy configured for a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortTlsPolicy {
    /// Strip PROXY v2 preamble, terminate TLS 1.3 inside the warden using `cert_id` via
    /// [`RemoteSigner`], and deliver plaintext to `guest_port`.
    Terminate {
        /// Destination port inside the sandbox.
        guest_port: u16,
        /// Worker-managed certificate handle for this port.
        cert_id: CertId,
    },
    /// Strip PROXY v2 preamble and forward raw TLS ciphertext unmodified to `guest_port`.
    Passthrough {
        /// Destination port inside the sandbox.
        guest_port: u16,
    },
}

/// Public certificate chain + signature scheme registered in [`IngressTlsRouter`].
///
/// Contains NO private key material.
#[derive(Debug, Clone)]
pub struct TlsCertChain {
    /// DER-encoded certificate chain (leaf first).
    pub cert_chain_der: Vec<Vec<u8>>,
    /// Signature scheme matching the worker-held private key for this certificate.
    pub signature_scheme: TlsSignatureScheme,
}

/// Errors returned by [`IngressTlsRouter`] and TCP ingress helpers.
#[derive(Debug)]
pub enum IngressError {
    /// PROXY protocol v2 framing or validation error.
    ProxyV2(ProxyV2Error),
    /// TLS 1.3 handshake failed.
    TlsHandshake(Tls13HandshakeError),
    /// TLS 1.3 record layer failed.
    RecordLayer(RecordLayerError),
    /// Underlying socket I/O error.
    Io(std::io::Error),
    /// No [`PortTlsPolicy`] configured for this exposed port.
    UnknownPort(u16),
    /// `PortTlsPolicy::Terminate` referenced a [`CertId`] not registered on this router.
    UnknownCert(CertId),
}

impl fmt::Display for IngressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProxyV2(err) => write!(f, "ingress PROXY v2 error: {err}"),
            Self::TlsHandshake(err) => write!(f, "ingress TLS handshake error: {err}"),
            Self::RecordLayer(err) => write!(f, "ingress TLS record layer error: {err}"),
            Self::Io(err) => write!(f, "ingress I/O error: {err}"),
            Self::UnknownPort(port) => write!(f, "no TLS ingress policy for port {port}"),
            Self::UnknownCert(cid) => {
                write!(f, "no public certificate registered for cert_id {}", cid.0)
            }
        }
    }
}

impl std::error::Error for IngressError {}

impl From<ProxyV2Error> for IngressError {
    fn from(err: ProxyV2Error) -> Self {
        Self::ProxyV2(err)
    }
}

impl From<Tls13HandshakeError> for IngressError {
    fn from(err: Tls13HandshakeError) -> Self {
        Self::TlsHandshake(err)
    }
}

impl From<RecordLayerError> for IngressError {
    fn from(err: RecordLayerError) -> Self {
        Self::RecordLayer(err)
    }
}

impl From<std::io::Error> for IngressError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Result of accepting an edge-proxied ingress connection and applying [`PortTlsPolicy`].
#[derive(Debug)]
pub struct IngressAccepted {
    /// Real external client peer address parsed from the PROXY v2 header.
    pub client_peer_addr: SocketAddr,
    /// Edge target address parsed from the PROXY v2 header (if `PROXY` command).
    pub dest_addr: Option<SocketAddr>,
    /// Parsed PROXY v2 TLVs (already stripped from the stream).
    pub tlvs: Vec<ProxyV2Tlv>,
    /// Target guest port inside the sandbox.
    pub guest_port: u16,
    /// Either a warden-terminated TLS 1.3 record layer or raw passthrough ciphertext.
    pub mode: IngressMode,
}

/// Post-preamble dispatch mode for an accepted ingress connection.
#[derive(Debug)]
pub enum IngressMode {
    /// TLS 1.3 terminated inside the warden.
    Terminated {
        /// Live serializable TLS 1.3 record layer ready for guest plaintext I/O.
        record_layer: Box<Tls13RecordLayer>,
        /// Negotiated TLS 1.3 cipher suite.
        suite: Tls13CipherSuite,
        /// Client SNI hostname if offered.
        server_name: Option<String>,
        /// Certificate handle used for termination.
        cert_id: CertId,
    },
    /// Raw TLS passthrough directly to the guest socket.
    Passthrough {
        /// Unmodified initial ciphertext bytes that arrived after the stripped PROXY v2 header.
        initial_ciphertext: Vec<u8>,
    },
}

/// Per-port warden ingress router enforcing PROXY v2 stripping and [`PortTlsPolicy`].
pub struct IngressTlsRouter {
    job_id: JobId,
    remote_signer: Arc<dyn RemoteSigner>,
    cipher_suites: Vec<Tls13CipherSuite>,
    certs: HashMap<CertId, TlsCertChain>,
    policies: HashMap<u16, PortTlsPolicy>,
}

impl fmt::Debug for IngressTlsRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IngressTlsRouter")
            .field("job_id", &self.job_id)
            .field("cipher_suites", &self.cipher_suites)
            .field("cert_count", &self.certs.len())
            .field("policy_count", &self.policies.len())
            .finish()
    }
}

impl IngressTlsRouter {
    /// Creates a new ingress router bound to `job_id` and `remote_signer`.
    pub fn new(job_id: JobId, remote_signer: Arc<dyn RemoteSigner>) -> Self {
        Self {
            job_id,
            remote_signer,
            cipher_suites: vec![
                Tls13CipherSuite::Aes128GcmSha256,
                Tls13CipherSuite::Aes256GcmSha384,
                Tls13CipherSuite::ChaCha20Poly1305Sha256,
            ],
            certs: HashMap::new(),
            policies: HashMap::new(),
        }
    }

    /// Overrides the preferred TLS 1.3 cipher suite order for terminated ports.
    pub fn with_cipher_suites(mut self, cipher_suites: Vec<Tls13CipherSuite>) -> Self {
        self.cipher_suites = cipher_suites;
        self
    }

    /// Registers a public certificate chain for `cert_id` (no private key).
    pub fn register_cert(&mut self, cert_id: CertId, cert: TlsCertChain) {
        self.certs.insert(cert_id, cert);
    }

    /// Configures the [`PortTlsPolicy`] for `exposed_port`.
    pub fn set_policy(&mut self, exposed_port: u16, policy: PortTlsPolicy) {
        self.policies.insert(exposed_port, policy);
    }

    /// Returns the configured [`PortTlsPolicy`] for `exposed_port`, if any.
    pub fn policy(&self, exposed_port: u16) -> Option<PortTlsPolicy> {
        self.policies.get(&exposed_port).copied()
    }

    /// Builds a [`Tls13ServerConfig`] for a registered `cert_id`.
    pub fn server_config_for_cert(
        &self,
        cert_id: CertId,
    ) -> Result<Tls13ServerConfig, IngressError> {
        let cert = self
            .certs
            .get(&cert_id)
            .ok_or(IngressError::UnknownCert(cert_id))?;
        Ok(Tls13ServerConfig::new(
            self.job_id,
            cert_id,
            cert.signature_scheme,
            cert.cert_chain_der.clone(),
            Arc::clone(&self.remote_signer),
        )
        .with_cipher_suites(self.cipher_suites.clone()))
    }

    /// Accepts an edge-proxied TCP connection on `exposed_port`:
    /// 1. Stream-parses and strips the HAProxy PROXY v2 preamble, preserving `client_peer_addr`.
    /// 2. Under [`PortTlsPolicy::Terminate`], completes the RFC 8446 TLS 1.3 handshake via
    ///    [`RemoteSigner`] and returns a live [`Tls13RecordLayer`].
    /// 3. Under [`PortTlsPolicy::Passthrough`], strips ONLY the PROXY v2 preamble and returns
    ///    the untouched initial ciphertext bytes for delivery to `guest_port`.
    pub fn accept_over_tcp(
        &self,
        exposed_port: u16,
        stream: &mut TcpStream,
        fallback_peer: SocketAddr,
    ) -> Result<IngressAccepted, IngressError> {
        let policy = *self
            .policies
            .get(&exposed_port)
            .ok_or(IngressError::UnknownPort(exposed_port))?;

        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 1024];
        let (header, consumed) = loop {
            if let Some(parsed) = parse_proxy_v2(&buf)? {
                break parsed;
            }
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(IngressError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF before PROXY v2 preamble completed",
                )));
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let (client_peer_addr, dest_addr, tlvs) = match header {
            ProxyV2Header::Proxy {
                client_addr,
                dest_addr,
                tlvs,
            } => (client_addr, Some(dest_addr), tlvs),
            ProxyV2Header::Local { tlvs } => (fallback_peer, None, tlvs),
        };
        let remaining = buf.split_off(consumed);

        match policy {
            PortTlsPolicy::Passthrough { guest_port } => Ok(IngressAccepted {
                client_peer_addr,
                dest_addr,
                tlvs,
                guest_port,
                mode: IngressMode::Passthrough {
                    initial_ciphertext: remaining,
                },
            }),
            PortTlsPolicy::Terminate {
                guest_port,
                cert_id,
            } => {
                let tls_cfg = self.server_config_for_cert(cert_id)?;
                let mut hs = Tls13ServerHandshake::new(tls_cfg);
                if !remaining.is_empty() {
                    hs.feed_rx(&remaining);
                }
                let established = loop {
                    if let Some(est) = hs.poll()? {
                        let tx = hs.take_tx();
                        if !tx.is_empty() {
                            stream.write_all(&tx)?;
                            stream.flush()?;
                        }
                        break est;
                    }
                    let tx = hs.take_tx();
                    if !tx.is_empty() {
                        stream.write_all(&tx)?;
                        stream.flush()?;
                    }
                    let n = stream.read(&mut tmp)?;
                    if n == 0 {
                        return Err(IngressError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "EOF during TLS 1.3 handshake",
                        )));
                    }
                    hs.feed_rx(&tmp[..n]);
                };
                Ok(IngressAccepted {
                    client_peer_addr,
                    dest_addr,
                    tlvs,
                    guest_port,
                    mode: IngressMode::Terminated {
                        record_layer: Box::new(established.record_layer),
                        suite: established.suite,
                        server_name: established.server_name,
                        cert_id,
                    },
                })
            }
        }
    }
}

/// Reads the next decrypted ApplicationData payload from a `TcpStream` via `layer`,
/// automatically handling RFC 8446 §4.6.3 `KeyUpdate` messages (sending the response record
/// when `UpdateRequested`) and returning `Ok(None)` on `close_notify` or clean EOF.
pub fn tcp_read_decrypted_app_data(
    layer: &mut Tls13RecordLayer,
    stream: &mut TcpStream,
) -> Result<Option<Vec<u8>>, IngressError> {
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(rec) = layer.try_decrypt_next()? {
            match rec {
                DecryptedRecord::ApplicationData(data) => return Ok(Some(data)),
                DecryptedRecord::KeyUpdatedRxOnly | DecryptedRecord::IgnoredCcs => continue,
                DecryptedRecord::KeyUpdatedRxAndTx { response_record } => {
                    stream.write_all(&response_record)?;
                    stream.flush()?;
                    continue;
                }
                DecryptedRecord::CloseNotify => return Ok(None),
            }
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(None);
        }
        layer.push_rx_ciphertext(&tmp[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_v2_ipv4_ipv6_tlvs_and_partial_reads() {
        let client_v4: SocketAddr = "203.0.113.42:54321".parse().unwrap();
        let dest_v4: SocketAddr = "198.51.100.1:443".parse().unwrap();
        let tlvs = vec![
            ProxyV2Tlv {
                kind: 0x01,
                value: b"h2".to_vec(),
            },
            ProxyV2Tlv {
                kind: 0x02,
                value: b"app.example.test".to_vec(),
            },
        ];
        let raw_tlvs = encode_proxy_v2_tlvs(&tlvs);
        let mut wire = encode_proxy_v2(client_v4, dest_v4, &raw_tlvs);
        let header_len = wire.len();
        wire.extend_from_slice(b"TLS_CLIENT_HELLO_BYTES");

        for i in 0..header_len {
            assert_eq!(parse_proxy_v2(&wire[..i]), Ok(None));
        }

        let (hdr, consumed) = parse_proxy_v2(&wire).unwrap().unwrap();
        assert_eq!(consumed, header_len);
        assert_eq!(
            hdr,
            ProxyV2Header::Proxy {
                client_addr: client_v4,
                dest_addr: dest_v4,
                tlvs,
            }
        );
        assert_eq!(&wire[consumed..], b"TLS_CLIENT_HELLO_BYTES");

        let client_v6: SocketAddr = "[2001:db8::99]:40000".parse().unwrap();
        let dest_v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let wire6 = encode_proxy_v2(client_v6, dest_v6, &[]);
        let (hdr6, consumed6) = parse_proxy_v2(&wire6).unwrap().unwrap();
        assert_eq!(consumed6, 16 + 36);
        assert_eq!(
            hdr6,
            ProxyV2Header::Proxy {
                client_addr: client_v6,
                dest_addr: dest_v6,
                tlvs: Vec::new(),
            }
        );

        let local = encode_proxy_v2_local();
        assert_eq!(
            parse_proxy_v2(&local).unwrap(),
            Some((ProxyV2Header::Local { tlvs: Vec::new() }, 16))
        );
    }

    #[test]
    fn proxy_v2_rejects_bad_signature_and_truncated_tlv() {
        assert_eq!(
            parse_proxy_v2(b"GET / HTTP/1.1\r\n"),
            Err(ProxyV2Error::InvalidSignature)
        );
        let client_v4: SocketAddr = "203.0.113.1:1000".parse().unwrap();
        let dest_v4: SocketAddr = "198.51.100.1:443".parse().unwrap();
        // Truncated TLV declaring length 5 with only 2 value bytes.
        let bad = encode_proxy_v2(client_v4, dest_v4, &[0x01, 0x00, 0x05, b'h', b'2']);
        assert_eq!(parse_proxy_v2(&bad), Err(ProxyV2Error::MalformedTlv));
    }
}
