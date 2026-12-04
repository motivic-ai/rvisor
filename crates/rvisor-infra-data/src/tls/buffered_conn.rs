//! Single-owner buffered bidirectional stream and TLS 1.3 handshake/shutdown helpers.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;

use crate::error::DataError;

const ALERT_FLUSH_TIMEOUT: Duration = Duration::from_millis(200);
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);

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
    pub(super) wbuf: Vec<u8>,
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
