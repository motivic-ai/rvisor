use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rvisor_protocol::JobId;

use super::client_hello::{
    DEFAULT_HELLO_READ_TIMEOUT, DEFAULT_MAX_CLIENT_HELLO_BYTES, read_client_hello_sni,
};
use super::proxy_v2::ProxyV2Header;

const DEFAULT_MAX_CONNECTIONS: usize = 1024;

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < max).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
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

pub(super) struct ActiveRegistry {
    conns: HashMap<u64, ActiveConnHandle>,
    pub(super) accept_stopped: bool,
}

pub(super) struct ProxySharedState {
    draining: AtomicBool,
    force_reset: AtomicBool,
    next_conn_id: AtomicU64,
    pub(super) active: Mutex<ActiveRegistry>,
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
    pub(super) shared: Arc<ProxySharedState>,
    pub(super) accept_thread: Option<JoinHandle<()>>,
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
    pub(super) fn start_with_spawn(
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
        let active_permits = Arc::new(AtomicUsize::new(0));
        let permits_bg = Arc::clone(&active_permits);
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
                            let Some(permit) =
                                ConnectionPermit::try_acquire(&permits_bg, DEFAULT_MAX_CONNECTIONS)
                            else {
                                let _ = stream.shutdown(Shutdown::Both);
                                continue;
                            };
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
                                _permit: permit,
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
    pub(super) shared: Arc<ProxySharedState>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut reg = self.shared.active.lock().unwrap();
        reg.conns.remove(&self.conn_id);
        self.shared.active_cv.notify_all();
    }
}

pub(super) struct SniConnection {
    pub(super) conn_id: u64,
    pub(super) client: TcpStream,
    pub(super) client_addr: SocketAddr,
    local_addr: SocketAddr,
    config: SniProxyConfig,
    directory: Arc<dyn SniDirectory>,
    shared: Arc<ProxySharedState>,
    _permit: ConnectionPermit,
}

impl SniConnection {
    pub(super) fn run(self) {
        handle_sni_connection(self, TcpStream::try_clone, spawn_splice)
    }

    pub(super) fn spawn_with(
        self,
        run: impl FnOnce(Self) + Send + 'static,
    ) -> io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name(format!("rvisor-sni-conn-{}", self.conn_id))
            .spawn(move || run(self))
    }
}

pub(super) fn handle_sni_connection(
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
        _permit,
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
    let _ = backend.set_write_timeout(Some(config.backend_connect_timeout));
    if backend.write_all(&proxy_hdr).is_err() || backend.write_all(&raw_hello).is_err() {
        shared.metrics.lock().unwrap().connections_backend_failed += 1;
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }
    let _ = backend.set_write_timeout(None);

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

pub(super) fn spawn_splice(
    mut client_r: TcpStream,
    mut backend_w: TcpStream,
) -> io::Result<JoinHandle<u64>> {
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

pub(super) fn forward_connected_to_peer(
    client: TcpStream,
    peer: TcpStream,
) -> io::Result<(u64, u64)> {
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
