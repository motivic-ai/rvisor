//! Synchronous `std::net` mTLS 1.3 transport wrappers (`MtlsTcpAcceptor`, `MtlsTcpConnector`,
//! `MtlsServerStream`, `MtlsClientStream`) and zero-downtime leaf rotation driver
//! (`LeafRotationSchedule`, `SvidRotationWorker` / `SvidRotationGuard`).

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;

use crate::ca::LeafSvid;
use crate::identity::{SvidError, SvidId};
use crate::tls::{RotatingSvidStore, peer_svid_from_client_conn, peer_svid_from_server_conn};

/// Default fraction of a leaf SVID's TTL at which Loop 2 renewal triggers (50% elapsed / 50% remaining).
pub const DEFAULT_RENEW_AT_FRACTION: f64 = 0.5;

/// Errors returned by [`MtlsTcpAcceptor`] and [`MtlsTcpConnector`].
#[derive(Debug)]
pub enum MtlsTransportError {
    /// Underlying TCP or TLS I/O error.
    Io(io::Error),
    /// `rustls` protocol or configuration error.
    Tls(rustls::Error),
    /// SPIFFE identity or X.509-SVID extraction error.
    Svid(SvidError),
    /// The TLS handshake completed without a verified peer certificate chain.
    MissingPeerSvid,
    /// The supplied TLS SNI server name is invalid.
    InvalidServerName(String),
}

impl MtlsTransportError {
    /// Returns `true` when the handshake failed because the peer sent bytes that are not valid
    /// TLS records (for example `rustls::Error::InvalidMessage(InvalidContentType)` from a
    /// non-TLS protocol connecting to the listener), rather than a TLS peer/certificate error.
    pub fn is_non_tls_protocol_error(&self) -> bool {
        match self {
            Self::Tls(rustls::Error::InvalidMessage(_)) => true,
            Self::Io(io_err) => io_err
                .get_ref()
                .and_then(|err| err.downcast_ref::<rustls::Error>())
                .is_some_and(|tls| matches!(tls, rustls::Error::InvalidMessage(_))),
            _ => false,
        }
    }
}

impl fmt::Display for MtlsTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "mTLS transport I/O error: {err}"),
            Self::Tls(err) => write!(f, "mTLS TLS error: {err}"),
            Self::Svid(err) => write!(f, "mTLS SVID error: {err}"),
            Self::MissingPeerSvid => write!(f, "peer completed TLS handshake without an SVID"),
            Self::InvalidServerName(name) => write!(f, "invalid TLS server name: {name:?}"),
        }
    }
}

impl std::error::Error for MtlsTransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Tls(err) => Some(err),
            Self::Svid(err) => Some(err),
            Self::MissingPeerSvid | Self::InvalidServerName(_) => None,
        }
    }
}

impl From<io::Error> for MtlsTransportError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<rustls::Error> for MtlsTransportError {
    fn from(err: rustls::Error) -> Self {
        Self::Tls(err)
    }
}

impl From<SvidError> for MtlsTransportError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

/// Authenticated server-side mTLS 1.3 TCP stream carrying the verified client [`SvidId`].
pub struct MtlsServerStream {
    inner: StreamOwned<ServerConnection, TcpStream>,
    peer_svid: SvidId,
}

impl fmt::Debug for MtlsServerStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtlsServerStream")
            .field("peer_svid", &self.peer_svid)
            .field("peer_addr", &self.inner.get_ref().peer_addr().ok())
            .finish()
    }
}

impl MtlsServerStream {
    /// Returns the authenticated client SPIFFE identity verified during the mTLS handshake.
    pub fn peer_svid(&self) -> &SvidId {
        &self.peer_svid
    }

    /// Returns a shared reference to the underlying [`TcpStream`].
    pub fn get_ref(&self) -> &TcpStream {
        self.inner.get_ref()
    }

    /// Consumes this wrapper and returns the underlying `(ServerConnection, TcpStream)`.
    pub fn into_inner(self) -> (ServerConnection, TcpStream) {
        (self.inner.conn, self.inner.sock)
    }
}

impl Read for MtlsServerStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for MtlsServerStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Authenticated client-side mTLS 1.3 TCP stream carrying the verified server [`SvidId`].
pub struct MtlsClientStream {
    inner: StreamOwned<ClientConnection, TcpStream>,
    peer_svid: SvidId,
}

impl fmt::Debug for MtlsClientStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtlsClientStream")
            .field("peer_svid", &self.peer_svid)
            .field("peer_addr", &self.inner.get_ref().peer_addr().ok())
            .finish()
    }
}

impl MtlsClientStream {
    /// Returns the authenticated server SPIFFE identity verified during the mTLS handshake.
    pub fn peer_svid(&self) -> &SvidId {
        &self.peer_svid
    }

    /// Returns a shared reference to the underlying [`TcpStream`].
    pub fn get_ref(&self) -> &TcpStream {
        self.inner.get_ref()
    }

    /// Consumes this wrapper and returns the underlying `(ClientConnection, TcpStream)`.
    pub fn into_inner(self) -> (ClientConnection, TcpStream) {
        (self.inner.conn, self.inner.sock)
    }
}

impl Read for MtlsClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for MtlsClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Synchronous server-side mTLS 1.3 acceptor for `std::net::TcpStream`.
///
/// Reuses a single `Arc<ServerConfig>` backed by [`RotatingSvidStore`] and
/// [`crate::TrustBundleStore`], so Loop 1 and Loop 2 rotations apply immediately to every
/// newly accepted connection without rebuilding the acceptor.
#[derive(Clone)]
pub struct MtlsTcpAcceptor {
    config: Arc<ServerConfig>,
    handshake_timeout: Option<Duration>,
}

impl fmt::Debug for MtlsTcpAcceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtlsTcpAcceptor")
            .field("handshake_timeout", &self.handshake_timeout)
            .finish_non_exhaustive()
    }
}

impl MtlsTcpAcceptor {
    /// Creates a new acceptor from a TLS 1.3 mTLS [`ServerConfig`].
    pub fn new(config: Arc<ServerConfig>) -> Self {
        Self {
            config,
            handshake_timeout: None,
        }
    }

    /// Configures a read/write timeout applied only during the TLS handshake.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = Some(timeout);
        self
    }

    /// Completes the TLS 1.3 mTLS handshake on `stream`, verifies and extracts the peer's
    /// [`SvidId`], and returns an [`MtlsServerStream`].
    pub fn accept(&self, mut stream: TcpStream) -> Result<MtlsServerStream, MtlsTransportError> {
        let saved_timeouts = apply_handshake_timeout(&stream, self.handshake_timeout)?;
        let mut conn = ServerConnection::new(Arc::clone(&self.config))?;

        let handshake_res = drive_server_handshake(&mut conn, &mut stream);
        let restore_res = restore_handshake_timeout(&stream, saved_timeouts);
        handshake_res?;
        restore_res?;

        if conn.peer_certificates().is_none_or(<[_]>::is_empty) {
            return Err(MtlsTransportError::MissingPeerSvid);
        }
        let peer_svid = peer_svid_from_server_conn(&conn)?;
        Ok(MtlsServerStream {
            inner: StreamOwned::new(conn, stream),
            peer_svid,
        })
    }
}

/// Synchronous client-side mTLS 1.3 connector for `std::net::TcpStream`.
///
/// Reuses a single `Arc<ClientConfig>` backed by [`RotatingSvidStore`] and
/// [`crate::TrustBundleStore`], so Loop 1 and Loop 2 rotations apply immediately to every
/// new outbound connection without rebuilding the connector.
#[derive(Clone)]
pub struct MtlsTcpConnector {
    config: Arc<ClientConfig>,
    connect_timeout: Option<Duration>,
    handshake_timeout: Option<Duration>,
}

impl fmt::Debug for MtlsTcpConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtlsTcpConnector")
            .field("connect_timeout", &self.connect_timeout)
            .field("handshake_timeout", &self.handshake_timeout)
            .finish_non_exhaustive()
    }
}

impl MtlsTcpConnector {
    /// Creates a new connector from a TLS 1.3 mTLS [`ClientConfig`].
    pub fn new(config: Arc<ClientConfig>) -> Self {
        Self {
            config,
            connect_timeout: None,
            handshake_timeout: None,
        }
    }

    /// Configures a TCP connect timeout used by [`Self::connect`].
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Configures a read/write timeout applied only during the TLS handshake.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = Some(timeout);
        self
    }

    /// Connects to `addr` over TCP and performs a synchronous TLS 1.3 mTLS handshake using
    /// `server_name` for SNI.
    pub fn connect(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<MtlsClientStream, MtlsTransportError> {
        let sni = ServerName::try_from(server_name.to_owned())
            .map_err(|_| MtlsTransportError::InvalidServerName(server_name.to_owned()))?;
        let stream = match self.connect_timeout {
            Some(timeout) => TcpStream::connect_timeout(&addr, timeout)?,
            None => TcpStream::connect(addr)?,
        };
        self.wrap_with_sni(stream, sni)
    }

    /// Wraps an already-connected [`TcpStream`] in a synchronous TLS 1.3 mTLS handshake,
    /// verifies and extracts the server's [`SvidId`], and returns an [`MtlsClientStream`].
    pub fn wrap(
        &self,
        stream: TcpStream,
        server_name: &str,
    ) -> Result<MtlsClientStream, MtlsTransportError> {
        let sni = ServerName::try_from(server_name.to_owned())
            .map_err(|_| MtlsTransportError::InvalidServerName(server_name.to_owned()))?;
        self.wrap_with_sni(stream, sni)
    }

    fn wrap_with_sni(
        &self,
        mut stream: TcpStream,
        sni: ServerName<'static>,
    ) -> Result<MtlsClientStream, MtlsTransportError> {
        let saved_timeouts = apply_handshake_timeout(&stream, self.handshake_timeout)?;
        let mut conn = ClientConnection::new(Arc::clone(&self.config), sni)?;

        let handshake_res = drive_client_handshake(&mut conn, &mut stream);
        let restore_res = restore_handshake_timeout(&stream, saved_timeouts);
        handshake_res?;
        restore_res?;

        if conn.peer_certificates().is_none_or(<[_]>::is_empty) {
            return Err(MtlsTransportError::MissingPeerSvid);
        }
        let peer_svid = peer_svid_from_client_conn(&conn)?;
        Ok(MtlsClientStream {
            inner: StreamOwned::new(conn, stream),
            peer_svid,
        })
    }
}

type SavedTimeouts = Option<(Option<Duration>, Option<Duration>)>;

fn apply_handshake_timeout(
    stream: &TcpStream,
    timeout: Option<Duration>,
) -> Result<SavedTimeouts, io::Error> {
    let Some(timeout) = timeout else {
        return Ok(None);
    };
    let prev_read = stream.read_timeout()?;
    let prev_write = stream.write_timeout()?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(Some((prev_read, prev_write)))
}

fn restore_handshake_timeout(stream: &TcpStream, saved: SavedTimeouts) -> Result<(), io::Error> {
    if let Some((prev_read, prev_write)) = saved {
        stream.set_read_timeout(prev_read)?;
        stream.set_write_timeout(prev_write)?;
    }
    Ok(())
}

fn drive_server_handshake(
    conn: &mut ServerConnection,
    stream: &mut TcpStream,
) -> Result<(), MtlsTransportError> {
    while conn.is_handshaking() {
        match conn.complete_io(stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(MtlsTransportError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "peer closed connection during TLS handshake",
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(MtlsTransportError::Io(err)),
        }
    }
    Ok(())
}

fn drive_client_handshake(
    conn: &mut ClientConnection,
    stream: &mut TcpStream,
) -> Result<(), MtlsTransportError> {
    while conn.is_handshaking() {
        match conn.complete_io(stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(MtlsTransportError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "peer closed connection during TLS handshake",
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(MtlsTransportError::Io(err)),
        }
    }
    Ok(())
}

// ============================================================================
// LeafRotationSchedule & SvidRotationWorker / SvidRotationGuard
// ============================================================================

/// Pure helper deciding when a [`LeafSvid`] should be renewed (Loop 2) and executing
/// atomic swaps into a [`RotatingSvidStore`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LeafRotationSchedule {
    renew_at_fraction: f64,
}

impl Default for LeafRotationSchedule {
    fn default() -> Self {
        Self {
            renew_at_fraction: DEFAULT_RENEW_AT_FRACTION,
        }
    }
}

impl LeafRotationSchedule {
    /// Creates a new schedule triggering renewal once `renew_at_fraction` of a leaf's TTL
    /// has elapsed (clamped to `[0.05, 0.95]`).
    ///
    /// For example, `0.5` (the default) renews when 50% of the leaf's TTL remains.
    pub fn new(renew_at_fraction: f64) -> Self {
        let clamped = if renew_at_fraction.is_nan() {
            DEFAULT_RENEW_AT_FRACTION
        } else {
            renew_at_fraction.clamp(0.05, 0.95)
        };
        Self {
            renew_at_fraction: clamped,
        }
    }

    /// Returns the configured elapsed-TTL renewal fraction.
    pub fn renew_at_fraction(&self) -> f64 {
        self.renew_at_fraction
    }

    /// Computes the UTC Unix timestamp (seconds) at which `leaf` becomes due for renewal.
    pub fn renew_at_unix_secs(&self, leaf: &LeafSvid) -> i64 {
        let ttl = leaf
            .not_after_unix_secs
            .saturating_sub(leaf.not_before_unix_secs);
        if ttl <= 0 {
            return leaf.not_before_unix_secs;
        }
        let elapsed_threshold = ((ttl as f64) * self.renew_at_fraction).floor() as i64;
        leaf.not_before_unix_secs.saturating_add(elapsed_threshold)
    }

    /// Returns `true` if `leaf` should be renewed at `now_unix_secs`.
    pub fn should_renew(&self, leaf: &LeafSvid, now_unix_secs: i64) -> bool {
        now_unix_secs >= self.renew_at_unix_secs(leaf)
    }

    /// Renews `current_leaf` into `store` if [`Self::should_renew`] returns `true` at
    /// `now_unix_secs`.
    ///
    /// Returns `Ok(true)` if a rotation occurred, or `Ok(false)` if the current leaf is still
    /// within its healthy lifetime.
    pub fn maybe_rotate_leaf<F>(
        &self,
        current_leaf: &mut LeafSvid,
        store: &RotatingSvidStore,
        now_unix_secs: i64,
        mut issue_fn: F,
    ) -> Result<bool, SvidError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError>,
    {
        if !self.should_renew(current_leaf, now_unix_secs) {
            return Ok(false);
        }
        let next = issue_fn(now_unix_secs)?;
        store.update(&next)?;
        *current_leaf = next;
        Ok(true)
    }
}

struct RotationStopSignal {
    stopped: AtomicBool,
    lock: Mutex<bool>,
    cvar: Condvar,
}

impl RotationStopSignal {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            lock: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn trigger(&self) {
        self.stopped.store(true, Ordering::Release);
        let mut guard = self.lock.lock().expect("SvidRotationWorker lock poisoned");
        *guard = true;
        self.cvar.notify_all();
    }

    fn wait_or_stopped(&self, interval: Duration) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return true;
        }
        let guard = self.lock.lock().expect("SvidRotationWorker lock poisoned");
        if *guard {
            return true;
        }
        let (guard, _timeout) = self
            .cvar
            .wait_timeout_while(guard, interval, |stopped| !*stopped)
            .expect("SvidRotationWorker condvar poisoned");
        *guard || self.stopped.load(Ordering::Acquire)
    }
}

/// Lightweight RAII background rotation driver that periodically invokes a user-supplied
/// refresh closure (e.g. renewing a leaf SVID into [`RotatingSvidStore`] or refreshing a
/// [`crate::TrustBundleStore`]).
///
/// Dropping this handle immediately wakes the background thread via an `AtomicBool` + `Condvar`
/// stop signal and joins it cleanly with zero leaked threads.
pub struct SvidRotationWorker {
    signal: Arc<RotationStopSignal>,
    handle: Option<JoinHandle<()>>,
}

/// Alias for [`SvidRotationWorker`] emphasizing its RAII drop-to-stop lifecycle.
pub type SvidRotationGuard = SvidRotationWorker;

impl fmt::Debug for SvidRotationWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SvidRotationWorker")
            .field("running", &self.handle.is_some())
            .finish()
    }
}

impl SvidRotationWorker {
    /// Spawns a background thread calling `tick` every `interval` until stopped or dropped.
    pub fn spawn<F>(interval: Duration, mut tick: F) -> Result<Self, io::Error>
    where
        F: FnMut() + Send + 'static,
    {
        let signal = Arc::new(RotationStopSignal::new());
        let worker_signal = Arc::clone(&signal);
        let sleep_interval = if interval.is_zero() {
            Duration::from_millis(1)
        } else {
            interval
        };

        let handle = thread::Builder::new()
            .name("svid-rotation".to_owned())
            .spawn(move || {
                while !worker_signal.wait_or_stopped(sleep_interval) {
                    tick();
                }
            })?;

        Ok(Self {
            signal,
            handle: Some(handle),
        })
    }

    /// Explicitly signals the background thread to stop and waits for it to exit.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.signal.trigger();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SvidRotationWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}
