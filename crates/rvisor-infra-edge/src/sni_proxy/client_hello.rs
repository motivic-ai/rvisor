use std::fmt;
use std::io::{self, Read};
use std::net::TcpStream;
use std::time::{Duration, Instant};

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
