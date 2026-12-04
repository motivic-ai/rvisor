//! Framed binary wire server and client for `rvisor-infra-volume` over TCP and Unix domain sockets.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName};
use rvisor_protocol::BlobId;

use crate::error::VolumeError;
use crate::proto::{
    MAX_GC_ROOTS_PAGE, MIN_VOLUME_PROTO_VERSION, SessionId, VOLUME_PROTO_VERSION, VolumeMessage,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, WireVolumeError,
    negotiate_volume_version,
};
use crate::service::VolumeService;

/// Requested listen endpoint parsed from `--listen`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ListenEndpoint {
    Tcp(String),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl ListenEndpoint {
    /// Parse a CLI `--listen` specification into a TCP or Unix socket endpoint.
    ///
    /// Prefix `unix://` or `unix:`, or any path starting with `/` or `./`, selects a Unix domain
    /// socket; otherwise the argument is interpreted as a TCP `host:port` socket address.
    pub fn parse(spec: &str) -> Result<Self, VolumeError> {
        if spec.is_empty() {
            return Err(VolumeError::InvalidArgument(
                "--listen endpoint cannot be empty".into(),
            ));
        }
        #[cfg(unix)]
        {
            if let Some(path) = spec.strip_prefix("unix://") {
                return Ok(Self::Unix(PathBuf::from(path)));
            }
            if let Some(path) = spec.strip_prefix("unix:") {
                return Ok(Self::Unix(PathBuf::from(path)));
            }
            if spec.starts_with('/') || spec.starts_with("./") {
                return Ok(Self::Unix(PathBuf::from(spec)));
            }
        }
        Ok(Self::Tcp(spec.to_owned()))
    }
}

/// Concrete bound listener address reported by [`VolumeServer::bound_addr`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BoundAddress {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl fmt::Display for BoundAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "{addr}"),
            #[cfg(unix)]
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

/// Atomically write an address string (plus trailing newline) to `path` via a unique temp file
/// and `sync_all` + `rename`, so external launchers never observe partial files.
pub fn write_addr_file(path: &Path, addr: &str) -> Result<(), VolumeError> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let tmp = loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".addr.tmp-{pid}-{n}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                if let Err(e) = writeln!(f, "{addr}").and_then(|()| f.sync_all()) {
                    drop(f);
                    let _ = fs::remove_file(&candidate);
                    return Err(VolumeError::Io(e));
                }
                break candidate;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(VolumeError::Io(e)),
        }
    };
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(VolumeError::Io(e));
    }
    Ok(())
}

enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(UnixListener, PathBuf),
}

/// Running or bound wire server exposing a [`VolumeService`] over [`VolumeMessage`] frames.
pub struct VolumeServer {
    listener: Listener,
    bound: BoundAddress,
    service: Arc<VolumeService>,
    tls_config: Option<Arc<ServerConfig>>,
}

impl VolumeServer {
    /// Bind a listener on `endpoint` backed by `service`.
    pub fn bind(
        endpoint: ListenEndpoint,
        service: Arc<VolumeService>,
    ) -> Result<Self, VolumeError> {
        match endpoint {
            ListenEndpoint::Tcp(addr_str) => {
                let listener = TcpListener::bind(&addr_str)?;
                let local = listener.local_addr()?;
                listener.set_nonblocking(true)?;
                Ok(Self {
                    listener: Listener::Tcp(listener),
                    bound: BoundAddress::Tcp(local),
                    service,
                    tls_config: None,
                })
            }
            #[cfg(unix)]
            ListenEndpoint::Unix(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                let listener = UnixListener::bind(&path)?;
                listener.set_nonblocking(true)?;
                Ok(Self {
                    listener: Listener::Unix(listener, path.clone()),
                    bound: BoundAddress::Unix(path),
                    service,
                    tls_config: None,
                })
            }
        }
    }

    /// Configure optional TLS 1.3 mTLS for accepted TCP connections.
    ///
    /// Fails closed with [`VolumeError::InvalidArgument`] if the server is bound to a Unix domain
    /// socket so TLS configuration is never silently ignored.
    pub fn with_tls_config(mut self, tls_config: Arc<ServerConfig>) -> Result<Self, VolumeError> {
        match self.listener {
            Listener::Tcp(_) => {
                self.tls_config = Some(tls_config);
                Ok(self)
            }
            #[cfg(unix)]
            Listener::Unix(_, _) => Err(VolumeError::InvalidArgument(
                "TLS configuration is only supported for TCP listeners, not Unix domain sockets"
                    .into(),
            )),
        }
    }

    /// Return the actual bound address (resolving ephemeral TCP port `0`).
    pub fn bound_addr(&self) -> &BoundAddress {
        &self.bound
    }

    /// Atomically write [`Self::bound_addr`] to `path` so external launchers observe readiness
    /// without observing partial files.
    pub fn write_addr_file(&self, path: &Path) -> Result<(), VolumeError> {
        write_addr_file(path, &self.bound.to_string())
    }

    /// Run the accept loop on the current thread until `stop` becomes `true`, then join active
    /// connection handler threads before returning.
    pub fn serve_until(self, stop: Arc<AtomicBool>) -> Result<(), VolumeError> {
        run_accept_loop(self.listener, self.service, self.tls_config, stop)
    }

    /// Run the accept loop on the current thread until the stop flag (never set here) triggers.
    pub fn serve_forever(self) -> Result<(), VolumeError> {
        self.serve_until(Arc::new(AtomicBool::new(false)))
    }

    /// Spawn the accept loop on a background thread and return a drop-stopping handle.
    pub fn spawn(self) -> VolumeServerHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let bound = self.bound.clone();
        let listener = self.listener;
        let service = self.service;
        let tls_config = self.tls_config;
        let join = thread::Builder::new()
            .name("rvisor-volume-server".into())
            .spawn(move || {
                let _ = run_accept_loop(listener, service, tls_config, stop_bg);
            })
            .expect("spawn volume server thread");
        VolumeServerHandle {
            bound,
            stop,
            join: Some(join),
        }
    }
}

/// Handle to a background [`VolumeServer`] that shuts down cleanly on drop.
pub struct VolumeServerHandle {
    bound: BoundAddress,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl VolumeServerHandle {
    pub fn bound_addr(&self) -> &BoundAddress {
        &self.bound
    }

    /// Signal the server to stop accepting new connections and wait for the accept thread to exit.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for VolumeServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run_accept_loop(
    listener: Listener,
    service: Arc<VolumeService>,
    tls_config: Option<Arc<ServerConfig>>,
    stop: Arc<AtomicBool>,
) -> Result<(), VolumeError> {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        if service.fatal_error().is_some() {
            stop.store(true, Ordering::SeqCst);
            break;
        }
        match &listener {
            Listener::Tcp(tcp) => match tcp.accept() {
                Ok((mut stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    let svc = Arc::clone(&service);
                    let stop_conn = Arc::clone(&stop);
                    let tls = tls_config.clone();
                    if let Ok(h) =
                        thread::Builder::new()
                            .name("rvisor-vol-conn".into())
                            .spawn(move || {
                                let server_stream = match tls {
                                    Some(cfg) => {
                                        let Ok(mut conn) = ServerConnection::new(cfg) else {
                                            return;
                                        };
                                        if complete_server_handshake(
                                            &mut conn,
                                            &mut stream,
                                            &stop_conn,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                        ServerStream::TcpTls(Box::new(StreamOwned::new(
                                            conn, stream,
                                        )))
                                    }
                                    None => ServerStream::Tcp(stream),
                                };
                                handle_connection(server_stream, svc, stop_conn);
                            })
                    {
                        workers.push(h);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(VolumeError::Io(e)),
            },
            #[cfg(unix)]
            Listener::Unix(unix, _) => match unix.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let svc = Arc::clone(&service);
                    let stop_conn = Arc::clone(&stop);
                    if let Ok(h) =
                        thread::Builder::new()
                            .name("rvisor-vol-conn".into())
                            .spawn(move || {
                                handle_connection(ServerStream::Unix(stream), svc, stop_conn)
                            })
                    {
                        workers.push(h);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(VolumeError::Io(e)),
            },
        }
        workers.retain(|h| !h.is_finished());
    }

    #[cfg(unix)]
    if let Listener::Unix(_, path) = listener {
        let _ = fs::remove_file(path);
    }

    for h in workers {
        let _ = h.join();
    }
    if let Some(fatal) = service.fatal_error() {
        return Err(VolumeError::CorruptLog(fatal));
    }
    Ok(())
}

const IDLE_POLL_TIMEOUT: Duration = Duration::from_millis(50);
const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(10);

fn complete_server_handshake(
    conn: &mut ServerConnection,
    stream: &mut TcpStream,
    stop: &AtomicBool,
) -> io::Result<()> {
    let deadline = Instant::now() + FRAME_IO_TIMEOUT;
    while conn.is_handshaking() {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "volume server shutting down during TLS handshake",
            ));
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "volume server TLS handshake timed out",
            ));
        }
        stream.set_read_timeout(Some(IDLE_POLL_TIMEOUT.min(rem)))?;
        stream.set_write_timeout(Some(rem))?;
        match conn.complete_io(stream) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF during volume server TLS handshake",
                ));
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => {
                // Flush any queued TLS alert (e.g. certificate_required / bad_certificate) so
                // the peer observes the rejection cleanly without waiting for TCP FIN.
                let _ = stream.set_write_timeout(Some(Duration::from_secs(1).min(rem)));
                while conn.wants_write() {
                    match conn.write_tls(stream) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(we) if we.kind() == ErrorKind::Interrupted => continue,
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

fn complete_client_handshake(
    conn: &mut ClientConnection,
    stream: &mut TcpStream,
    deadline: Option<Instant>,
) -> io::Result<()> {
    while conn.is_handshaking() {
        if let Some(dl) = deadline {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "volume client TLS handshake timed out",
                ));
            }
            stream.set_read_timeout(Some(rem))?;
            stream.set_write_timeout(Some(rem))?;
        }
        match conn.complete_io(stream) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "EOF during volume client TLS handshake",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e)
                if deadline.is_some()
                    && matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("volume client TLS handshake timed out: {e}"),
                ));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn handle_connection(mut stream: ServerStream, service: Arc<VolumeService>, stop: Arc<AtomicBool>) {
    let _ = stream.set_write_timeout(Some(FRAME_IO_TIMEOUT));
    while !stop.load(Ordering::Relaxed) {
        if service.fatal_error().is_some() {
            stop.store(true, Ordering::SeqCst);
            break;
        }
        // Wait for the first byte of the next frame using a short timeout so server shutdown
        // returns promptly even when idle clients keep sockets open.
        let _ = stream.set_read_timeout(Some(IDLE_POLL_TIMEOUT));
        let mut first = [0u8; 1];
        match stream.read(&mut first) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }

        let _ = stream.set_read_timeout(Some(FRAME_IO_TIMEOUT));
        let mut chained = Cursor::new(first).chain(&mut stream);
        let frame = match VolumeMessage::read_from(&mut chained) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => break,
        };
        let (header, msg) = frame;
        let reply = match msg {
            VolumeMessage::Hello {
                min_version,
                max_version,
            } => match negotiate_volume_version(min_version, max_version) {
                Some(negotiated_version) => VolumeMessage::HelloAck { negotiated_version },
                None => VolumeMessage::Response(Err(WireVolumeError {
                    code: 24,
                    message: format!(
                        "unsupported volume protocol version range [{min_version}..={max_version}]"
                    ),
                })),
            },
            VolumeMessage::Request(env) => {
                let res = service.execute(env).map_err(|e| WireVolumeError::from(&e));
                VolumeMessage::Response(res)
            }
            _ => VolumeMessage::Response(Err(WireVolumeError {
                code: 20,
                message: "unexpected message kind sent from client".into(),
            })),
        };
        if let Some(fatal) = service.fatal_error() {
            stop.store(true, Ordering::SeqCst);
            let err_reply = VolumeMessage::Response(Err(WireVolumeError::from(
                &VolumeError::CorruptLog(fatal),
            )));
            let _ = err_reply.write_to(&mut stream, header.correlation_id);
            break;
        }
        if reply.write_to(&mut stream, header.correlation_id).is_err() {
            break;
        }
    }
}

enum ServerStream {
    Tcp(TcpStream),
    TcpTls(Box<StreamOwned<ServerConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl ServerStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::TcpTls(s) => s.get_ref().set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            Self::TcpTls(s) => s.get_ref().set_write_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }
}

impl Read for ServerStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::TcpTls(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for ServerStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::TcpTls(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::TcpTls(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

enum ClientStream {
    Tcp(TcpStream),
    TcpTls(Box<StreamOwned<ClientConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl ClientStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::TcpTls(s) => s.get_ref().set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            Self::TcpTls(s) => s.get_ref().set_write_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::TcpTls(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::TcpTls(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::TcpTls(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

/// Synchronous wire client for `rvisor-infra-volume` over TCP or Unix domain sockets.
pub struct VolumeClient {
    stream: ClientStream,
    next_corr_id: u64,
}

impl VolumeClient {
    /// Connect to a TCP `rvisor-infra-volume` endpoint.
    pub fn connect_tcp(addr: SocketAddr) -> Result<Self, VolumeError> {
        let stream = TcpStream::connect(addr)?;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream: ClientStream::Tcp(stream),
            next_corr_id: 1,
        })
    }

    /// Connect to a TCP `rvisor-infra-volume` endpoint with a connect timeout.
    pub fn connect_tcp_timeout(addr: SocketAddr, timeout: Duration) -> Result<Self, VolumeError> {
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream: ClientStream::Tcp(stream),
            next_corr_id: 1,
        })
    }

    /// Connect to a TCP `rvisor-infra-volume` endpoint over TLS 1.3 mTLS, completing the TLS
    /// handshake before returning.
    pub fn connect_tcp_tls(
        addr: SocketAddr,
        server_name: ServerName<'static>,
        tls_config: Arc<ClientConfig>,
    ) -> Result<Self, VolumeError> {
        let mut stream = TcpStream::connect(addr)?;
        let _ = stream.set_nodelay(true);
        let mut conn = ClientConnection::new(tls_config, server_name)
            .map_err(|e| VolumeError::Io(io::Error::other(e)))?;
        complete_client_handshake(&mut conn, &mut stream, None)?;
        Ok(Self {
            stream: ClientStream::TcpTls(Box::new(StreamOwned::new(conn, stream))),
            next_corr_id: 1,
        })
    }

    /// Connect to a TCP `rvisor-infra-volume` endpoint over TLS 1.3 mTLS with a connect and
    /// handshake timeout.
    ///
    /// Rejects zero durations with [`VolumeError::InvalidArgument`] and applies `timeout` as a
    /// strict end-to-end deadline across TCP connect and TLS handshake completion so
    /// peer-certificate rejection and stalled/trickling peers surface within `timeout`.
    pub fn connect_tcp_tls_timeout(
        addr: SocketAddr,
        timeout: Duration,
        server_name: ServerName<'static>,
        tls_config: Arc<ClientConfig>,
    ) -> Result<Self, VolumeError> {
        if timeout.is_zero() {
            return Err(VolumeError::InvalidArgument(
                "volume server connect timeout must be non-zero".into(),
            ));
        }
        let deadline = Instant::now() + timeout;
        let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
        let _ = stream.set_nodelay(true);
        let mut conn = ClientConnection::new(tls_config, server_name)
            .map_err(|e| VolumeError::Io(io::Error::other(e)))?;
        complete_client_handshake(&mut conn, &mut stream, Some(deadline))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Self {
            stream: ClientStream::TcpTls(Box::new(StreamOwned::new(conn, stream))),
            next_corr_id: 1,
        })
    }

    /// Return the peer certificate chain presented by the server on a TLS connection, or `None`
    /// for plaintext TCP / Unix connections.
    pub fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
        match &self.stream {
            ClientStream::TcpTls(s) => s.conn.peer_certificates(),
            ClientStream::Tcp(_) => None,
            #[cfg(unix)]
            ClientStream::Unix(_) => None,
        }
    }

    /// Connect to a Unix domain socket `rvisor-infra-volume` endpoint.
    #[cfg(unix)]
    pub fn connect_unix(path: impl AsRef<Path>) -> Result<Self, VolumeError> {
        let stream = UnixStream::connect(path)?;
        Ok(Self {
            stream: ClientStream::Unix(stream),
            next_corr_id: 1,
        })
    }

    /// Connect using a [`BoundAddress`].
    pub fn connect(addr: &BoundAddress) -> Result<Self, VolumeError> {
        match addr {
            BoundAddress::Tcp(sa) => Self::connect_tcp(*sa),
            #[cfg(unix)]
            BoundAddress::Unix(p) => Self::connect_unix(p),
        }
    }

    /// Connect using an address string (`host:port`, `[::1]:port`, `unix:///path`, or `unix:/path`)
    /// with matching read/write socket timeouts.
    ///
    /// For TCP targets, `timeout` is enforced as an overall connect deadline across all resolved
    /// socket addresses (DNS resolution via `to_socket_addrs` runs first). For Unix domain
    /// sockets, the local connect is performed directly and `timeout` is applied as the socket
    /// read/write timeout.
    pub fn connect_str(addr: &str, timeout: Duration) -> Result<Self, VolumeError> {
        if addr.is_empty() {
            return Err(VolumeError::InvalidArgument(
                "volume server address cannot be empty".into(),
            ));
        }
        if timeout.is_zero() {
            return Err(VolumeError::InvalidArgument(
                "volume server connect timeout must be non-zero".into(),
            ));
        }
        #[cfg(unix)]
        if let Some(path) = addr
            .strip_prefix("unix://")
            .or_else(|| addr.strip_prefix("unix:"))
        {
            if path.is_empty() {
                return Err(VolumeError::InvalidArgument(
                    "unix volume server path cannot be empty".into(),
                ));
            }
            let client = Self::connect_unix(path)?;
            client.set_timeouts(Some(timeout), Some(timeout))?;
            return Ok(client);
        }

        let resolved: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
        if resolved.is_empty() {
            return Err(VolumeError::InvalidArgument(format!(
                "cannot resolve volume address '{addr}'"
            )));
        }

        let deadline = Instant::now() + timeout;
        let mut last_err: Option<VolumeError> = None;
        for sa in resolved {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(last_err.unwrap_or_else(|| {
                    VolumeError::Io(io::Error::new(
                        ErrorKind::TimedOut,
                        format!("connect to volume address '{addr}' timed out"),
                    ))
                }));
            }
            match Self::connect_tcp_timeout(sa, remaining) {
                Ok(client) => {
                    client.set_timeouts(Some(timeout), Some(timeout))?;
                    return Ok(client);
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            VolumeError::InvalidArgument(format!("cannot connect to volume address '{addr}'"))
        }))
    }

    /// Perform protocol version negotiation (`Hello` / `HelloAck`).
    pub fn handshake(&mut self) -> Result<u16, VolumeError> {
        let corr = self.next_corr_id;
        self.next_corr_id = self.next_corr_id.saturating_add(1);
        VolumeMessage::Hello {
            min_version: MIN_VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        }
        .write_to(&mut self.stream, corr)?;
        let Some((hdr, msg)) = VolumeMessage::read_from(&mut self.stream)? else {
            return Err(VolumeError::InvalidArgument(
                "connection closed during volume handshake".into(),
            ));
        };
        if hdr.correlation_id != corr {
            return Err(VolumeError::InvalidArgument(format!(
                "correlation id mismatch: expected {corr}, got {}",
                hdr.correlation_id
            )));
        }
        match msg {
            VolumeMessage::HelloAck { negotiated_version }
                if crate::proto::is_supported_volume_version(negotiated_version) =>
            {
                Ok(negotiated_version)
            }
            VolumeMessage::HelloAck { negotiated_version } => Err(VolumeError::Wire(
                rvisor_protocol::WireError::UnsupportedVersion(negotiated_version),
            )),
            VolumeMessage::Response(Err(err)) => Err(err.into()),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected handshake response: {other:?}"
            ))),
        }
    }

    /// Send a single framed [`VolumeRequest`] and wait for its [`VolumeResponse`].
    pub fn call(
        &mut self,
        session_id: SessionId,
        seq: u64,
        request: VolumeRequest,
    ) -> Result<VolumeResponse, VolumeError> {
        let corr = self.next_corr_id;
        self.next_corr_id = self.next_corr_id.saturating_add(1);
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id,
            seq,
            request,
        })
        .write_to(&mut self.stream, corr)?;
        let Some((hdr, msg)) = VolumeMessage::read_from(&mut self.stream)? else {
            return Err(VolumeError::InvalidArgument(
                "connection closed before volume RPC reply".into(),
            ));
        };
        if hdr.correlation_id != corr {
            return Err(VolumeError::InvalidArgument(format!(
                "correlation id mismatch: expected {corr}, got {}",
                hdr.correlation_id
            )));
        }
        match msg {
            VolumeMessage::Response(Ok(resp)) => Ok(resp),
            VolumeMessage::Response(Err(err)) => Err(err.into()),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected reply frame: {other:?}"
            ))),
        }
    }

    /// Set the underlying socket read timeout.
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> Result<(), VolumeError> {
        self.stream.set_read_timeout(dur)?;
        Ok(())
    }

    /// Set the underlying socket write timeout.
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> Result<(), VolumeError> {
        self.stream.set_write_timeout(dur)?;
        Ok(())
    }

    /// Set both the underlying socket read and write timeouts.
    pub fn set_timeouts(
        &self,
        read: Option<Duration>,
        write: Option<Duration>,
    ) -> Result<(), VolumeError> {
        self.stream.set_read_timeout(read)?;
        self.stream.set_write_timeout(write)?;
        Ok(())
    }

    /// Default maximum retry count when `root_set_epoch` changes mid-walk during a multi-page
    /// `QueryAllGcRoots` enumeration.
    pub const DEFAULT_GC_ROOTS_WALK_RETRIES: usize = 3;

    /// Request one validated page of live GC root [`BlobId`]s across all volumes on the server,
    /// strictly greater than `cursor` and bounded by `limit` (`1..=MAX_GC_ROOTS_PAGE`), returning
    /// `(roots, has_more, root_set_epoch)`.
    ///
    /// Rejects any server response whose length exceeds `limit`, whose IDs are not strictly
    /// ascending above `cursor`, or that reports `has_more == true` with an empty page.
    pub fn query_all_gc_roots_page_with_epoch(
        &mut self,
        cursor: Option<BlobId>,
        limit: u32,
    ) -> Result<(Vec<BlobId>, bool, u64), VolumeError> {
        if limit == 0 || limit > MAX_GC_ROOTS_PAGE {
            return Err(VolumeError::InvalidArgument(format!(
                "QueryAllGcRoots limit {limit} out of range 1..={MAX_GC_ROOTS_PAGE}"
            )));
        }
        let resp = self.call(0, 0, VolumeRequest::QueryAllGcRoots { cursor, limit })?;
        let VolumeResponse::AllGcRoots {
            roots,
            has_more,
            root_set_epoch,
        } = resp
        else {
            return Err(VolumeError::InvalidArgument(format!(
                "unexpected response to QueryAllGcRoots: {resp:?}"
            )));
        };
        if roots.len() > limit as usize {
            return Err(VolumeError::InvalidArgument(format!(
                "QueryAllGcRoots page len {} exceeds requested limit {limit}",
                roots.len()
            )));
        }
        let mut prev = cursor;
        for &id in &roots {
            if let Some(p) = prev
                && id <= p
            {
                return Err(VolumeError::InvalidArgument(
                    "QueryAllGcRoots page is not strictly ascending above cursor".into(),
                ));
            }
            prev = Some(id);
        }
        if has_more && roots.is_empty() {
            return Err(VolumeError::InvalidArgument(
                "QueryAllGcRoots page is empty with has_more=true".into(),
            ));
        }
        Ok((roots, has_more, root_set_epoch))
    }

    /// Request one validated page of live GC root [`BlobId`]s across all volumes on the server,
    /// strictly greater than `cursor` and bounded by `limit` (`1..=MAX_GC_ROOTS_PAGE`).
    ///
    /// Rejects any server response whose length exceeds `limit`, whose IDs are not strictly
    /// ascending above `cursor`, or that reports `has_more == true` with an empty page.
    pub fn query_all_gc_roots_page(
        &mut self,
        cursor: Option<BlobId>,
        limit: u32,
    ) -> Result<(Vec<BlobId>, bool), VolumeError> {
        let (roots, has_more, _epoch) = self.query_all_gc_roots_page_with_epoch(cursor, limit)?;
        Ok((roots, has_more))
    }

    /// Atomically paginate through all live GC root [`BlobId`]s across every volume hosted by the
    /// server, enforcing:
    /// - `page_limit` (`1..=MAX_GC_ROOTS_PAGE`) per RPC,
    /// - `max_total` as an upper bound on total collected IDs,
    /// - snapshot consistency via `root_set_epoch`: if any subsequent page reports a different
    ///   `root_set_epoch` than page 1, torn partial results are discarded and the walk restarts
    ///   from `cursor = None` up to `max_retries` times before failing closed, and
    /// - an optional whole-walk `deadline` (updating socket read/write timeouts to the remaining
    ///   budget before every page RPC so a slow or trickling server cannot stall GC indefinitely).
    pub fn query_all_gc_roots_paged_with_deadline(
        &mut self,
        max_total: usize,
        page_limit: u32,
        max_retries: usize,
        deadline: Option<Instant>,
    ) -> Result<Vec<BlobId>, VolumeError> {
        let mut attempts = 0usize;
        loop {
            let mut all = Vec::new();
            let mut cursor = None;
            let mut expected_epoch: Option<u64> = None;

            loop {
                if let Some(dl) = deadline {
                    let remaining = dl.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(VolumeError::Io(io::Error::new(
                            ErrorKind::TimedOut,
                            "QueryAllGcRoots walk exceeded deadline",
                        )));
                    }
                    self.set_timeouts(Some(remaining), Some(remaining))?;
                }

                let (roots, has_more, epoch) =
                    self.query_all_gc_roots_page_with_epoch(cursor, page_limit)?;
                match expected_epoch {
                    None => expected_epoch = Some(epoch),
                    Some(exp) if exp != epoch => break,
                    Some(_) => {}
                }

                if all.len().saturating_add(roots.len()) > max_total {
                    return Err(VolumeError::InvalidArgument(format!(
                        "QueryAllGcRoots walk exceeds max_total {max_total}"
                    )));
                }
                if !has_more {
                    all.extend(roots);
                    return Ok(all);
                }
                let Some(&last) = roots.last() else {
                    return Err(VolumeError::InvalidArgument(
                        "QueryAllGcRoots page is empty with has_more=true".into(),
                    ));
                };
                cursor = Some(last);
                all.extend(roots);
            }

            if attempts >= max_retries {
                return Err(VolumeError::InvalidArgument(format!(
                    "QueryAllGcRoots root_set_epoch changed mid-walk across {} attempts (max_retries={max_retries}); failing closed",
                    attempts + 1
                )));
            }
            attempts += 1;
        }
    }

    /// Atomically paginate through all live GC root [`BlobId`]s across every volume hosted by the
    /// server using `page_limit` (`1..=MAX_GC_ROOTS_PAGE`) per RPC, enforcing `max_total` and
    /// retrying from `cursor = None` up to `max_retries` times if `root_set_epoch` changes
    /// mid-walk.
    pub fn query_all_gc_roots_paged(
        &mut self,
        max_total: usize,
        page_limit: u32,
        max_retries: usize,
    ) -> Result<Vec<BlobId>, VolumeError> {
        self.query_all_gc_roots_paged_with_deadline(max_total, page_limit, max_retries, None)
    }

    /// Paginate through all live GC root [`BlobId`]s across every volume hosted by the server
    /// using `page_limit` (`1..=MAX_GC_ROOTS_PAGE`) per RPC, enforcing `max_total` as an upper
    /// bound on total collected IDs and [`Self::DEFAULT_GC_ROOTS_WALK_RETRIES`] retries on
    /// concurrent `root_set_epoch` changes.
    pub fn query_all_gc_roots_with_page_limit(
        &mut self,
        page_limit: u32,
        max_total: usize,
    ) -> Result<Vec<BlobId>, VolumeError> {
        self.query_all_gc_roots_paged(max_total, page_limit, Self::DEFAULT_GC_ROOTS_WALK_RETRIES)
    }

    /// Paginate through all live GC root [`BlobId`]s across every volume hosted by the server
    /// using [`MAX_GC_ROOTS_PAGE`] per RPC, enforcing `max_total` (see
    /// [`crate::DEFAULT_MAX_VOLUME_GC_ROOTS`]).
    pub fn query_all_gc_roots(&mut self, max_total: usize) -> Result<Vec<BlobId>, VolumeError> {
        self.query_all_gc_roots_paged(
            max_total,
            MAX_GC_ROOTS_PAGE,
            Self::DEFAULT_GC_ROOTS_WALK_RETRIES,
        )
    }
}
