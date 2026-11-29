//! Streaming TLS ClientHello SNI extraction, HAProxy PROXY protocol v2 encoding/decoding,
//! and a zero-copy `PrefixedStream` wrapper for handing buffered bytes into `tokio-rustls`.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Exact 12-byte HAProxy PROXY protocol v2 binary signature.
pub const PROXY_V2_SIGNATURE: [u8; 12] = [
    0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
];

/// Default maximum bytes buffered while extracting SNI from a TLS ClientHello.
pub const MAX_CLIENT_HELLO_BYTES: usize = 16 * 1024;

/// Incremental SNI parsing status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SniStatus {
    NeedMoreBytes,
    Found(String),
    NoSni,
    Invalid(&'static str),
}

/// Incrementally parse a TLS ClientHello across one or more TLS 0x16 records.
pub fn parse_client_hello_sni(raw_wire: &[u8]) -> SniStatus {
    let mut offset = 0usize;
    let mut handshake = Vec::new();
    let mut expected_total: Option<usize> = None;

    loop {
        if let Some(total) = expected_total
            && handshake.len() >= total
        {
            break;
        }
        if raw_wire.len().saturating_sub(offset) < 5 {
            return SniStatus::NeedMoreBytes;
        }
        if raw_wire[offset] != 0x16 {
            return SniStatus::Invalid("not TLS handshake record");
        }
        let ver_major = raw_wire[offset + 1];
        let ver_minor = raw_wire[offset + 2];
        if ver_major != 0x03 || ver_minor > 0x04 {
            return SniStatus::Invalid("unsupported TLS record version");
        }
        let rec_len = u16::from_be_bytes([raw_wire[offset + 3], raw_wire[offset + 4]]) as usize;
        if rec_len == 0 || rec_len > 16_384 {
            return SniStatus::Invalid("invalid TLS record length");
        }
        let rec_start = offset + 5;
        let rec_end = rec_start + rec_len;
        if raw_wire.len() < rec_end {
            if handshake.is_empty() && raw_wire.len() > rec_start && raw_wire[rec_start] != 0x01 {
                return SniStatus::Invalid("first handshake message is not ClientHello");
            }
            return SniStatus::NeedMoreBytes;
        }
        handshake.extend_from_slice(&raw_wire[rec_start..rec_end]);
        offset = rec_end;

        if expected_total.is_none() && handshake.len() >= 4 {
            if handshake[0] != 0x01 {
                return SniStatus::Invalid("not ClientHello");
            }
            let hello_len = ((handshake[1] as usize) << 16)
                | ((handshake[2] as usize) << 8)
                | (handshake[3] as usize);
            expected_total = Some(4 + hello_len);
        }
    }

    let total = expected_total.unwrap_or(0);
    if handshake.len() < total || total < 4 {
        return SniStatus::NeedMoreBytes;
    }
    parse_hello_body(&handshake[4..total])
}

fn parse_hello_body(body: &[u8]) -> SniStatus {
    if body.len() < 35 {
        return SniStatus::Invalid("truncated ClientHello");
    }
    let mut pos = 34usize;

    let sid_len = body[pos] as usize;
    pos += 1;
    if pos + sid_len > body.len() {
        return SniStatus::Invalid("truncated session id");
    }
    pos += sid_len;

    if pos + 2 > body.len() {
        return SniStatus::Invalid("truncated cipher suites");
    }
    let cs_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    if cs_len == 0 || !cs_len.is_multiple_of(2) || pos + cs_len > body.len() {
        return SniStatus::Invalid("invalid cipher suites");
    }
    pos += cs_len;

    if pos + 1 > body.len() {
        return SniStatus::Invalid("truncated compression methods");
    }
    let comp_len = body[pos] as usize;
    pos += 1;
    if comp_len == 0 || pos + comp_len > body.len() {
        return SniStatus::Invalid("invalid compression methods");
    }
    pos += comp_len;

    if pos == body.len() {
        return SniStatus::NoSni;
    }
    if pos + 2 > body.len() {
        return SniStatus::Invalid("truncated extensions length");
    }
    let ext_total = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    if pos + ext_total > body.len() {
        return SniStatus::Invalid("truncated extensions");
    }
    let ext_end = pos + ext_total;

    while pos < ext_end {
        if pos + 4 > ext_end {
            return SniStatus::Invalid("truncated extension header");
        }
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > ext_end {
            return SniStatus::Invalid("truncated extension body");
        }
        let ext_data = &body[pos..pos + ext_len];
        pos += ext_len;

        if ext_type == 0x0000 {
            if ext_data.len() < 2 {
                return SniStatus::Invalid("truncated SNI list");
            }
            let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
            if 2 + list_len > ext_data.len() {
                return SniStatus::Invalid("truncated SNI list entries");
            }
            let mut p = 2;
            let end = 2 + list_len;
            while p < end {
                if p + 3 > end {
                    return SniStatus::Invalid("truncated SNI entry");
                }
                let name_type = ext_data[p];
                let name_len = u16::from_be_bytes([ext_data[p + 1], ext_data[p + 2]]) as usize;
                p += 3;
                if p + name_len > end {
                    return SniStatus::Invalid("truncated SNI name");
                }
                if name_type == 0x00 {
                    let Ok(s) = std::str::from_utf8(&ext_data[p..p + name_len]) else {
                        return SniStatus::Invalid("non-utf8 SNI");
                    };
                    if s.is_empty() || !s.is_ascii() {
                        return SniStatus::Invalid("invalid SNI hostname");
                    }
                    return SniStatus::Found(s.to_ascii_lowercase());
                }
                p += name_len;
            }
        }
    }
    SniStatus::NoSni
}

/// Async read from `stream` until the ClientHello SNI is parsed, returning `(sni, raw_buffered_bytes)`.
pub async fn read_client_hello_sni_async(stream: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    loop {
        let cap = MAX_CLIENT_HELLO_BYTES.saturating_sub(raw.len());
        if cap == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ClientHello exceeded max bytes",
            ));
        }
        let to_read = cap.min(tmp.len());
        let n = stream.read(&mut tmp[..to_read]).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before ClientHello SNI",
            ));
        }
        raw.extend_from_slice(&tmp[..n]);
        match parse_client_hello_sni(&raw) {
            SniStatus::Found(sni) => return Ok((sni, raw)),
            SniStatus::NeedMoreBytes => continue,
            SniStatus::NoSni => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ClientHello missing SNI extension",
                ));
            }
            SniStatus::Invalid(msg) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
            }
        }
    }
}

/// Encode a compliant HAProxy PROXY protocol v2 binary header carrying `(src, dst)`.
pub fn encode_proxy_v2(src: SocketAddr, dst: SocketAddr) -> io::Result<Vec<u8>> {
    match (src, dst) {
        (SocketAddr::V4(s), SocketAddr::V4(d)) => {
            let mut out = Vec::with_capacity(28);
            out.extend_from_slice(&PROXY_V2_SIGNATURE);
            out.push(0x21); // v2 | PROXY
            out.push(0x11); // AF_INET | STREAM
            out.extend_from_slice(&12u16.to_be_bytes());
            out.extend_from_slice(&s.ip().octets());
            out.extend_from_slice(&d.ip().octets());
            out.extend_from_slice(&s.port().to_be_bytes());
            out.extend_from_slice(&d.port().to_be_bytes());
            Ok(out)
        }
        (SocketAddr::V6(s), SocketAddr::V6(d)) => {
            let mut out = Vec::with_capacity(52);
            out.extend_from_slice(&PROXY_V2_SIGNATURE);
            out.push(0x21); // v2 | PROXY
            out.push(0x21); // AF_INET6 | STREAM
            out.extend_from_slice(&36u16.to_be_bytes());
            out.extend_from_slice(&s.ip().octets());
            out.extend_from_slice(&d.ip().octets());
            out.extend_from_slice(&s.port().to_be_bytes());
            out.extend_from_slice(&d.port().to_be_bytes());
            Ok(out)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "mismatched IPv4/IPv6 in PROXY v2",
        )),
    }
}

/// Decode a PROXY protocol v2 header from an async `TcpStream`, returning `(src_addr, dst_addr)`.
pub async fn read_proxy_v2_async(stream: &mut TcpStream) -> io::Result<(SocketAddr, SocketAddr)> {
    let mut fixed = [0u8; 16];
    stream.read_exact(&mut fixed).await?;
    if fixed[0..12] != PROXY_V2_SIGNATURE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PROXY v2 signature",
        ));
    }
    if fixed[12] >> 4 != 0x2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported PROXY protocol version",
        ));
    }
    let fam_proto = fixed[13];
    let payload_len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload).await?;

    match fam_proto {
        0x11 => {
            if payload.len() < 12 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated IPv4 PROXY v2",
                ));
            }
            let src_ip = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
            let dst_ip = Ipv4Addr::new(payload[4], payload[5], payload[6], payload[7]);
            let src_port = u16::from_be_bytes([payload[8], payload[9]]);
            let dst_port = u16::from_be_bytes([payload[10], payload[11]]);
            Ok((
                SocketAddr::new(IpAddr::V4(src_ip), src_port),
                SocketAddr::new(IpAddr::V4(dst_ip), dst_port),
            ))
        }
        0x21 => {
            if payload.len() < 36 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated IPv6 PROXY v2",
                ));
            }
            let src_octets: [u8; 16] = payload[0..16].try_into().unwrap();
            let dst_octets: [u8; 16] = payload[16..32].try_into().unwrap();
            let src_port = u16::from_be_bytes([payload[32], payload[33]]);
            let dst_port = u16::from_be_bytes([payload[34], payload[35]]);
            Ok((
                SocketAddr::new(IpAddr::V6(Ipv6Addr::from(src_octets)), src_port),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::from(dst_octets)), dst_port),
            ))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported PROXY v2 family/proto",
        )),
    }
}

/// Async stream wrapper that yields any buffered prefix bytes before reading from `inner`.
pub struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let remaining = &self.prefix[self.pos..];
            let take = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..take]);
            self.pos += take;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
