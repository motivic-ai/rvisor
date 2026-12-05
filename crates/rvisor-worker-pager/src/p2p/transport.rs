//! Shared length-prefixed TCP / TLS 1.3 mTLS framing helpers for P2P tracker and chunk seeder.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_infra_svid::{SvidRoleKind, extract_peer_svid};

use super::P2pError;
use super::proto::MAX_P2P_FRAME_BYTES;

/// Write a `u32` little-endian length-prefixed `"RVPS"` frame and flush.
pub(crate) fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> Result<(), P2pError> {
    if payload.len() > MAX_P2P_FRAME_BYTES {
        return Err(P2pError::Protocol(format!(
            "outbound frame length {} exceeds maximum {MAX_P2P_FRAME_BYTES}",
            payload.len()
        )));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| P2pError::Protocol("outbound frame length exceeds u32".into()))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

/// Read a `u32` little-endian length-prefixed `"RVPS"` frame, enforcing [`MAX_P2P_FRAME_BYTES`].
pub(crate) fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, P2pError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_P2P_FRAME_BYTES {
        return Err(P2pError::Protocol(format!(
            "inbound frame length {len} outside 1..={MAX_P2P_FRAME_BYTES}"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

/// Unified client stream supporting plain TCP or TLS 1.3 mTLS.
pub(crate) enum P2pClientStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for P2pClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for P2pClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

/// Unified server stream supporting plain TCP or TLS 1.3 mTLS.
pub(crate) enum P2pServerStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl Read for P2pServerStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for P2pServerStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

/// Dial a peer or tracker over TCP, optionally performing a bounded TLS 1.3 mTLS handshake.
pub(crate) fn connect_stream(
    addr: SocketAddr,
    timeout: Duration,
    tls: Option<&(Arc<ClientConfig>, ServerName<'static>)>,
) -> Result<P2pClientStream, P2pError> {
    if timeout.is_zero() {
        return Err(P2pError::InvalidConfig(
            "p2p client timeout must be non-zero".into(),
        ));
    }
    let deadline = Instant::now() + timeout;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_nodelay(true)?;
    match tls {
        Some((tls_config, server_name)) => {
            let mut conn = ClientConnection::new(Arc::clone(tls_config), server_name.clone())
                .map_err(|e| P2pError::Io(io::Error::other(e)))?;
            complete_client_handshake(&mut conn, &mut stream, deadline)?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            Ok(P2pClientStream::Tls(Box::new(StreamOwned::new(
                conn, stream,
            ))))
        }
        None => {
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            Ok(P2pClientStream::Plain(stream))
        }
    }
}

/// Accept a peer or tracker TCP connection, optionally completing a TLS 1.3 mTLS handshake and
/// verifying that the client SVID carries [`SvidRoleKind::Worker`].
pub(crate) fn accept_stream(
    mut stream: TcpStream,
    timeout: Duration,
    tls: Option<&Arc<ServerConfig>>,
) -> Result<P2pServerStream, P2pError> {
    stream.set_nodelay(true)?;
    let deadline = Instant::now() + timeout;
    match tls {
        Some(tls_config) => {
            let mut conn = ServerConnection::new(Arc::clone(tls_config))
                .map_err(|e| P2pError::Io(io::Error::other(e)))?;
            complete_server_handshake(&mut conn, &mut stream, deadline)?;
            let svid = extract_peer_svid(conn.peer_certificates())
                .map_err(|e| P2pError::Unauthorized(format!("failed to extract peer SVID: {e}")))?;
            let role = svid
                .role()
                .map_err(|e| P2pError::Unauthorized(format!("invalid peer SVID role: {e}")))?;
            if role.kind() != SvidRoleKind::Worker {
                return Err(P2pError::Unauthorized(format!(
                    "peer SVID role {:?} is not Worker",
                    role.kind()
                )));
            }
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            Ok(P2pServerStream::Tls(Box::new(StreamOwned::new(
                conn, stream,
            ))))
        }
        None => {
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            Ok(P2pServerStream::Plain(stream))
        }
    }
}

fn complete_client_handshake(
    conn: &mut ClientConnection,
    stream: &mut TcpStream,
    deadline: Instant,
) -> io::Result<()> {
    while conn.is_handshaking() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "p2p client TLS handshake timed out",
            ));
        }
        stream.set_read_timeout(Some(rem))?;
        stream.set_write_timeout(Some(rem))?;
        match conn.complete_io(stream) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during p2p client TLS handshake",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("p2p client TLS handshake timed out: {e}"),
                ));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn complete_server_handshake(
    conn: &mut ServerConnection,
    stream: &mut TcpStream,
    deadline: Instant,
) -> io::Result<()> {
    while conn.is_handshaking() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "p2p server TLS handshake timed out",
            ));
        }
        stream.set_read_timeout(Some(rem))?;
        stream.set_write_timeout(Some(rem))?;
        match conn.complete_io(stream) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during p2p server TLS handshake",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("p2p server TLS handshake timed out: {e}"),
                ));
            }
            Err(e) => {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(200).min(rem)));
                while conn.wants_write() {
                    match conn.write_tls(stream) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(we) if we.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = stream.flush();
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Map an unspecified listener address (`0.0.0.0:p` or `[::]:p`) to a loopback wake address.
pub(crate) fn wake_connect_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}

/// Bounded concurrent-connection permit released automatically on drop.
pub(crate) struct ConnPermit {
    active: Arc<AtomicUsize>,
}

impl ConnPermit {
    pub(crate) fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = active.load(Ordering::Acquire);
        loop {
            if cur >= max {
                return None;
            }
            match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}
