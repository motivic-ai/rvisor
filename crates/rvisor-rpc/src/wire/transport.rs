//! Non-blocking `mio` plaintext TCP, Unix domain socket, and `rustls` TLS 1.3 transport.

use std::io::{self, ErrorKind, Read, Write};
use std::sync::Arc;

use mio::net::TcpStream as MioTcpStream;
#[cfg(unix)]
use mio::net::UnixStream as MioUnixStream;
use mio::{Interest, Registry, Token};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{
    ClientConfig, ClientConnection, ConnectionCommon, RootCertStore, ServerConfig, ServerConnection,
};

use super::frame::{FRAME_HEADER_LEN, MAX_HARD_FRAME_PAYLOAD, RpcError, StatusCode};

/// Build a `rustls::ClientConfig` trusting the provided PEM CA certificate (`ring` provider).
pub fn build_client_tls_config(ca_cert_pem: &[u8]) -> Result<Arc<ClientConfig>, RpcError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca_cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse ca cert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            "no certificates found in CA PEM",
        ));
    }
    for c in certs {
        roots
            .add(c)
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("add root cert: {e}")))?;
    }
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("tls versions: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Build a `rustls::ServerConfig` from PEM certificate chain & private key (`ring` provider, TLS 1.3 only).
pub fn build_server_tls_config(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<ServerConfig>, RpcError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse server cert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            "no certificates found in server PEM",
        ));
    }
    let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse server key PEM: {e}")))?;
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("tls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("server tls cert/key: {e}")))?;
    Ok(Arc::new(cfg))
}

/// Contiguous outbound byte buffer (zero `VecDeque` ring-wrap splits, single `write()` syscall
/// per frame, `memcpy` fast path on `extend_from_slice`).
#[derive(Default)]
pub struct OutBuf {
    buf: Vec<u8>,
    pos: usize,
}

impl OutBuf {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            pos: 0,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    #[inline]
    pub fn push_slice(&mut self, data: &[u8]) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn consume(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n).min(self.buf.len());
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= 65536 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }
}

/// Default per-tick read cap for non-blocking `mio` loops (`256 KiB`) before framing
/// validation runs. Connections negotiating a larger `max_message_bytes` adaptively
/// raise their per-tick read budget up to `min(max_message_bytes, 4 MiB)` (or an
/// explicit config override) so multi-megabyte frames ingest in a single poll tick.
pub const MAX_READ_BYTES_PER_TICK: usize = 256 * 1024;
/// Upper bound for automatic per-tick read budget scaling (`4 MiB`).
pub const ADAPTIVE_READ_CAP_CEILING: usize = 4 * 1024 * 1024;

/// Compute the effective per-tick read budget given a configured floor and negotiated
/// `max_message_bytes`.
#[inline]
pub fn effective_read_cap_per_tick(configured_cap: usize, negotiated_max_msg: usize) -> usize {
    let base = if configured_cap == 0 {
        MAX_READ_BYTES_PER_TICK
    } else {
        configured_cap
    };
    let adaptive = negotiated_max_msg
        .saturating_add(FRAME_HEADER_LEN)
        .min(ADAPTIVE_READ_CAP_CEILING);
    base.max(adaptive)
        .min((MAX_HARD_FRAME_PAYLOAD as usize).saturating_add(FRAME_HEADER_LEN))
}

/// Non-blocking plaintext TCP, Unix domain socket, or TLS 1.3 transport driven by `mio::Poll`.
pub enum MioTransport {
    Plain(MioTcpStream),
    #[cfg(unix)]
    PlainUnix(MioUnixStream),
    TlsClient(MioTcpStream, Box<ClientConnection>),
    TlsServer(MioTcpStream, Box<ServerConnection>),
}

impl MioTransport {
    pub fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match self {
            Self::Plain(s) | Self::TlsClient(s, _) | Self::TlsServer(s, _) => {
                registry.register(s, token, interests)
            }
            #[cfg(unix)]
            Self::PlainUnix(u) => registry.register(u, token, interests),
        }
    }

    pub fn tcp_mut(&mut self) -> Option<&mut MioTcpStream> {
        match self {
            Self::Plain(s) | Self::TlsClient(s, _) | Self::TlsServer(s, _) => Some(s),
            #[cfg(unix)]
            Self::PlainUnix(_) => None,
        }
    }

    pub fn wants_write(&self, out_plain: &OutBuf) -> bool {
        match self {
            Self::Plain(_) => !out_plain.is_empty(),
            #[cfg(unix)]
            Self::PlainUnix(_) => !out_plain.is_empty(),
            Self::TlsClient(_, tls) => !out_plain.is_empty() || tls.wants_write(),
            Self::TlsServer(_, tls) => !out_plain.is_empty() || tls.wants_write(),
        }
    }

    /// Read available plaintext bytes into `dst` (bounded per tick). Returns `Ok(true)` on clean EOF.
    pub fn drive_read(&mut self, dst: &mut Vec<u8>) -> io::Result<bool> {
        self.drive_read_bounded(dst, MAX_READ_BYTES_PER_TICK)
            .map(|(eof, _)| eof)
    }

    /// Read up to `max_bytes` plaintext bytes into `dst`.
    /// Returns `Ok((eof, hit_cap))`: when `hit_cap` is `true`, the caller should re-poll
    /// immediately (zero timeout) after parsing frames so edge-triggered readers do not stall.
    pub fn drive_read_bounded(
        &mut self,
        dst: &mut Vec<u8>,
        max_bytes: usize,
    ) -> io::Result<(bool, bool)> {
        let cap = max_bytes.max(1);
        let mut scratch = [0u8; 65536];
        match self {
            Self::Plain(tcp) => drive_plain_read(tcp, dst, cap, &mut scratch),
            #[cfg(unix)]
            Self::PlainUnix(unix) => drive_plain_read(unix, dst, cap, &mut scratch),
            Self::TlsClient(tcp, tls) => drive_tls_read(tcp, &mut ***tls, dst, cap),
            Self::TlsServer(tcp, tls) => drive_tls_read(tcp, &mut ***tls, dst, cap),
        }
    }

    /// Flush queued plaintext bytes from `src` out to the underlying socket (encrypting via TLS if enabled).
    pub fn drive_write(&mut self, src: &mut OutBuf) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => drive_plain_write(tcp, src),
            #[cfg(unix)]
            Self::PlainUnix(unix) => drive_plain_write(unix, src),
            Self::TlsClient(tcp, tls) => drive_tls_write(tcp, &mut ***tls, src),
            Self::TlsServer(tcp, tls) => drive_tls_write(tcp, &mut ***tls, src),
        }
    }
}

fn drive_plain_read<R: Read>(
    stream: &mut R,
    dst: &mut Vec<u8>,
    cap: usize,
    scratch: &mut [u8],
) -> io::Result<(bool, bool)> {
    let mut total = 0usize;
    while total < cap {
        let want = (cap - total).min(scratch.len());
        match stream.read(&mut scratch[..want]) {
            Ok(0) => return Ok((true, false)),
            Ok(n) => {
                dst.extend_from_slice(&scratch[..n]);
                total += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok((false, false)),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok((false, true))
}

fn drive_plain_write<W: Write>(stream: &mut W, src: &mut OutBuf) -> io::Result<()> {
    while !src.is_empty() {
        match stream.write(src.as_slice()) {
            Ok(0) => {
                return Err(io::Error::new(ErrorKind::WriteZero, "socket write zero"));
            }
            Ok(n) => {
                src.consume(n);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn drive_tls_read<Side>(
    tcp: &mut MioTcpStream,
    tls: &mut ConnectionCommon<Side>,
    dst: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<(bool, bool)> {
    let mut eof = false;
    let mut total = 0usize;
    let mut scratch = [0u8; 65536];
    while total < max_bytes {
        let mut drained_any = false;
        while total < max_bytes {
            let want = (max_bytes - total).min(scratch.len());
            match tls.reader().read(&mut scratch[..want]) {
                Ok(0) => return Ok((true, false)),
                Ok(n) => {
                    dst.extend_from_slice(&scratch[..n]);
                    total += n;
                    drained_any = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok((true, false)),
                Err(e) => return Err(e),
            }
        }
        if total >= max_bytes {
            return Ok((false, true));
        }
        match tls.read_tls(tcp) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(_) => {
                tls.process_new_packets()
                    .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !drained_any {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    while total < max_bytes {
        let want = (max_bytes - total).min(scratch.len());
        match tls.reader().read(&mut scratch[..want]) {
            Ok(0) => return Ok((true, false)),
            Ok(n) => {
                dst.extend_from_slice(&scratch[..n]);
                total += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok((true, false)),
            Err(e) => return Err(e),
        }
    }
    Ok((eof, total >= max_bytes))
}

fn drive_tls_write<Side>(
    tcp: &mut MioTcpStream,
    tls: &mut ConnectionCommon<Side>,
    src: &mut OutBuf,
) -> io::Result<()> {
    loop {
        let mut fed_any = false;
        while !src.is_empty() && !tls.is_handshaking() {
            match tls.writer().write(src.as_slice()) {
                Ok(0) => break,
                Ok(n) => {
                    src.consume(n);
                    fed_any = true;
                }
                Err(e) => return Err(e),
            }
        }
        let mut would_block = false;
        let mut wrote_any = false;
        while tls.wants_write() {
            match tls.write_tls(tcp) {
                Ok(0) => {
                    return Err(io::Error::new(ErrorKind::WriteZero, "tls write zero"));
                }
                Ok(_) => wrote_any = true,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    would_block = true;
                    break;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if would_block || src.is_empty() || tls.is_handshaking() || (!fed_any && !wrote_any) {
            break Ok(());
        }
    }
}
