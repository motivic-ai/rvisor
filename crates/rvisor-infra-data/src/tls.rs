//! Single-owner buffered transport and TLS 1.3 mTLS handshake helpers for `rvisor-infra-data`.
//!
//! Each `RVDT` connection (`DataServer` handler thread, `DataClient`, and `RemoteRegionPool`
//! pooled connection) reads and writes sequentially on one owner without needing `try_clone()`
//! or a mutex. [`BufferedConn`] holds one stream plus its read and write buffers, keeping
//! zero-copy plaintext fast paths and preserving B1 complete-frame-gated pipelined flush
//! coalescing over both plaintext TCP/Unix and `rustls` TLS 1.3 connections.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;

use crate::error::DataError;

/// Default TLS SNI server name used when connecting to internal `rvisor-infra-data` peers.
///
/// `rvisor-infra-svid` authenticates peers via SPIFFE URI SANs and `PeerPolicy` rather than DNS
/// CN/SAN matching, while `rustls` still requires a syntactically valid [`ServerName`].
pub const DEFAULT_TLS_SERVER_NAME: &str = "rvisor-data.internal";

/// Default upper bound on a single TLS 1.3 handshake before timing out.
pub const DEFAULT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const ALERT_FLUSH_TIMEOUT: Duration = Duration::from_millis(200);
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Returns the default internal [`ServerName`] (`"rvisor-data.internal"`).
pub fn default_tls_server_name() -> ServerName<'static> {
    ServerName::try_from(DEFAULT_TLS_SERVER_NAME)
        .expect("DEFAULT_TLS_SERVER_NAME is a valid DNS name")
}

/// Parses a hostname or IP string into an owned [`ServerName`].
pub fn parse_tls_server_name(host: &str) -> Result<ServerName<'static>, DataError> {
    ServerName::try_from(host.to_owned())
        .map_err(|e| DataError::InvalidArgument(format!("invalid TLS server name '{host}': {e}")))
}

/// Stream capability hook for [`BufferedConn::has_pending_write`].
///
/// Plaintext sockets have no hidden userspace write buffer beyond `BufferedConn::wbuf`,
/// whereas `rustls` TLS streams may hold encrypted ciphertext inside `ConnectionCommon`
/// even after `BufferedConn::wbuf` has been drained (for example on writes `>= wcap`
/// that bypass `wbuf` or after partial `write_tls` / `EINTR`).
pub(crate) trait PendingWrite {
    fn wants_write(&self) -> bool {
        false
    }
}

/// Single-owner buffered bidirectional stream replacing split `BufReader<S>` + `BufWriter<S>`.
///
/// Eliminates `try_clone()` (which is impossible on `rustls` connection state and saves a file
/// descriptor on plaintext sockets too) while exposing [`Self::read_buffer`],
/// [`Self::consume_read`], and [`Self::has_pending_write`] for B1 pipelined burst coalescing.
pub(crate) struct BufferedConn<S> {
    stream: S,
    rbuf: Vec<u8>,
    rpos: usize,
    rlen: usize,
    wbuf: Vec<u8>,
    wcap: usize,
}

impl<S> BufferedConn<S> {
    pub(crate) fn new(stream: S, read_cap: usize, write_cap: usize) -> Self {
        let rcap = read_cap.max(4096);
        let wcap = write_cap.max(4096);
        Self {
            stream,
            rbuf: vec![0u8; rcap],
            rpos: 0,
            rlen: 0,
            wbuf: Vec::with_capacity(wcap),
            wcap,
        }
    }

    #[inline]
    pub(crate) fn get_ref(&self) -> &S {
        &self.stream
    }

    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    #[inline]
    pub(crate) fn read_buffer(&self) -> &[u8] {
        &self.rbuf[self.rpos..self.rlen]
    }

    #[inline]
    pub(crate) fn consume_read(&mut self, amt: usize) {
        self.rpos = (self.rpos + amt).min(self.rlen);
    }
}

impl<S: PendingWrite> BufferedConn<S> {
    /// Returns `true` if either `self.wbuf` or the underlying stream (e.g. `rustls`
    /// encrypted output buffer) still has unflushed bytes to write.
    #[inline]
    pub(crate) fn has_pending_write(&self) -> bool {
        !self.wbuf.is_empty() || self.stream.wants_write()
    }
}

impl<S: Write> BufferedConn<S> {
    fn flush_wbuf(&mut self) -> io::Result<()> {
        let mut written = 0usize;
        while written < self.wbuf.len() {
            match self.stream.write(&self.wbuf[written..]) {
                Ok(0) => {
                    self.wbuf.drain(..written);
                    return Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "failed to write buffered data to stream",
                    ));
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.wbuf.drain(..written);
                    return Err(e);
                }
            }
        }
        self.wbuf.clear();
        Ok(())
    }
}

impl<S: Read> Read for BufferedConn<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.rpos < self.rlen {
            let avail = self.rlen - self.rpos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.rbuf[self.rpos..self.rpos + n]);
            self.rpos += n;
            return Ok(n);
        }
        if buf.len() >= self.rbuf.len() {
            return self.stream.read(buf);
        }
        self.rpos = 0;
        self.rlen = 0;
        let n = self.stream.read(&mut self.rbuf)?;
        self.rlen = n;
        let copy = n.min(buf.len());
        buf[..copy].copy_from_slice(&self.rbuf[..copy]);
        self.rpos = copy;
        Ok(copy)
    }
}

impl<S: Write> Write for BufferedConn<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.wbuf.len() + buf.len() > self.wcap {
            self.flush_wbuf()?;
            if buf.len() >= self.wcap {
                return self.stream.write(buf);
            }
        }
        self.wbuf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_wbuf()?;
        self.stream.flush()
    }
}

fn flush_server_alerts(conn: &mut ServerConnection, stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while conn.wants_write() {
        match conn.write_tls(stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

fn flush_client_alerts(conn: &mut ClientConnection, stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while conn.wants_write() {
        match conn.write_tls(stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

/// Complete a server-side TLS 1.3 handshake with bounded timeout and shutdown interruption.
///
/// On any handshake failure (including plaintext clients, untrusted CAs, expired certificates,
/// or `PeerPolicy` rejection), any queued TLS alert is flushed before returning the error.
pub(crate) fn complete_server_handshake(
    tls_config: Arc<ServerConfig>,
    mut stream: TcpStream,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<StreamOwned<ServerConnection, TcpStream>, DataError> {
    let mut conn = ServerConnection::new(tls_config)
        .map_err(|e| DataError::Io(format!("TLS server connection init failed: {e}")))?;
    let poll_read = HANDSHAKE_POLL_INTERVAL.min(timeout);
    let _ = stream.set_read_timeout(Some(poll_read));
    let _ = stream.set_write_timeout(Some(timeout));
    let deadline = Instant::now() + timeout;

    while conn.is_handshaking() {
        if stop.load(Ordering::Relaxed) {
            conn.send_close_notify();
            flush_server_alerts(&mut conn, &mut stream);
            return Err(DataError::Draining(
                "server shutting down during TLS handshake".into(),
            ));
        }
        if Instant::now() >= deadline {
            flush_server_alerts(&mut conn, &mut stream);
            return Err(DataError::Timeout("TLS server handshake timed out".into()));
        }
        match conn.complete_io(&mut stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(DataError::Io("TLS server handshake EOF".into()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                flush_server_alerts(&mut conn, &mut stream);
                return Err(DataError::Io(format!("TLS server handshake failed: {e}")));
            }
        }
    }

    Ok(StreamOwned::new(conn, stream))
}

/// Complete a client-side TLS 1.3 handshake with a bounded overall timeout.
pub(crate) fn complete_client_handshake(
    tls_config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    mut stream: TcpStream,
    timeout: Duration,
) -> Result<StreamOwned<ClientConnection, TcpStream>, DataError> {
    let mut conn = ClientConnection::new(tls_config, server_name)
        .map_err(|e| DataError::Io(format!("TLS client connection init failed: {e}")))?;
    let deadline = Instant::now() + timeout;

    while conn.is_handshaking() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            flush_client_alerts(&mut conn, &mut stream);
            return Err(DataError::Timeout("TLS client handshake timed out".into()));
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let _ = stream.set_write_timeout(Some(remaining));
        match conn.complete_io(&mut stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(DataError::Io("TLS client handshake EOF".into()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                flush_client_alerts(&mut conn, &mut stream);
                return Err(DataError::Io(format!("TLS client handshake failed: {e}")));
            }
        }
    }

    Ok(StreamOwned::new(conn, stream))
}

/// Send a best-effort TLS `close_notify` alert and flush it on a server TLS stream.
pub(crate) fn shutdown_server_tls(stream: &mut StreamOwned<ServerConnection, TcpStream>) {
    stream.conn.send_close_notify();
    let _ = stream.sock.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while stream.conn.wants_write() {
        match stream.conn.write_tls(&mut stream.sock) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.sock.flush();
}

/// Send a best-effort TLS `close_notify` alert and flush it on a client TLS stream.
pub(crate) fn shutdown_client_tls(stream: &mut StreamOwned<ClientConnection, TcpStream>) {
    stream.conn.send_close_notify();
    let _ = stream.sock.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while stream.conn.wants_write() {
        match stream.conn.write_tls(&mut stream.sock) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.sock.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    struct MockTlsStream {
        pending_tls: Vec<u8>,
        flushed: Vec<u8>,
    }

    impl PendingWrite for MockTlsStream {
        fn wants_write(&self) -> bool {
            !self.pending_tls.is_empty()
        }
    }

    impl Write for MockTlsStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // Simulate rustls::Stream::write absorbing payload into internal ciphertext buffer
            // without flushing it to the socket yet.
            self.pending_tls.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed.append(&mut self.pending_tls);
            Ok(())
        }
    }

    #[test]
    fn buffered_conn_has_pending_write_tracks_inner_wants_write_on_large_bypass() {
        let mock = MockTlsStream {
            pending_tls: Vec::new(),
            flushed: Vec::new(),
        };
        let mut conn = BufferedConn::new(mock, 4096, 4096);
        assert!(!conn.has_pending_write());

        // Write >= wcap (4096) bypasses `wbuf` and writes directly into `stream`.
        let large = vec![0xABu8; 8192];
        conn.write_all(&large).expect("write_all");
        assert!(
            conn.wbuf.is_empty(),
            "large write should bypass BufferedConn::wbuf"
        );
        assert!(
            conn.has_pending_write(),
            "has_pending_write must be true when inner stream wants_write()"
        );

        conn.flush().expect("flush");
        assert!(!conn.has_pending_write());
        assert_eq!(conn.get_ref().flushed.len(), 8192);
    }

    #[test]
    fn complete_client_handshake_classifies_stalled_peer_as_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let _accept = std::thread::spawn(move || {
            let (_s, _) = listener.accept().expect("accept");
            // Hold socket open without sending ServerHello until test finishes.
            std::thread::sleep(Duration::from_millis(500));
        });

        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            rvisor_infra_svid::now_unix_secs(),
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");
        let role = rvisor_infra_svid::SvidRole::worker("us-west", "w1");
        let svid_id = rvisor_infra_svid::SvidId::from_role("rvisor.test", &role).expect("svid_id");
        let leaf = authority
            .issue_leaf(
                &svid_id,
                rvisor_infra_svid::now_unix_secs(),
                rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
            )
            .expect("leaf");
        let resolver = Arc::new(rvisor_infra_svid::RotatingSvidStore::new(&leaf).expect("store"));
        let client_cfg = rvisor_infra_svid::build_mtls_client_config(
            resolver,
            authority.trust_bundle_store(),
            rvisor_infra_svid::PeerPolicy::any_in_trust_domain("rvisor.test"),
        )
        .expect("client_cfg");

        let stream = TcpStream::connect(addr).expect("connect");
        let res = complete_client_handshake(
            client_cfg,
            default_tls_server_name(),
            stream,
            Duration::from_millis(80),
        );
        assert!(
            matches!(res, Err(DataError::Timeout(_))),
            "expected DataError::Timeout on stalled TLS peer, got {res:?}"
        );
    }
}
