//! T7b Shared-IPv4 Port-443 SNI TCP Proxy Tier.
//!
//! Responsibilities:
//! - Streaming, bounded TLS ClientHello SNI extraction handling arbitrary 1-byte TCP splits,
//!   multi-record handshakes, and > 2 KiB post-quantum hybrid key shares (e.g. X25519MLKEM768).
//! - Compliant PROXY protocol v2 binary preamble carrying the real client IPv4/IPv6 + port
//!   to the warden's internal ingress leg.
//! - Verbatim raw encrypted byte splicing (the edge NEVER terminates TLS).
//! - Bounded graceful drain (`begin_drain(timeout)`) for rolling edge upgrades.
//! - GLB-style consistent-hash ring with `(primary, secondary)` selection and peer fallback.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rvisor_protocol::JobId;

use crate::crypto::sha256;

// ===========================================================================
// Streaming TLS ClientHello SNI Extractor
// ===========================================================================

/// Default maximum bytes buffered while inspecting a TLS ClientHello (16 KiB).
pub const DEFAULT_MAX_CLIENT_HELLO_BYTES: usize = 16 * 1024;
/// Default deadline for receiving a complete ClientHello.
pub const DEFAULT_HELLO_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Errors when parsing a TLS ClientHello for SNI.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SniParseError {
    NotTlsHandshake,
    UnsupportedRecordVersion(u8, u8),
    InvalidRecordLength(u16),
    NotClientHello(u8),
    MalformedClientHello,
    InvalidHostname,
    ExceededMaxBytes,
    UnexpectedEof,
    Timeout,
}

impl fmt::Display for SniParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TLS ClientHello SNI parse error: {self:?}")
    }
}

impl std::error::Error for SniParseError {}

/// Incremental parsing result over buffered raw wire bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SniParseStatus {
    /// More TCP bytes are required before the SNI extension can be decided.
    NeedMoreBytes,
    /// Successfully extracted the normalized lowercase SNI hostname.
    Found(String),
    /// Complete ClientHello parsed, but it contained no SNI extension.
    NoSniExtension,
    /// Stream is not a valid TLS ClientHello.
    Invalid(SniParseError),
}

/// Incrementally parse raw wire bytes from the start of a TLS stream (handling
/// 1-byte TCP splits, multi-record ClientHellos, and > 2 KiB post-quantum key shares).
pub fn parse_client_hello_sni(raw_wire: &[u8]) -> SniParseStatus {
    // Reassemble handshake record payloads across one or more TLS 0x16 records.
    let mut offset = 0usize;
    let mut handshake_bytes: Vec<u8> = Vec::new();
    let mut expected_handshake_total: Option<usize> = None;

    loop {
        if let Some(total) = expected_handshake_total
            && handshake_bytes.len() >= total
        {
            break;
        }
        if raw_wire.len().saturating_sub(offset) < 5 {
            return SniParseStatus::NeedMoreBytes;
        }
        let content_type = raw_wire[offset];
        if content_type != 0x16 {
            return SniParseStatus::Invalid(SniParseError::NotTlsHandshake);
        }
        let ver_major = raw_wire[offset + 1];
        let ver_minor = raw_wire[offset + 2];
        if ver_major != 0x03 || ver_minor > 0x04 {
            return SniParseStatus::Invalid(SniParseError::UnsupportedRecordVersion(
                ver_major, ver_minor,
            ));
        }
        let rec_len = u16::from_be_bytes([raw_wire[offset + 3], raw_wire[offset + 4]]) as usize;
        if rec_len == 0 || rec_len > 16_384 {
            return SniParseStatus::Invalid(SniParseError::InvalidRecordLength(rec_len as u16));
        }
        let rec_start = offset + 5;
        let rec_end = rec_start + rec_len;
        if raw_wire.len() < rec_end {
            // Even if this single record is still streaming, validate the handshake type
            // as soon as the first byte of record 0 arrives so non-ClientHello traffic fails fast.
            if handshake_bytes.is_empty()
                && raw_wire.len() > rec_start
                && raw_wire[rec_start] != 0x01
            {
                return SniParseStatus::Invalid(SniParseError::NotClientHello(raw_wire[rec_start]));
            }
            return SniParseStatus::NeedMoreBytes;
        }

        handshake_bytes.extend_from_slice(&raw_wire[rec_start..rec_end]);
        offset = rec_end;

        if expected_handshake_total.is_none() && handshake_bytes.len() >= 4 {
            if handshake_bytes[0] != 0x01 {
                return SniParseStatus::Invalid(SniParseError::NotClientHello(handshake_bytes[0]));
            }
            let hello_len = ((handshake_bytes[1] as usize) << 16)
                | ((handshake_bytes[2] as usize) << 8)
                | (handshake_bytes[3] as usize);
            expected_handshake_total = Some(4 + hello_len);
        }
    }

    let total = expected_handshake_total.unwrap();
    if handshake_bytes.len() < total {
        return SniParseStatus::NeedMoreBytes;
    }
    parse_client_hello_body(&handshake_bytes[4..total])
}

fn parse_client_hello_body(body: &[u8]) -> SniParseStatus {
    // legacy_version (2) + random (32) + legacy_session_id_len (1) = 35 bytes minimum.
    if body.len() < 35 {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    let mut pos = 34usize;

    // Session ID
    let session_id_len = body[pos] as usize;
    pos += 1;
    if pos + session_id_len > body.len() {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    pos += session_id_len;

    // Cipher suites
    if pos + 2 > body.len() {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    let cipher_suites_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    if cipher_suites_len == 0
        || !cipher_suites_len.is_multiple_of(2)
        || pos + cipher_suites_len > body.len()
    {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    pos += cipher_suites_len;

    // Compression methods
    if pos + 1 > body.len() {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    let comp_len = body[pos] as usize;
    pos += 1;
    if comp_len == 0 || pos + comp_len > body.len() {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    pos += comp_len;

    // Extensions (optional)
    if pos == body.len() {
        return SniParseStatus::NoSniExtension;
    }
    if pos + 2 > body.len() {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    let ext_total_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    if pos + ext_total_len > body.len() {
        return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
    }
    let ext_end = pos + ext_total_len;

    while pos < ext_end {
        if pos + 4 > ext_end {
            return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
        }
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > ext_end {
            return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
        }
        let ext_data = &body[pos..pos + ext_len];
        pos += ext_len;

        // RFC 6066 server_name extension (type 0x0000)
        if ext_type == 0x0000 {
            if ext_data.len() < 2 {
                return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
            }
            let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
            if 2 + list_len > ext_data.len() {
                return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
            }
            let mut epos = 2usize;
            let list_end = 2 + list_len;
            while epos < list_end {
                if epos + 3 > list_end {
                    return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
                }
                let name_type = ext_data[epos];
                let name_len =
                    u16::from_be_bytes([ext_data[epos + 1], ext_data[epos + 2]]) as usize;
                epos += 3;
                if epos + name_len > list_end {
                    return SniParseStatus::Invalid(SniParseError::MalformedClientHello);
                }
                if name_type == 0x00 {
                    let raw_name = &ext_data[epos..epos + name_len];
                    let Ok(s) = std::str::from_utf8(raw_name) else {
                        return SniParseStatus::Invalid(SniParseError::InvalidHostname);
                    };
                    if s.is_empty() || !s.is_ascii() {
                        return SniParseStatus::Invalid(SniParseError::InvalidHostname);
                    }
                    return SniParseStatus::Found(s.to_ascii_lowercase());
                }
                epos += name_len;
            }
        }
    }

    SniParseStatus::NoSniExtension
}

/// Read from `stream` incrementally until the TLS ClientHello SNI is extracted,
/// returning `(sni, raw_buffered_bytes)` so every byte read is forwarded verbatim.
pub fn read_client_hello_sni(
    stream: &mut TcpStream,
    max_bytes: usize,
    timeout: Duration,
) -> Result<(String, Vec<u8>), SniParseError> {
    let deadline = Instant::now() + timeout;
    let mut raw_buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(SniParseError::Timeout);
        }
        let rem = deadline.saturating_duration_since(now);
        let _ = stream.set_read_timeout(Some(rem));

        let remaining_cap = max_bytes.saturating_sub(raw_buf.len());
        if remaining_cap == 0 {
            return Err(SniParseError::ExceededMaxBytes);
        }
        let to_read = tmp.len().min(remaining_cap);
        match stream.read(&mut tmp[..to_read]) {
            Ok(0) => return Err(SniParseError::UnexpectedEof),
            Ok(n) => {
                raw_buf.extend_from_slice(&tmp[..n]);
                match parse_client_hello_sni(&raw_buf) {
                    SniParseStatus::Found(sni) => return Ok((sni, raw_buf)),
                    SniParseStatus::NeedMoreBytes => {
                        if raw_buf.len() >= max_bytes {
                            return Err(SniParseError::ExceededMaxBytes);
                        }
                    }
                    SniParseStatus::NoSniExtension => {
                        return Err(SniParseError::InvalidHostname);
                    }
                    SniParseStatus::Invalid(e) => return Err(e),
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if Instant::now() >= deadline {
                    return Err(SniParseError::Timeout);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(SniParseError::UnexpectedEof),
        }
    }
}

/// Build a synthetic TLS 1.3 ClientHello carrying a `key_share` extension of `key_share_bytes`
/// bytes BEFORE the `server_name` (SNI) extension — e.g. `key_share_bytes = 1800` simulates
/// a > 2 KiB post-quantum `X25519MLKEM768` ClientHello.
///
/// When `max_record_payload > 0`, splits the handshake across multiple TLS Plaintext records.
pub fn build_tls_client_hello(
    sni: &str,
    key_share_bytes: usize,
    max_record_payload: usize,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(128 + key_share_bytes + sni.len());
    // legacy_version = TLS 1.2 (0x0303)
    body.extend_from_slice(&[0x03, 0x03]);
    // 32-byte client random
    body.extend_from_slice(&[0x5au8; 32]);
    // 32-byte legacy_session_id
    body.push(32);
    body.extend_from_slice(&[0xa5u8; 32]);
    // cipher_suites: TLS_AES_128_GCM_SHA256 (0x1301), TLS_CHACHA20_POLY1305_SHA256 (0x1303)
    body.extend_from_slice(&4u16.to_be_bytes());
    body.extend_from_slice(&[0x13, 0x01, 0x13, 0x03]);
    // compression_methods: null
    body.extend_from_slice(&[1, 0]);

    // Extensions: put large post-quantum key_share (0x0033) FIRST, then server_name (0x0000)!
    let mut exts = Vec::new();
    if key_share_bytes > 0 {
        // key_share extension: list_len (2) + group X25519MLKEM768 (0x11ec) + key_len (2) + key bytes
        let entry_len = 4 + key_share_bytes;
        let ext_len = 2 + entry_len;
        exts.extend_from_slice(&0x0033u16.to_be_bytes());
        exts.extend_from_slice(&(ext_len as u16).to_be_bytes());
        exts.extend_from_slice(&(entry_len as u16).to_be_bytes());
        exts.extend_from_slice(&0x11ecu16.to_be_bytes());
        exts.extend_from_slice(&(key_share_bytes as u16).to_be_bytes());
        for i in 0..key_share_bytes {
            exts.push((i & 0xff) as u8);
        }
    }

    // server_name extension (0x0000)
    let name_bytes = sni.as_bytes();
    let list_len = 1 + 2 + name_bytes.len();
    let sni_ext_len = 2 + list_len;
    exts.extend_from_slice(&0x0000u16.to_be_bytes());
    exts.extend_from_slice(&(sni_ext_len as u16).to_be_bytes());
    exts.extend_from_slice(&(list_len as u16).to_be_bytes());
    exts.push(0x00); // host_name
    exts.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes());
    exts.extend_from_slice(name_bytes);

    // supported_versions extension (0x002b): TLS 1.3 (0x0304)
    exts.extend_from_slice(&0x002bu16.to_be_bytes());
    exts.extend_from_slice(&3u16.to_be_bytes());
    exts.push(2);
    exts.extend_from_slice(&[0x03, 0x04]);

    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);

    // Handshake message: type=0x01 (ClientHello) + u24 length + body
    let mut handshake = Vec::with_capacity(4 + body.len());
    handshake.push(0x01);
    let blen = body.len();
    handshake.push(((blen >> 16) & 0xff) as u8);
    handshake.push(((blen >> 8) & 0xff) as u8);
    handshake.push((blen & 0xff) as u8);
    handshake.extend_from_slice(&body);

    // Wrap into one or more TLS Plaintext records (0x16, 0x0301, rec_len)
    let chunk_size = if max_record_payload == 0 {
        16_384
    } else {
        max_record_payload.min(16_384)
    };
    let mut wire = Vec::with_capacity(handshake.len() + 16);
    for chunk in handshake.chunks(chunk_size) {
        wire.push(0x16);
        wire.extend_from_slice(&[0x03, 0x01]);
        wire.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        wire.extend_from_slice(chunk);
    }
    wire
}

// ===========================================================================
// PROXY Protocol v2 Binary Header (HAProxy Spec)
// ===========================================================================

/// Exact 12-byte PROXY protocol v2 binary signature.
pub const PROXY_V2_SIGNATURE: [u8; 12] = [
    0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
];

/// PROXY v2 command byte values (low 4 bits of byte 12).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProxyV2Command {
    Local = 0x0,
    Proxy = 0x1,
}

/// Compliant HAProxy PROXY protocol v2 binary header carrying real client + destination addresses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyV2Header {
    pub command: ProxyV2Command,
    pub src_addr: Option<SocketAddr>,
    pub dst_addr: Option<SocketAddr>,
    /// Optional raw TLV bytes (e.g. `PP2_TYPE_AUTHORITY = 0x02`).
    pub tlvs: Vec<u8>,
}

/// Errors decoding a PROXY protocol v2 binary header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProxyV2Error {
    BufferTooShort,
    InvalidSignature,
    UnsupportedVersion(u8),
    InvalidCommand(u8),
    UnsupportedFamilyProtocol(u8),
    InvalidAddressLength,
    MismatchedAddressFamilies,
}

/// PROXY protocol v2 TLV type for SNI / authority hostname (`PP2_TYPE_AUTHORITY`).
pub const PP2_TYPE_AUTHORITY: u8 = 0x02;

impl ProxyV2Header {
    /// Construct a `PROXY` v2 header for a proxied TCP connection.
    pub fn proxy(src_addr: SocketAddr, dst_addr: SocketAddr) -> Result<Self, ProxyV2Error> {
        if src_addr.is_ipv4() != dst_addr.is_ipv4() {
            return Err(ProxyV2Error::MismatchedAddressFamilies);
        }
        Ok(Self {
            command: ProxyV2Command::Proxy,
            src_addr: Some(src_addr),
            dst_addr: Some(dst_addr),
            tlvs: Vec::new(),
        })
    }

    /// Append a `PP2_TYPE_AUTHORITY` (`0x02`) TLV carrying the SNI / authority hostname.
    pub fn with_authority(mut self, hostname: &str) -> Self {
        let bytes = hostname.as_bytes();
        if bytes.len() <= u16::MAX as usize {
            self.tlvs.push(PP2_TYPE_AUTHORITY);
            self.tlvs
                .extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            self.tlvs.extend_from_slice(bytes);
        }
        self
    }

    /// Extract the first `PP2_TYPE_AUTHORITY` (`0x02`) TLV hostname, if present and valid UTF-8.
    pub fn authority(&self) -> Option<&str> {
        let mut pos = 0usize;
        while pos + 3 <= self.tlvs.len() {
            let tlv_type = self.tlvs[pos];
            let tlv_len = u16::from_be_bytes([self.tlvs[pos + 1], self.tlvs[pos + 2]]) as usize;
            pos += 3;
            if pos + tlv_len > self.tlvs.len() {
                return None;
            }
            if tlv_type == PP2_TYPE_AUTHORITY {
                return std::str::from_utf8(&self.tlvs[pos..pos + tlv_len]).ok();
            }
            pos += tlv_len;
        }
        None
    }

    /// Read and decode one PROXY protocol v2 header directly from a `Read` stream,
    /// returning the header and total consumed byte length.
    pub fn read_from<R: Read>(reader: &mut R) -> io::Result<Self> {
        let mut fixed = [0u8; 16];
        reader.read_exact(&mut fixed)?;
        if fixed[0..12] != PROXY_V2_SIGNATURE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PROXY v2 signature",
            ));
        }
        let payload_len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
        let mut full = Vec::with_capacity(16 + payload_len);
        full.extend_from_slice(&fixed);
        if payload_len > 0 {
            let mut payload = vec![0u8; payload_len];
            reader.read_exact(&mut payload)?;
            full.extend_from_slice(&payload);
        }
        Self::decode(&full)
            .map(|(hdr, _)| hdr)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("PROXY v2: {e:?}")))
    }

    /// Encode into compliant PROXY protocol v2 binary bytes.
    pub fn encode(&self) -> Vec<u8> {
        let ver_cmd = 0x20u8 | (self.command as u8);
        let (fam_proto, addr_bytes): (u8, Vec<u8>) = match (self.src_addr, self.dst_addr) {
            (Some(SocketAddr::V4(src)), Some(SocketAddr::V4(dst))) => {
                let mut b = Vec::with_capacity(12);
                b.extend_from_slice(&src.ip().octets());
                b.extend_from_slice(&dst.ip().octets());
                b.extend_from_slice(&src.port().to_be_bytes());
                b.extend_from_slice(&dst.port().to_be_bytes());
                (0x11, b) // AF_INET | STREAM
            }
            (Some(SocketAddr::V6(src)), Some(SocketAddr::V6(dst))) => {
                let mut b = Vec::with_capacity(36);
                b.extend_from_slice(&src.ip().octets());
                b.extend_from_slice(&dst.ip().octets());
                b.extend_from_slice(&src.port().to_be_bytes());
                b.extend_from_slice(&dst.port().to_be_bytes());
                (0x21, b) // AF_INET6 | STREAM
            }
            _ => (0x00, Vec::new()),
        };

        let payload_len = (addr_bytes.len() + self.tlvs.len()) as u16;
        let mut out = Vec::with_capacity(16 + payload_len as usize);
        out.extend_from_slice(&PROXY_V2_SIGNATURE);
        out.push(ver_cmd);
        out.push(fam_proto);
        out.extend_from_slice(&payload_len.to_be_bytes());
        out.extend_from_slice(&addr_bytes);
        out.extend_from_slice(&self.tlvs);
        out
    }

    /// Decode a PROXY protocol v2 binary header from `buf`, returning `(header, total_header_bytes)`.
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), ProxyV2Error> {
        if buf.len() < 16 {
            return Err(ProxyV2Error::BufferTooShort);
        }
        if buf[0..12] != PROXY_V2_SIGNATURE {
            return Err(ProxyV2Error::InvalidSignature);
        }
        let ver = buf[12] >> 4;
        if ver != 0x2 {
            return Err(ProxyV2Error::UnsupportedVersion(ver));
        }
        let command = match buf[12] & 0x0f {
            0x0 => ProxyV2Command::Local,
            0x1 => ProxyV2Command::Proxy,
            other => return Err(ProxyV2Error::InvalidCommand(other)),
        };
        let fam_proto = buf[13];
        let payload_len = u16::from_be_bytes([buf[14], buf[15]]) as usize;
        let total_len = 16 + payload_len;
        if buf.len() < total_len {
            return Err(ProxyV2Error::BufferTooShort);
        }
        let payload = &buf[16..total_len];

        let (src_addr, dst_addr, addr_consumed) = match fam_proto {
            0x00 => (None, None, 0usize),
            0x11 => {
                if payload.len() < 12 {
                    return Err(ProxyV2Error::InvalidAddressLength);
                }
                let src_ip = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
                let dst_ip = Ipv4Addr::new(payload[4], payload[5], payload[6], payload[7]);
                let src_port = u16::from_be_bytes([payload[8], payload[9]]);
                let dst_port = u16::from_be_bytes([payload[10], payload[11]]);
                (
                    Some(SocketAddr::new(IpAddr::V4(src_ip), src_port)),
                    Some(SocketAddr::new(IpAddr::V4(dst_ip), dst_port)),
                    12,
                )
            }
            0x21 => {
                if payload.len() < 36 {
                    return Err(ProxyV2Error::InvalidAddressLength);
                }
                let src_octets: [u8; 16] = payload[0..16].try_into().unwrap();
                let dst_octets: [u8; 16] = payload[16..32].try_into().unwrap();
                let src_port = u16::from_be_bytes([payload[32], payload[33]]);
                let dst_port = u16::from_be_bytes([payload[34], payload[35]]);
                (
                    Some(SocketAddr::new(
                        IpAddr::V6(Ipv6Addr::from(src_octets)),
                        src_port,
                    )),
                    Some(SocketAddr::new(
                        IpAddr::V6(Ipv6Addr::from(dst_octets)),
                        dst_port,
                    )),
                    36,
                )
            }
            other => return Err(ProxyV2Error::UnsupportedFamilyProtocol(other)),
        };

        let tlvs = payload[addr_consumed..].to_vec();
        Ok((
            Self {
                command,
                src_addr,
                dst_addr,
                tlvs,
            },
            total_len,
        ))
    }
}

// ===========================================================================
// GLB-Style Consistent-Hash Ring & Primary/Secondary Fallback (Hazard F4.1)
// ===========================================================================

/// Descriptor of an edge SNI proxy node in the GLB consistent-hash ring.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ProxyNode {
    pub node_id: String,
    pub addr: SocketAddr,
    pub draining: bool,
}

/// Decision produced by [`GlbFallbackRouter`] for a flow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GlbDecision {
    /// Terminate the TCP leg and splice locally on this node.
    HandleLocally,
    /// Forward the TCP flow to a peer node (secondary during drain, or primary if migrated).
    ForwardToPeer(ProxyNode),
    /// No healthy nodes available.
    NoHealthyNodes,
}

/// Consistent-hash ring selecting distinct `(primary, secondary)` proxy nodes per flow.
pub struct ConsistentHashRing {
    nodes: Vec<ProxyNode>,
    ring: Vec<(u64, usize)>,
    vnodes_per_node: u32,
}

impl ConsistentHashRing {
    /// Construct a consistent-hash ring with `vnodes_per_node` virtual nodes per physical node.
    pub fn new(nodes: Vec<ProxyNode>, vnodes_per_node: u32) -> Self {
        let vnodes = vnodes_per_node.max(1);
        let mut ring = Vec::with_capacity(nodes.len() * (vnodes as usize));
        for (idx, node) in nodes.iter().enumerate() {
            for v in 0..vnodes {
                let mut key = Vec::with_capacity(node.node_id.len() + 8);
                key.extend_from_slice(node.node_id.as_bytes());
                key.push(b'#');
                key.extend_from_slice(&v.to_le_bytes());
                let digest = sha256(&key);
                let point = u64::from_le_bytes(digest[0..8].try_into().unwrap());
                ring.push((point, idx));
            }
        }
        ring.sort_unstable_by_key(|&(pt, _)| pt);
        Self {
            nodes,
            ring,
            vnodes_per_node: vnodes,
        }
    }

    /// Update the draining flag of a node in place.
    pub fn set_draining(&mut self, node_id: &str, draining: bool) {
        for n in &mut self.nodes {
            if n.node_id == node_id {
                n.draining = draining;
            }
        }
    }

    /// Return the configured virtual nodes per physical node.
    pub const fn vnodes_per_node(&self) -> u32 {
        self.vnodes_per_node
    }

    /// Select distinct `(primary, secondary)` physical nodes for `flow_key`.
    pub fn select_primary_secondary(
        &self,
        flow_key: &[u8],
    ) -> Option<(ProxyNode, Option<ProxyNode>)> {
        if self.ring.is_empty() {
            return None;
        }
        let digest = sha256(flow_key);
        let target = u64::from_le_bytes(digest[0..8].try_into().unwrap());
        let start = match self.ring.binary_search_by_key(&target, |&(pt, _)| pt) {
            Ok(i) | Err(i) => i % self.ring.len(),
        };

        let mut primary_idx: Option<usize> = None;
        let mut secondary_idx: Option<usize> = None;

        for step in 0..self.ring.len() {
            let idx = self.ring[(start + step) % self.ring.len()].1;
            match primary_idx {
                None => primary_idx = Some(idx),
                Some(p) if p != idx => {
                    secondary_idx = Some(idx);
                    break;
                }
                _ => {}
            }
        }

        let primary = self.nodes[primary_idx?].clone();
        let secondary = secondary_idx.map(|i| self.nodes[i].clone());
        Some((primary, secondary))
    }

    /// GLB-style forwarding decision for `local_node_id`:
    /// - If this node already owns the TCP flow, always handle locally.
    /// - If this node is `primary` and NOT draining, handle locally.
    /// - If this node is `primary` and draining, forward to non-draining `secondary`.
    /// - If this node is `secondary` receiving an unfamiliar flow while `primary` is healthy,
    ///   forward to `primary`; otherwise handle locally.
    pub fn glb_decide(
        &self,
        flow_key: &[u8],
        local_node_id: &str,
        has_local_flow: bool,
    ) -> GlbDecision {
        if has_local_flow {
            return GlbDecision::HandleLocally;
        }
        let Some((primary, secondary)) = self.select_primary_secondary(flow_key) else {
            return GlbDecision::NoHealthyNodes;
        };

        if primary.node_id == local_node_id {
            if !primary.draining {
                return GlbDecision::HandleLocally;
            }
            if let Some(sec) = secondary
                && !sec.draining
            {
                return GlbDecision::ForwardToPeer(sec);
            }
            return GlbDecision::NoHealthyNodes;
        }

        if let Some(ref sec) = secondary
            && sec.node_id == local_node_id
        {
            if !primary.draining {
                return GlbDecision::ForwardToPeer(primary);
            }
            if !sec.draining {
                return GlbDecision::HandleLocally;
            }
            return GlbDecision::NoHealthyNodes;
        }

        if !primary.draining {
            GlbDecision::ForwardToPeer(primary)
        } else if let Some(sec) = secondary
            && !sec.draining
        {
            GlbDecision::ForwardToPeer(sec)
        } else {
            GlbDecision::NoHealthyNodes
        }
    }
}

// ===========================================================================
// Shared-IPv4 Port-443 SNI TCP Proxy Server with Bounded Graceful Drain
// ===========================================================================

/// Resolved ingress target for an SNI hostname.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SniTarget {
    pub job_id: JobId,
    pub backend_addr: SocketAddr,
}

/// Pluggable directory mapping lowercase SNI hostname -> internal sandbox ingress endpoint.
pub trait SniDirectory: Send + Sync {
    fn resolve_sni(&self, sni: &str) -> Option<SniTarget>;
}

/// Thread-safe in-memory [`SniDirectory`].
#[derive(Default)]
pub struct InMemorySniDirectory {
    entries: Mutex<HashMap<String, SniTarget>>,
}

impl InMemorySniDirectory {
    pub fn insert(&self, hostname: &str, target: SniTarget) {
        self.entries
            .lock()
            .unwrap()
            .insert(hostname.to_ascii_lowercase(), target);
    }

    pub fn remove(&self, hostname: &str) {
        self.entries
            .lock()
            .unwrap()
            .remove(&hostname.to_ascii_lowercase());
    }
}

impl SniDirectory for InMemorySniDirectory {
    fn resolve_sni(&self, sni: &str) -> Option<SniTarget> {
        self.entries
            .lock()
            .unwrap()
            .get(&sni.to_ascii_lowercase())
            .cloned()
    }
}

/// Configuration for [`SniProxyServer`].
#[derive(Clone, Debug)]
pub struct SniProxyConfig {
    pub listen_addr: SocketAddr,
    pub max_client_hello_bytes: usize,
    pub hello_read_timeout: Duration,
    pub backend_connect_timeout: Duration,
    /// Optional peer node address for GLB-style fallback forwarding when draining/forwarding.
    pub fallback_peer: Option<SocketAddr>,
}

impl Default for SniProxyConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            max_client_hello_bytes: DEFAULT_MAX_CLIENT_HELLO_BYTES,
            hello_read_timeout: DEFAULT_HELLO_READ_TIMEOUT,
            backend_connect_timeout: Duration::from_secs(3),
            fallback_peer: None,
        }
    }
}

/// Result returned by [`SniProxyServer::begin_drain`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DrainReport {
    /// Connections that closed naturally during the drain window.
    pub drained_gracefully: usize,
    /// Connections still open at the drain timeout that were forcibly reset.
    pub forcibly_reset: usize,
    /// Wall-clock duration spent draining.
    pub elapsed: Duration,
}

/// Counters for [`SniProxyServer`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SniProxyMetrics {
    pub connections_accepted: u64,
    /// Client drain handle could not be registered before handler start.
    pub connections_registration_failed: u64,
    pub connections_handler_start_failed: u64,
    /// Connected backend could not be registered for drain, before forwarding any bytes.
    pub connections_backend_registration_failed: u64,
    /// After routing, cloning the client or backend socket or starting the upload thread failed.
    pub connections_splice_start_failed: u64,
    /// Both the PROXY header and buffered ClientHello were written to the backend.
    pub connections_routed: u64,
    pub connections_sni_parse_failed: u64,
    pub connections_unknown_sni: u64,
    pub connections_backend_failed: u64,
    pub bytes_client_to_backend: u64,
    pub bytes_backend_to_client: u64,
    pub connections_forcibly_reset: u64,
}

struct ActiveConnHandle {
    client: TcpStream,
    backend: Option<TcpStream>,
}

struct ActiveRegistry {
    conns: HashMap<u64, ActiveConnHandle>,
    accept_stopped: bool,
}

struct ProxySharedState {
    draining: AtomicBool,
    force_reset: AtomicBool,
    next_conn_id: AtomicU64,
    active: Mutex<ActiveRegistry>,
    active_cv: Condvar,
    metrics: Mutex<SniProxyMetrics>,
}

/// Running Shared-IPv4 Port-443 SNI TCP proxy tier.
///
/// Never terminates TLS: inspects only the ClientHello SNI, prepends a PROXY v2
/// header with the real client address, forwards the exact ClientHello bytes, and
/// splices raw encrypted bytes bidirectionally.
pub struct SniProxyServer {
    listen_addr: SocketAddr,
    shared: Arc<ProxySharedState>,
    accept_thread: Option<JoinHandle<()>>,
    wake_accept: Option<io::PipeWriter>,
}

impl SniProxyServer {
    /// Bind `config.listen_addr` (`127.0.0.1:0` in tests) and spawn the SNI proxy accept loop.
    pub fn start(config: SniProxyConfig, directory: Arc<dyn SniDirectory>) -> io::Result<Self> {
        Self::start_with_spawn(config, directory, |conn| {
            conn.spawn_with(SniConnection::run).map(drop)
        })
    }

    /// `spawn` returns an error only when no handler was started.
    fn start_with_spawn(
        config: SniProxyConfig,
        directory: Arc<dyn SniDirectory>,
        mut spawn: impl FnMut(SniConnection) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let listen_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let (wake_reader, wake_accept) = io::pipe()?;

        let shared = Arc::new(ProxySharedState {
            draining: AtomicBool::new(false),
            force_reset: AtomicBool::new(false),
            next_conn_id: AtomicU64::new(1),
            active: Mutex::new(ActiveRegistry {
                conns: HashMap::new(),
                accept_stopped: false,
            }),
            active_cv: Condvar::new(),
            metrics: Mutex::new(SniProxyMetrics::default()),
        });

        let shared_bg = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name("rvisor-sni-proxy-accept".into())
            .spawn(move || {
                let mut fds = [
                    PollFd::new(&listener, PollFlags::IN),
                    PollFd::new(&wake_reader, PollFlags::IN),
                ];
                loop {
                    let accepted = match poll(&mut fds, None) {
                        Ok(_) if !fds[1].revents().is_empty() => break,
                        Ok(_) => listener.accept(),
                        Err(e) => Err(e.into()),
                    };
                    match accepted {
                        Ok((stream, client_addr)) => {
                            if shared_bg.draining.load(Ordering::Acquire) {
                                let _ = stream.shutdown(Shutdown::Both);
                                break;
                            }
                            // BSD sockets can inherit O_NONBLOCK from the listener.
                            #[cfg(not(target_os = "linux"))]
                            if stream.set_nonblocking(false).is_err() {
                                continue;
                            }
                            let conn_id = shared_bg.next_conn_id.fetch_add(1, Ordering::Relaxed);
                            {
                                let mut m = shared_bg.metrics.lock().unwrap();
                                m.connections_accepted += 1;
                            }
                            // Drain needs its own handle before the handler can start.
                            let Ok(client_clone) = stream.try_clone() else {
                                shared_bg
                                    .metrics
                                    .lock()
                                    .unwrap()
                                    .connections_registration_failed += 1;
                                continue;
                            };
                            shared_bg.active.lock().unwrap().conns.insert(
                                conn_id,
                                ActiveConnHandle {
                                    client: client_clone,
                                    backend: None,
                                },
                            );
                            if spawn(SniConnection {
                                conn_id,
                                client: stream,
                                client_addr,
                                local_addr: listen_addr,
                                config: config.clone(),
                                directory: Arc::clone(&directory),
                                shared: Arc::clone(&shared_bg),
                            })
                            .is_err()
                            {
                                shared_bg
                                    .metrics
                                    .lock()
                                    .unwrap()
                                    .connections_handler_start_failed += 1;
                                // A starter that failed may still hold a handle to the socket.
                                let removed =
                                    shared_bg.active.lock().unwrap().conns.remove(&conn_id);
                                if let Some(handle) = removed {
                                    let _ = handle.client.shutdown(Shutdown::Both);
                                }
                                shared_bg.active_cv.notify_all();
                            }
                        }
                        Err(_) if shared_bg.draining.load(Ordering::Acquire) => break,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => thread::sleep(Duration::from_millis(1)),
                    }
                }
                // Drop `listener` immediately so new TCP connects fail closed.
                drop(listener);
                let mut reg = shared_bg.active.lock().unwrap();
                reg.accept_stopped = true;
                shared_bg.active_cv.notify_all();
            })?;

        Ok(Self {
            listen_addr,
            shared,
            accept_thread: Some(accept_thread),
            wake_accept: Some(wake_accept),
        })
    }

    /// Return the actual bound listening address.
    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Return current number of in-flight proxied connections.
    pub fn active_connections(&self) -> usize {
        self.shared.active.lock().unwrap().conns.len()
    }

    /// Return a snapshot of proxy metrics.
    pub fn metrics(&self) -> SniProxyMetrics {
        self.shared.metrics.lock().unwrap().clone()
    }

    /// Begin a bounded graceful drain (Hazard D10.1):
    /// 1. Stops accepting new connections immediately (closes the listening socket).
    /// 2. Waits up to `timeout` for in-flight connections to finish naturally.
    /// 3. Forcibly resets any connections still open when `timeout` expires.
    pub fn begin_drain(&mut self, timeout: Duration) -> DrainReport {
        let start = Instant::now();
        self.shared.draining.store(true, Ordering::Release);

        // Closing the sole writer wakes poll with HUP even at the descriptor limit.
        drop(self.wake_accept.take());

        // Wait for the accept loop to stop and drop its TcpListener.
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }

        let initial_active = self.shared.active.lock().unwrap().conns.len();
        let deadline = start + timeout;

        // Wait up to `timeout` for in-flight connections to drain naturally.
        let mut reg = self.shared.active.lock().unwrap();
        while !reg.conns.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (new_reg, _) = self.shared.active_cv.wait_timeout(reg, wait_for).unwrap();
            reg = new_reg;
        }

        let forcibly_reset = reg.conns.len();
        let drained_gracefully = initial_active.saturating_sub(forcibly_reset);

        if forcibly_reset > 0 {
            self.shared.force_reset.store(true, Ordering::Release);
            // Forcibly shut down both legs of all remaining connections so splice threads exit immediately.
            for handle in reg.conns.values() {
                let _ = handle.client.shutdown(Shutdown::Both);
                if let Some(ref backend) = handle.backend {
                    let _ = backend.shutdown(Shutdown::Both);
                }
            }
            {
                let mut m = self.shared.metrics.lock().unwrap();
                m.connections_forcibly_reset += forcibly_reset as u64;
            }
            // Give worker threads a bounded moment to unwind and unregister.
            let cleanup_deadline = Instant::now() + Duration::from_secs(2);
            while !reg.conns.is_empty() && Instant::now() < cleanup_deadline {
                let wait_for = cleanup_deadline.saturating_duration_since(Instant::now());
                let (new_reg, _) = self.shared.active_cv.wait_timeout(reg, wait_for).unwrap();
                reg = new_reg;
            }
        }
        drop(reg);

        DrainReport {
            drained_gracefully,
            forcibly_reset,
            elapsed: start.elapsed(),
        }
    }
}

impl Drop for SniProxyServer {
    fn drop(&mut self) {
        if self.accept_thread.is_some() || !self.shared.active.lock().unwrap().conns.is_empty() {
            let _ = self.begin_drain(Duration::from_millis(200));
        }
    }
}

struct ConnGuard {
    conn_id: u64,
    shared: Arc<ProxySharedState>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut reg = self.shared.active.lock().unwrap();
        reg.conns.remove(&self.conn_id);
        self.shared.active_cv.notify_all();
    }
}

struct SniConnection {
    conn_id: u64,
    client: TcpStream,
    client_addr: SocketAddr,
    local_addr: SocketAddr,
    config: SniProxyConfig,
    directory: Arc<dyn SniDirectory>,
    shared: Arc<ProxySharedState>,
}

impl SniConnection {
    fn run(self) {
        handle_sni_connection(self, TcpStream::try_clone, spawn_splice)
    }

    fn spawn_with(self, run: impl FnOnce(Self) + Send + 'static) -> io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name(format!("rvisor-sni-conn-{}", self.conn_id))
            .spawn(move || run(self))
    }
}

fn handle_sni_connection(
    conn: SniConnection,
    mut clone_socket: impl FnMut(&TcpStream) -> io::Result<TcpStream>,
    start_splice: impl FnOnce(TcpStream, TcpStream) -> io::Result<JoinHandle<u64>>,
) {
    let SniConnection {
        conn_id,
        mut client,
        client_addr,
        local_addr,
        config,
        directory,
        shared,
    } = conn;
    let _guard = ConnGuard {
        conn_id,
        shared: Arc::clone(&shared),
    };
    let _ = client.set_nodelay(true);

    // 1. Streaming bounded TLS ClientHello SNI extraction (handles 1-byte reads & > 2 KiB PQ hellos).
    let (sni, raw_hello) = match read_client_hello_sni(
        &mut client,
        config.max_client_hello_bytes,
        config.hello_read_timeout,
    ) {
        Ok(res) => res,
        Err(_) => {
            shared.metrics.lock().unwrap().connections_sni_parse_failed += 1;
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };

    // 2. Resolve target backend via SniDirectory (or optional GLB fallback peer).
    let backend_addr = if let Some(target) = directory.resolve_sni(&sni) {
        target.backend_addr
    } else if let Some(peer) = config.fallback_peer {
        peer
    } else {
        shared.metrics.lock().unwrap().connections_unknown_sni += 1;
        let _ = client.shutdown(Shutdown::Both);
        return;
    };

    // 3. Connect to internal ingress leg.
    let mut backend =
        match TcpStream::connect_timeout(&backend_addr, config.backend_connect_timeout) {
            Ok(s) => s,
            Err(_) => {
                shared.metrics.lock().unwrap().connections_backend_failed += 1;
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
        };
    let _ = backend.set_nodelay(true);

    // Register backend leg in ActiveRegistry so bounded drain can reset both sides cleanly.
    if let Ok(handle) = clone_socket(&backend)
        && let Some(entry) = shared.active.lock().unwrap().conns.get_mut(&conn_id)
    {
        entry.backend = Some(handle);
    } else {
        shared
            .metrics
            .lock()
            .unwrap()
            .connections_backend_registration_failed += 1;
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }
    if shared.force_reset.load(Ordering::Acquire) {
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }

    // Clear ClientHello read timeout before entering full-duplex encrypted splice.
    let _ = client.set_read_timeout(None);

    // 4. Write compliant PROXY protocol v2 binary preamble carrying real client IP:port.
    let proxy_hdr = match ProxyV2Header::proxy(client_addr, local_addr) {
        Ok(h) => h.encode(),
        Err(_) => {
            let _ = client.shutdown(Shutdown::Both);
            let _ = backend.shutdown(Shutdown::Both);
            return;
        }
    };
    if backend.write_all(&proxy_hdr).is_err() || backend.write_all(&raw_hello).is_err() {
        shared.metrics.lock().unwrap().connections_backend_failed += 1;
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }

    {
        let mut m = shared.metrics.lock().unwrap();
        m.connections_routed += 1;
        m.bytes_client_to_backend += raw_hello.len() as u64;
    }

    // 5. Bidirectional raw encrypted byte splice (edge NEVER terminates TLS).
    let start_upload = || start_splice(clone_socket(&client)?, clone_socket(&backend)?);
    let Ok(c2b_handle) = start_upload() else {
        shared
            .metrics
            .lock()
            .unwrap()
            .connections_splice_start_failed += 1;
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    };

    let mut b2c_total = 0u64;
    let mut buf = [0u8; 16_384];
    loop {
        match backend.read(&mut buf) {
            Ok(0) => {
                let _ = client.shutdown(Shutdown::Write);
                break;
            }
            Ok(n) => {
                if client.write_all(&buf[..n]).is_err() {
                    let _ = backend.shutdown(Shutdown::Both);
                    break;
                }
                b2c_total += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = client.shutdown(Shutdown::Both);
                break;
            }
        }
    }

    let c2b_total = c2b_handle.join().unwrap_or(0);
    let mut m = shared.metrics.lock().unwrap();
    m.bytes_client_to_backend += c2b_total;
    m.bytes_backend_to_client += b2c_total;
}

fn spawn_splice(mut client_r: TcpStream, mut backend_w: TcpStream) -> io::Result<JoinHandle<u64>> {
    thread::Builder::new().spawn(move || {
        let mut total = 0u64;
        let mut buf = [0u8; 16_384];
        loop {
            match client_r.read(&mut buf) {
                Ok(0) => {
                    let _ = backend_w.shutdown(Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    if backend_w.write_all(&buf[..n]).is_err() {
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                    total += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = backend_w.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
        total
    })
}

/// Forward a raw TCP connection to a GLB peer proxy node verbatim (useful when a
/// draining primary hands off a newly arriving connection to its secondary).
/// Returns an I/O error if connection or upload setup fails. After setup, returns the
/// bytes fully forwarded (client to peer, peer to client), including on a copy error.
/// EOF half-closes the destination. A read, write, or half-close error shuts down both legs.
pub fn forward_raw_tcp_to_peer(
    client: TcpStream,
    peer_addr: SocketAddr,
    connect_timeout: Duration,
) -> io::Result<(u64, u64)> {
    let peer = TcpStream::connect_timeout(&peer_addr, connect_timeout)?;
    forward_connected_to_peer(client, peer)
}

fn forward_connected_to_peer(client: TcpStream, peer: TcpStream) -> io::Result<(u64, u64)> {
    let _ = client.set_nodelay(true);
    let _ = peer.set_nodelay(true);

    let c_r = client.try_clone()?;
    let p_w = peer.try_clone()?;
    let upload = thread::Builder::new().spawn(move || copy_raw_tcp(&c_r, &p_w))?;
    let download = copy_raw_tcp(&peer, &client);
    Ok((upload.join().unwrap_or(0), download))
}

fn copy_raw_tcp(mut source: &TcpStream, mut destination: &TcpStream) -> u64 {
    let mut total = 0;
    let mut buf = [0; 16_384];
    loop {
        match source.read(&mut buf) {
            Ok(0) => {
                if destination.shutdown(Shutdown::Write).is_ok() {
                    return total;
                }
                break;
            }
            Ok(n) => {
                if destination.write_all(&buf[..n]).is_err() {
                    break;
                }
                total += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = source.shutdown(Shutdown::Both);
    let _ = destination.shutdown(Shutdown::Both);
    total
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// Bounds a hang only; no assertion depends on anything finishing sooner.
    const HANG: Duration = Duration::from_secs(60);

    struct WatchedHandler {
        handle: JoinHandle<()>,
        returned: mpsc::Receiver<()>,
    }

    impl WatchedHandler {
        fn join(self) {
            let returned = self.returned.recv_timeout(HANG);
            assert_ne!(
                returned,
                Err(mpsc::RecvTimeoutError::Timeout),
                "handler hung"
            );
            self.handle.join().expect("handler panicked");
            returned.unwrap();
        }
    }

    fn watch_handler(
        done: &mpsc::Sender<WatchedHandler>,
        conn: SniConnection,
        run: impl FnOnce(SniConnection) + Send + 'static,
    ) -> io::Result<()> {
        let (finished, returned) = mpsc::channel();
        let handle = conn.spawn_with(move |conn| {
            run(conn);
            let _ = finished.send(());
        })?;
        done.send(WatchedHandler { handle, returned }).unwrap();
        Ok(())
    }

    /// Fails the first connection's start and keeps its stream open until the accept loop ends.
    fn fail_first_handler(
        done: mpsc::Sender<WatchedHandler>,
    ) -> impl FnMut(SniConnection) -> io::Result<()> + Send + 'static {
        let mut held = Vec::new();
        move |conn| {
            if conn.conn_id == 1 {
                held.push(conn.client);
                return Err(io::Error::other("injected handler start failure"));
            }
            watch_handler(&done, conn, SniConnection::run)
        }
    }

    fn assert_closed(mut stream: &TcpStream) {
        stream.set_read_timeout(Some(HANG)).unwrap();
        let read = stream.read(&mut [0]).map_err(|e| e.kind());
        assert!(
            matches!(read, Ok(0) | Err(io::ErrorKind::ConnectionReset)),
            "{read:?}"
        );
    }

    fn accept_before_hang(listener: &TcpListener) -> TcpStream {
        listener.set_nonblocking(true).unwrap();
        let mut fds = [PollFd::new(listener, PollFlags::IN)];
        assert_eq!(poll(&mut fds, Some(&HANG.try_into().unwrap())).unwrap(), 1);
        let (stream, _) = listener.accept().expect("connection ready");
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(HANG)).unwrap();
        stream
    }

    fn proxy_config() -> SniProxyConfig {
        SniProxyConfig {
            hello_read_timeout: HANG,
            backend_connect_timeout: HANG,
            ..Default::default()
        }
    }

    fn drain_before_hang(proxy: &mut SniProxyServer, timeout: Duration) -> DrainReport {
        let addr = proxy.local_addr();
        thread::scope(|scope| {
            let (done, returned) = mpsc::channel();
            scope.spawn(move || {
                if returned.recv_timeout(HANG) == Err(mpsc::RecvTimeoutError::Timeout) {
                    // Rescue a broken wake so the test can join the accept thread and fail.
                    let _ = TcpStream::connect_timeout(&addr, HANG);
                    panic!("drain hung");
                }
            });
            let report = proxy.begin_drain(timeout);
            let _ = done.send(());
            report
        })
    }

    #[test]
    fn zero_timeout_drain_joins_idle_accept_without_a_client() {
        let mut proxy =
            SniProxyServer::start(proxy_config(), Arc::new(InMemorySniDirectory::default()))
                .unwrap();
        let report = drain_before_hang(&mut proxy, Duration::ZERO);
        assert!(proxy.accept_thread.is_none());
        assert!(proxy.shared.active.lock().unwrap().accept_stopped);
        assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 0));
        assert_eq!(proxy.metrics(), SniProxyMetrics::default());
    }

    #[test]
    fn zero_timeout_drain_reaps_just_accepted_client() {
        let (started, handler) = mpsc::channel();
        let mut proxy = SniProxyServer::start_with_spawn(
            proxy_config(),
            Arc::new(InMemorySniDirectory::default()),
            move |conn| watch_handler(&started, conn, SniConnection::run),
        )
        .unwrap();
        let _idle_client = TcpStream::connect(proxy.local_addr()).unwrap();
        let handler = handler.recv_timeout(HANG).unwrap();
        let report = drain_before_hang(&mut proxy, Duration::ZERO);
        handler.join();
        assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 1));
        assert_eq!(proxy.active_connections(), 0);
        assert_eq!(proxy.metrics().connections_sni_parse_failed, 1);
    }

    #[test]
    fn handler_start_failure_closes_client_and_leaves_nothing_to_drain() {
        let mut proxy = SniProxyServer::start_with_spawn(
            proxy_config(),
            Arc::new(InMemorySniDirectory::default()),
            fail_first_handler(mpsc::channel().0),
        )
        .unwrap();
        // The accept loop counts and unregisters before it shuts the socket down.
        assert_closed(&TcpStream::connect(proxy.local_addr()).unwrap());
        assert_eq!(proxy.active_connections(), 0);
        assert_eq!(
            proxy.metrics(),
            SniProxyMetrics {
                connections_accepted: 1,
                connections_handler_start_failed: 1,
                ..Default::default()
            }
        );
        let report = drain_before_hang(&mut proxy, HANG);
        assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 0));
    }

    #[test]
    fn next_connection_routes_after_handler_start_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let directory = Arc::new(InMemorySniDirectory::default());
        directory.insert(
            "app.example",
            SniTarget {
                job_id: JobId::new(1, 1),
                backend_addr: listener.local_addr().unwrap(),
            },
        );
        let (done, handler_done) = mpsc::channel();
        let mut proxy =
            SniProxyServer::start_with_spawn(proxy_config(), directory, fail_first_handler(done))
                .unwrap();
        assert_closed(&TcpStream::connect(proxy.local_addr()).unwrap());

        let mut client = TcpStream::connect(proxy.local_addr()).unwrap();
        client.set_read_timeout(Some(HANG)).unwrap();
        let hello = build_tls_client_hello("app.example", 0, 0);
        client.write_all(&hello).unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let mut backend = accept_before_hang(&listener);
        let mut received = Vec::new();
        backend.read_to_end(&mut received).unwrap();
        let (header, len) = ProxyV2Header::decode(&received).unwrap();
        assert_eq!(header.src_addr, Some(client.local_addr().unwrap()));
        assert_eq!(&received[len..], hello);
        assert_eq!(proxy.metrics().connections_routed, 1);
        assert_eq!(proxy.active_connections(), 1);
        backend.write_all(b"ok").unwrap();
        drop(backend);
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"ok");

        handler_done.recv_timeout(HANG).unwrap().join();
        assert_eq!(proxy.active_connections(), 0);
        let metrics = proxy.metrics();
        assert_eq!(metrics.connections_accepted, 2);
        assert_eq!(metrics.connections_handler_start_failed, 1);
        assert_eq!(drain_before_hang(&mut proxy, HANG).forcibly_reset, 0);
    }

    struct InnerFailureTest {
        proxy: SniProxyServer,
        listener: TcpListener,
        done: mpsc::Receiver<WatchedHandler>,
        hello: Vec<u8>,
        // Duplicates of both sockets, alive across the peers' close checks.
        _held: mpsc::Receiver<TcpStream>,
    }

    impl InnerFailureTest {
        fn start(
            first: impl FnOnce(SniConnection, mpsc::Sender<TcpStream>) + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let directory = Arc::new(InMemorySniDirectory::default());
            directory.insert(
                "app.example",
                SniTarget {
                    job_id: JobId::new(1, 1),
                    backend_addr: listener.local_addr().unwrap(),
                },
            );
            let (done, handler_done) = mpsc::channel();
            let (hold, held) = mpsc::channel();
            let mut first = Some((first, hold));
            let proxy = SniProxyServer::start_with_spawn(proxy_config(), directory, move |conn| {
                let failure = first.take();
                watch_handler(&done, conn, move |conn| match failure {
                    Some((fail, hold)) => fail(conn, hold),
                    None => conn.run(),
                })
            })
            .unwrap();
            Self {
                proxy,
                listener,
                done: handler_done,
                hello: build_tls_client_hello("app.example", 0, 0),
                _held: held,
            }
        }

        fn connect(&self) -> (TcpStream, TcpStream) {
            let mut client = TcpStream::connect(self.proxy.local_addr()).unwrap();
            client.set_read_timeout(Some(HANG)).unwrap();
            client.write_all(&self.hello).unwrap();
            (client, accept_before_hang(&self.listener))
        }

        fn assert_forwarded_hello(&self, client: &TcpStream, backend: &mut TcpStream) {
            let mut expected =
                ProxyV2Header::proxy(client.local_addr().unwrap(), self.proxy.local_addr())
                    .unwrap()
                    .encode();
            expected.extend_from_slice(&self.hello);
            let mut received = vec![0; expected.len()];
            backend.read_exact(&mut received).unwrap();
            assert_eq!(received, expected);
        }

        fn assert_handler_returned(&self) {
            self.done.recv_timeout(HANG).unwrap().join();
            assert_eq!(self.proxy.active_connections(), 0);
        }

        fn after_backend_registration_failure() -> Self {
            let test = Self::start(|conn, hold| {
                hold.send(conn.client.try_clone().expect("duplicate client"))
                    .unwrap();
                handle_sni_connection(
                    conn,
                    move |backend| {
                        // A failed duplicate must not pass for the injected failure.
                        hold.send(backend.try_clone().expect("duplicate backend"))
                            .unwrap();
                        Err(io::Error::other("injected backend clone failure"))
                    },
                    spawn_splice,
                )
            });
            let (client, backend) = test.connect();
            // The backend stays silent. Even a single byte of the PROXY header fails this read.
            assert_closed(&backend);
            assert_closed(&client);
            test.assert_handler_returned();
            assert_eq!(
                test.proxy.metrics(),
                SniProxyMetrics {
                    connections_accepted: 1,
                    connections_backend_registration_failed: 1,
                    ..Default::default()
                }
            );
            test
        }
    }

    #[test]
    fn backend_registration_failure_closes_both_legs_before_forwarding() {
        let mut test = InnerFailureTest::after_backend_registration_failure();
        let report = drain_before_hang(&mut test.proxy, HANG);
        assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 0));
    }

    #[test]
    fn forced_drain_ends_next_silent_backend_after_registration_failure() {
        let mut test = InnerFailureTest::after_backend_registration_failure();
        let (client, mut backend) = test.connect();
        test.assert_forwarded_hello(&client, &mut backend);
        client.shutdown(Shutdown::Write).unwrap();
        // Wait for the upload splice's FIN, keeping the backend write side open through join.
        assert_eq!(backend.read(&mut [0]).unwrap(), 0);
        let report = drain_before_hang(&mut test.proxy, Duration::ZERO);
        assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 1));
        test.assert_handler_returned();
        assert_closed(&client);
    }

    #[derive(Clone, Copy, PartialEq)]
    enum SpliceFailure {
        ClientClone,
        BackendClone,
        ThreadStart,
    }

    #[test]
    fn splice_client_clone_failure_closes_both_legs_counts_hello_and_allows_next_route() {
        assert_splice_failure(SpliceFailure::ClientClone);
    }

    #[test]
    fn splice_backend_clone_failure_closes_both_legs_counts_hello_and_allows_next_route() {
        assert_splice_failure(SpliceFailure::BackendClone);
    }

    #[test]
    fn splice_start_failure_closes_both_legs_counts_hello_and_allows_next_route() {
        assert_splice_failure(SpliceFailure::ThreadStart);
    }

    fn assert_splice_failure(failure: SpliceFailure) {
        let mut test = InnerFailureTest::start(move |conn, hold| {
            hold.send(conn.client.try_clone().expect("duplicate client"))
                .unwrap();
            let mut registration = true;
            let client_addr = conn.client_addr;
            handle_sni_connection(
                conn,
                |socket| {
                    if registration {
                        registration = false;
                        hold.send(socket.try_clone().expect("duplicate backend"))
                            .unwrap();
                    } else {
                        let stage = if socket.peer_addr().unwrap() == client_addr {
                            SpliceFailure::ClientClone
                        } else {
                            SpliceFailure::BackendClone
                        };
                        if stage == failure {
                            return Err(io::Error::other("injected splice clone failure"));
                        }
                    }
                    Ok(socket.try_clone().expect("uninjected clone must succeed"))
                },
                |_, _| {
                    assert!(
                        failure == SpliceFailure::ThreadStart,
                        "expected clone failure"
                    );
                    Err(io::Error::other("injected splice start failure"))
                },
            )
        });
        let (client, mut backend) = test.connect();
        test.assert_forwarded_hello(&client, &mut backend);
        assert_closed(&backend);
        assert_closed(&client);
        test.assert_handler_returned();
        assert_eq!(
            test.proxy.metrics(),
            SniProxyMetrics {
                connections_accepted: 1,
                connections_routed: 1,
                connections_splice_start_failed: 1,
                bytes_client_to_backend: test.hello.len() as u64,
                ..Default::default()
            }
        );

        let (mut client, mut backend) = test.connect();
        test.assert_forwarded_hello(&client, &mut backend);
        client.write_all(b"up").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut upload = Vec::new();
        backend.read_to_end(&mut upload).unwrap();
        assert_eq!(upload, b"up");
        backend.write_all(b"down").unwrap();
        backend.shutdown(Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"down");
        test.assert_handler_returned();
        assert_eq!(
            test.proxy.metrics(),
            SniProxyMetrics {
                connections_accepted: 2,
                connections_routed: 2,
                connections_splice_start_failed: 1,
                bytes_client_to_backend: 2 * test.hello.len() as u64 + 2,
                bytes_backend_to_client: 4,
                ..Default::default()
            }
        );
        assert_eq!(drain_before_hang(&mut test.proxy, HANG).forcibly_reset, 0);
    }

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect_timeout(&listener.local_addr().unwrap(), HANG).unwrap();
        (stream, accept_before_hang(&listener))
    }

    fn with_peer_forward(
        client_timeout: Option<Duration>,
        check: impl FnOnce(TcpStream, TcpStream, mpsc::Receiver<(u64, u64)>),
    ) {
        let (client_leg, mut client) = tcp_pair();
        let (peer_leg, peer) = tcp_pair();
        client_leg.set_read_timeout(client_timeout).unwrap();
        // Queue bytes before starting even the upload with a short read timeout.
        client.write_all(b"up").unwrap();
        let client_copy = client_leg.try_clone().expect("duplicate client");
        let peer_copy = peer_leg.try_clone().expect("duplicate peer");
        // Keep both originals through the close checks. Dropping the external
        // endpoints on a failed check also releases the scoped forwarding thread.
        thread::scope(|scope| {
            let (done, result) = mpsc::channel();
            scope.spawn(move || {
                let counts = forward_connected_to_peer(client_copy, peer_copy).unwrap();
                let _ = done.send(counts);
            });
            check(client, peer, result);
        });
    }

    #[test]
    fn peer_forward_client_read_timeout_closes_waiting_peer() {
        with_peer_forward(
            Some(Duration::from_millis(25)),
            |client, mut peer, result| {
                let mut up = [0; 2];
                peer.read_exact(&mut up).unwrap();
                assert_eq!(&up, b"up");
                assert_closed(&peer);
                assert_closed(&client);
                assert_eq!(result.recv_timeout(HANG).unwrap(), (2, 0));
                let _ = peer.write_all(b"reply after EOF");
            },
        );
    }

    #[test]
    fn peer_forward_reset_closes_idle_client() {
        with_peer_forward(None, |client, mut peer, result| {
            let mut up = [0; 2];
            peer.read_exact(&mut up).unwrap();
            assert_eq!(&up, b"up");
            peer.write_all(b"down").unwrap();
            let mut down = [0; 4];
            (&client).read_exact(&mut down).unwrap();
            assert_eq!(&down, b"down");
            socket2::SockRef::from(&peer)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
            drop(peer);
            assert_closed(&client);
            assert_eq!(result.recv_timeout(HANG).unwrap(), (2, 4));
        });
    }

    #[test]
    fn peer_forward_preserves_half_close_and_reply() {
        with_peer_forward(None, |mut client, mut peer, result| {
            client.shutdown(Shutdown::Write).unwrap();
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"up");
            peer.write_all(b"reply").unwrap();
            peer.shutdown(Shutdown::Write).unwrap();
            bytes.clear();
            client.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"reply");
            assert_eq!(result.recv_timeout(HANG).unwrap(), (2, 5));
        });
    }

    #[test]
    fn incremental_sni_handles_pq_client_hello_byte_by_byte_and_multi_record() {
        let wire = build_tls_client_hello("App.Sandbox-42.rvisor.dev", 1900, 900);
        assert!(wire.len() > 2_000, "PQ ClientHello should exceed 2 KiB");

        for len in 0..wire.len() {
            let status = parse_client_hello_sni(&wire[..len]);
            assert_eq!(status, SniParseStatus::NeedMoreBytes, "failed at len={len}");
        }
        assert_eq!(
            parse_client_hello_sni(&wire),
            SniParseStatus::Found("app.sandbox-42.rvisor.dev".to_owned())
        );
    }

    #[test]
    fn proxy_v2_ipv4_and_ipv6_roundtrip() {
        let v4 = ProxyV2Header::proxy(
            "203.0.113.7:54321".parse().unwrap(),
            "198.51.100.1:443".parse().unwrap(),
        )
        .unwrap();
        let raw4 = v4.encode();
        assert_eq!(raw4.len(), 28);
        assert_eq!(&raw4[..12], &PROXY_V2_SIGNATURE);
        assert_eq!(ProxyV2Header::decode(&raw4).unwrap(), (v4, 28));

        let v6 = ProxyV2Header::proxy(
            "[2001:db8::1]:12345".parse().unwrap(),
            "[2001:db8::2]:443".parse().unwrap(),
        )
        .unwrap();
        let raw6 = v6.encode();
        assert_eq!(raw6.len(), 52);
        assert_eq!(ProxyV2Header::decode(&raw6).unwrap(), (v6, 52));
    }

    #[test]
    fn glb_consistent_hash_ring_selects_distinct_primary_secondary_and_drains() {
        let nodes = vec![
            ProxyNode {
                node_id: "edge-a".into(),
                addr: "127.0.0.1:10001".parse().unwrap(),
                draining: false,
            },
            ProxyNode {
                node_id: "edge-b".into(),
                addr: "127.0.0.1:10002".parse().unwrap(),
                draining: false,
            },
            ProxyNode {
                node_id: "edge-c".into(),
                addr: "127.0.0.1:10003".parse().unwrap(),
                draining: false,
            },
        ];
        let mut ring = ConsistentHashRing::new(nodes, 128);
        let flow = b"203.0.113.10:50000->198.51.100.1:443";
        let (pri, sec) = ring.select_primary_secondary(flow).unwrap();
        let sec = sec.expect("secondary must exist with 3 nodes");
        assert_ne!(pri.node_id, sec.node_id);

        assert_eq!(
            ring.glb_decide(flow, &pri.node_id, false),
            GlbDecision::HandleLocally
        );
        assert_eq!(
            ring.glb_decide(flow, &sec.node_id, false),
            GlbDecision::ForwardToPeer(pri.clone())
        );

        // Drain primary: primary forwards new flows to secondary, while existing flows stay local!
        ring.set_draining(&pri.node_id, true);
        assert_eq!(
            ring.glb_decide(flow, &pri.node_id, true),
            GlbDecision::HandleLocally
        );
        assert_eq!(
            ring.glb_decide(flow, &pri.node_id, false),
            GlbDecision::ForwardToPeer(sec.clone())
        );
        assert_eq!(
            ring.glb_decide(flow, &sec.node_id, false),
            GlbDecision::HandleLocally
        );
    }
}
