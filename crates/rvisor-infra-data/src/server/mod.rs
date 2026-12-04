//! High-throughput pipelined binary `RVDT` v2 TCP/Unix server, background reaper/sync worker,
//! and drop-draining [`DataServerHandle`].

mod conn;

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::ServerConfig;
use rvisor_infra_log::raft::{RaftNode, StateMachine};

use crate::error::DataError;
use crate::proto::Opcode;
use crate::raft_log::RaftDataLog;
use crate::service::DataService;

use conn::{ConnStream, handle_connection};

/// Default upper bound on concurrent accepted client connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;

/// Most grants one connection holds at a time. A grant presented again for the same job takes
/// the place of the one before it.
pub const MAX_GRANTS_PER_CONNECTION: usize = 4096;

const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
const REAPER_INTERVAL: Duration = Duration::from_millis(25);
/// Accepts tried beyond `max_connections` when the drain empties the backlog.
const BACKLOG_DRAIN_SLACK: usize = 1024;

/// Requested listen endpoint parsed from `--listen`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ListenEndpoint {
    Tcp(String),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl ListenEndpoint {
    /// Parse a `--listen` specification into a TCP or Unix domain socket endpoint.
    pub fn parse(spec: &str) -> Result<Self, DataError> {
        if spec.is_empty() {
            return Err(DataError::InvalidArgument(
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

/// Concrete bound listener address reported by [`DataServer::bound_addr`].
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

/// Atomically write `addr` and a newline to `path` via temp file + `sync_all` + `rename`,
/// cleaning up the temp file on any write, sync, or rename error.
pub fn write_addr_file(path: &Path, addr: &dyn fmt::Display) -> Result<(), DataError> {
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
        let candidate = dir.join(format!(".data-addr.tmp-{pid}-{n}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                if let Err(e) = writeln!(f, "{addr}").and_then(|()| f.sync_all()) {
                    drop(f);
                    let _ = fs::remove_file(&candidate);
                    return Err(DataError::Io(e.to_string()));
                }
                break candidate;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    };
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(DataError::Io(e.to_string()));
    }
    Ok(())
}

enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(UnixListener, PathBuf),
}

impl Listener {
    fn accept(&self) -> io::Result<ConnStream> {
        match self {
            Self::Tcp(tcp) => {
                let (stream, _peer) = tcp.accept()?;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                Ok(ConnStream::Tcp(stream))
            }
            #[cfg(unix)]
            Self::Unix(unix, _) => {
                let (stream, _peer) = unix.accept()?;
                let _ = stream.set_nonblocking(false);
                Ok(ConnStream::Unix(stream))
            }
        }
    }
}

type ShutdownHook = Box<dyn FnOnce(Option<Duration>) + Send>;

/// Cap the Raft leadership-transfer timeout so planned transfer has plenty of time for several
/// RTTs while leaving slack for `raft_log.shutdown()` before the process's `--shutdown-timeout-ms`
/// deadline even if all followers are dead or partitioned.
fn leadership_transfer_budget(remaining: Option<Duration>) -> Duration {
    const MAX_TRANSFER_BUDGET: Duration = Duration::from_millis(500);
    const SHUTDOWN_SLACK: Duration = Duration::from_millis(100);
    match remaining {
        None => MAX_TRANSFER_BUDGET,
        Some(rem) => rem
            .saturating_sub(SHUTDOWN_SLACK)
            .max(rem / 2)
            .min(MAX_TRANSFER_BUDGET),
    }
}

#[derive(Clone, Debug, Default)]
struct TlsPeerIdentityConfig {
    trust_domain: Option<String>,
    expected_shard: Option<String>,
    operation_frames: Option<Arc<AtomicU64>>,
}

/// Pipelined binary `RVDT` v2 server exposing a [`DataService`] over TCP or Unix domain sockets.
///
/// Shutdown (the `stop` flag of [`Self::serve_until`]) is a drain: new requests are refused
/// with `Draining`, requests already running are answered, every connection is told with a
/// stream-0 `Draining` frame that nothing more will run on it, and the listener is closed once
/// the connections already in its backlog are taken, so a later connect is refused.
pub struct DataServer {
    listener: Listener,
    bound: BoundAddress,
    service: Arc<DataService>,
    tls_config: Option<Arc<ServerConfig>>,
    tls_peer_identity: TlsPeerIdentityConfig,
    max_connections: usize,
    shutdown_timeout: Option<Duration>,
    on_writes_stopped: Option<ShutdownHook>,
    reaper_enabled: bool,
}

impl DataServer {
    /// Bind a listener on `endpoint` backed by `service`.
    pub fn bind(endpoint: ListenEndpoint, service: Arc<DataService>) -> Result<Self, DataError> {
        service.start_serving()?;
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
                    tls_peer_identity: TlsPeerIdentityConfig::default(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    shutdown_timeout: None,
                    on_writes_stopped: None,
                    reaper_enabled: true,
                })
            }
            #[cfg(unix)]
            ListenEndpoint::Unix(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if path.exists() {
                    let _ = fs::remove_file(&path);
                }
                let listener = UnixListener::bind(&path)?;
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(e) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                        drop(listener);
                        let _ = fs::remove_file(&path);
                        return Err(DataError::Io(format!(
                            "failed to set 0600 permissions on unix socket {}: {e}",
                            path.display()
                        )));
                    }
                }
                listener.set_nonblocking(true)?;
                Ok(Self {
                    listener: Listener::Unix(listener, path.clone()),
                    bound: BoundAddress::Unix(path),
                    service,
                    tls_config: None,
                    tls_peer_identity: TlsPeerIdentityConfig::default(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    shutdown_timeout: None,
                    on_writes_stopped: None,
                    reaper_enabled: true,
                })
            }
        }
    }

    /// Bind a TCP listener with TLS 1.3 / mTLS enabled (`rvisor-infra-svid`).
    pub fn bind_tcp_tls(
        addr: &str,
        service: Arc<DataService>,
        tls_config: Arc<ServerConfig>,
    ) -> Result<Self, DataError> {
        Self::bind(ListenEndpoint::Tcp(addr.to_owned()), service)?.with_tls_config(tls_config)
    }

    /// Enable TLS 1.3 / mTLS on a TCP [`DataServer`].
    ///
    /// Returns [`DataError::InvalidArgument`] if the server is bound to a Unix domain socket.
    pub fn with_tls_config(mut self, tls_config: Arc<ServerConfig>) -> Result<Self, DataError> {
        if !matches!(self.listener, Listener::Tcp(_)) {
            return Err(DataError::InvalidArgument(
                "TLS is only supported on TCP listeners".into(),
            ));
        }
        self.tls_config = Some(tls_config);
        Ok(self)
    }

    /// Configure the SPIFFE trust domain and `SvidRole::Log` shard used to recognize peer
    /// `rvisor-infra-data` nodes on accepted mTLS connections.
    ///
    /// Without this call, no peer is classified as [`crate::auth::Caller::DataNode`] (every `SvidRole::Log`
    /// peer is treated as `Caller::Role(Log)` and refused on reserved namespaces).
    pub fn with_tls_peer_identity(
        mut self,
        trust_domain: impl Into<String>,
        expected_shard: impl Into<String>,
    ) -> Self {
        self.tls_peer_identity.trust_domain = Some(trust_domain.into());
        self.tls_peer_identity.expected_shard = Some(expected_shard.into());
        self
    }

    /// Count non-ping request frames received from authenticated data peers.
    #[doc(hidden)]
    pub fn with_peer_operation_counter(mut self, count: Arc<AtomicU64>) -> Self {
        self.tls_peer_identity.operation_frames = Some(count);
        self
    }

    /// Configure the maximum number of concurrent accepted client connections (default: `1024`).
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.max(1);
        self
    }

    /// Return the configured maximum number of concurrent client connections.
    pub fn max_connections(&self) -> usize {
        self.max_connections
    }

    /// Bound the drain: when connections are still open this long after `stop` was seen,
    /// [`Self::serve_until`] gives up on them and returns `Timeout` (default: wait for all).
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = Some(timeout);
        self
    }

    /// Enable or disable the background reaper thread (default: `true`). Tests with a manual
    /// clock disable it so wall-clock ticks do not race scripted clock advances.
    #[doc(hidden)]
    pub fn with_reaper(mut self, enabled: bool) -> Self {
        self.reaper_enabled = enabled;
        self
    }

    /// Run `hook` during shutdown once new requests are refused, no connection is dispatching a
    /// request and the reaper has stopped: the point at which a Raft member can stop without
    /// cutting off a proposal. A connection blocked writing to a client that does not read, or
    /// idle in a read, does not hold it.
    pub fn on_writes_stopped(mut self, hook: impl FnOnce() + Send + 'static) -> Self {
        self.on_writes_stopped = Some(Box::new(move |_| hook()));
        self
    }

    /// Attach a [`RaftDataLog`] to be gracefully stopped during server shutdown once all
    /// in-flight requests and the reaper have stopped.
    ///
    /// If this replica is currently the Raft leader and shutdown budget remains, it attempts a
    /// bounded Raft §3.10 planned leadership transfer (`transfer_leadership(None, budget)`) so
    /// the group hands off leadership in ~1 RTT without waiting for an election timeout, then
    /// unconditionally calls `raft_log.shutdown()`.
    pub fn with_raft_shutdown<S: StateMachine + 'static>(
        mut self,
        raft_log: Arc<RaftDataLog<RaftNode<S>>>,
    ) -> Self {
        self.on_writes_stopped = Some(Box::new(move |remaining| {
            let budget = leadership_transfer_budget(remaining);
            if !budget.is_zero() && raft_log.is_leader() {
                let started = Instant::now();
                match raft_log.transfer_leadership(None, budget) {
                    Ok(new_leader) => {
                        eprintln!(
                            "rvisor-infra-data: transferred Raft leadership to node {} in {} ms",
                            new_leader,
                            started.elapsed().as_millis()
                        );
                    }
                    Err(err) => {
                        eprintln!(
                            "rvisor-infra-data: Raft leadership transfer did not complete after {} ms: {err}",
                            started.elapsed().as_millis()
                        );
                    }
                }
            }
            raft_log.shutdown();
        }));
        self
    }

    /// Return the actual bound address (resolving ephemeral TCP port `0`).
    pub fn bound_addr(&self) -> &BoundAddress {
        &self.bound
    }

    /// Atomically write [`Self::bound_addr`] to `path` (see [`write_addr_file`]).
    pub fn write_addr_file(&self, path: &Path) -> Result<(), DataError> {
        write_addr_file(path, &self.bound)
    }

    /// Run the accept loop and background reaper until `stop` becomes `true`, then drain.
    pub fn serve_until(self, stop: Arc<AtomicBool>) -> Result<(), DataError> {
        let reaper = if self.reaper_enabled {
            Some(spawn_reaper_thread(
                Arc::clone(&self.service),
                Arc::clone(&stop),
            ))
        } else {
            None
        };
        let res = run_accept_loop(
            self.listener,
            Arc::clone(&self.service),
            self.tls_config,
            Arc::new(self.tls_peer_identity),
            Arc::clone(&stop),
            self.max_connections,
            self.shutdown_timeout,
            self.on_writes_stopped,
            reaper.as_ref(),
        );
        stop.store(true, Ordering::SeqCst);
        self.service.signal_shutdown();
        if let Some(reaper) = reaper {
            let _ = reaper.join();
        }
        self.service.discard_final_applies();
        res
    }

    /// Run the server indefinitely on the current thread.
    pub fn serve_forever(self) -> Result<(), DataError> {
        self.serve_until(Arc::new(AtomicBool::new(false)))
    }

    /// Spawn the server and background reaper onto dedicated threads, returning a RAII handle
    /// that drains and stops cleanly on [`Drop`].
    pub fn spawn(self) -> DataServerHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let bound = self.bound.clone();
        let service = Arc::clone(&self.service);
        let join = thread::Builder::new()
            .name("rvisor-data-server".into())
            .spawn(move || {
                let _ = self.serve_until(stop_bg);
            })
            .expect("spawn data server thread");
        DataServerHandle {
            bound,
            service,
            stop,
            join: Some(join),
        }
    }
}

/// RAII handle to a running background [`DataServer`] that shuts down cleanly on drop.
pub struct DataServerHandle {
    bound: BoundAddress,
    service: Arc<DataService>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl DataServerHandle {
    pub fn bound_addr(&self) -> &BoundAddress {
        &self.bound
    }

    pub fn service(&self) -> &Arc<DataService> {
        &self.service
    }

    /// Signal the server to stop, wake blocked waiters, and join worker threads.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.service.signal_shutdown();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for DataServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

pub(crate) fn spawn_reaper_thread(
    service: Arc<DataService>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("rvisor-data-reaper".into())
        .spawn(move || {
            let mut sync_ticks = 0u32;
            while !stop.load(Ordering::Relaxed) && !service.is_shutdown() {
                service.tick_reaper();
                sync_ticks = sync_ticks.wrapping_add(1);
                if service.has_remote_regions() && sync_ticks.is_multiple_of(2) {
                    service.sync_cross_region_once();
                }
                thread::sleep(REAPER_INTERVAL);
            }
        })
        .expect("spawn data reaper thread")
}

struct ConnSlotGuard {
    active: Arc<AtomicUsize>,
}

impl ConnSlotGuard {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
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
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The opcode a connection is dispatching (`0` when none), kept when a Raft stop waits on it.
/// The connection raises it and then reads `shutdown`; the stopper sets `shutdown` and then reads
/// every flag; all four are SeqCst, so either the stopper sees the flag and waits, or the request
/// sees `shutdown` and is refused before it can propose.
type DispatchFlag = Arc<AtomicU16>;

struct InDispatch<'a>(&'a AtomicU16);

impl<'a> InDispatch<'a> {
    fn raise(flag: &'a AtomicU16, opcode: Opcode) -> Self {
        flag.store(opcode as u16, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for InDispatch<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

/// Wait until no connection is dispatching and the reaper has stopped, or until `until`. Giving
/// up is logged: the requests still running may be cut off with an unknown outcome.
fn wait_for_dispatches(
    workers: &[(JoinHandle<()>, Option<DispatchFlag>)],
    reaper: Option<&JoinHandle<()>>,
    until: Option<Instant>,
) {
    let began = Instant::now();
    let running = || -> Vec<u16> {
        workers
            .iter()
            .filter_map(|(_, f)| f.as_ref().map(|f| f.load(Ordering::SeqCst)))
            .filter(|&op| op != 0)
            .collect()
    };
    let reaper_done = || reaper.is_none_or(JoinHandle::is_finished);
    loop {
        let ops = running();
        if ops.is_empty() && reaper_done() {
            return;
        }
        if until.is_some_and(|d| Instant::now() >= d) {
            let names: Vec<String> = ops
                .iter()
                .map(|&op| Opcode::from_u16(op).map_or(format!("{op:#06x}"), |o| format!("{o:?}")))
                .collect();
            eprintln!(
                "rvisor-infra-data: stopping Raft at the shutdown deadline after {} ms with {} \
                 connection(s) still dispatching [{}]{}",
                began.elapsed().as_millis(),
                ops.len(),
                names.join(", "),
                if reaper_done() {
                    ""
                } else {
                    " and the reaper still running"
                }
            );
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_accept_loop(
    listener: Listener,
    service: Arc<DataService>,
    tls_config: Option<Arc<ServerConfig>>,
    tls_peer_identity: Arc<TlsPeerIdentityConfig>,
    stop: Arc<AtomicBool>,
    max_connections: usize,
    shutdown_timeout: Option<Duration>,
    mut on_writes_stopped: Option<ShutdownHook>,
    reaper: Option<&JoinHandle<()>>,
) -> Result<(), DataError> {
    static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);
    let active_conns = Arc::new(AtomicUsize::new(0));
    let spawn = |stream: ConnStream, flag: Option<DispatchFlag>| {
        // Shed an excess connection without spawning an OS thread.
        let slot = ConnSlotGuard::try_acquire(&active_conns, max_connections)?;
        let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        let svc = Arc::clone(&service);
        let tls_cfg = tls_config.clone();
        let peer_id_cfg = Arc::clone(&tls_peer_identity);
        let stop_conn = Arc::clone(&stop);
        thread::Builder::new()
            .name("rvisor-data-conn".into())
            .spawn(move || {
                let _slot = slot;
                handle_connection(conn_id, stream, tls_cfg, peer_id_cfg, svc, stop_conn, flag);
            })
            .ok()
    };
    // Every connection, with its `InDispatch` flag when a Raft stop will wait on it; the drain
    // ends when the last one is done.
    let mut workers: Vec<(JoinHandle<()>, Option<DispatchFlag>)> = Vec::new();
    let mut listener = Some(listener);
    let mut deadline: Option<Option<Instant>> = None;
    loop {
        workers.retain(|(h, _)| !h.is_finished());
        if deadline.is_none() && stop.load(Ordering::Relaxed) {
            let began = Instant::now();
            let until = shutdown_timeout.and_then(|t| began.checked_add(t));
            service.signal_shutdown();
            // What is already in the backlog is served its notice; a later connect is refused.
            if let Some(l) = listener.take() {
                // Bounded: connects keep arriving until the listener is closed.
                for _ in 0..max_connections.saturating_add(BACKLOG_DRAIN_SLACK) {
                    match l.accept() {
                        Ok(stream) => workers.extend(spawn(stream, None).map(|h| (h, None))),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::ConnectionAborted | ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }
                }
                close_listener(l);
            }
            if let Some(hook) = on_writes_stopped.take() {
                let dispatch_until = match (until, shutdown_timeout) {
                    (Some(d), Some(t)) if t >= Duration::from_millis(200) => {
                        let reserve = (t / 4).min(Duration::from_millis(250));
                        d.checked_sub(reserve).or(Some(began))
                    }
                    (u, _) => u,
                };
                wait_for_dispatches(&workers, reaper, dispatch_until);
                let remaining = until.map(|d| d.saturating_duration_since(Instant::now()));
                hook(remaining);
                eprintln!(
                    "rvisor-infra-data: Raft node stopped {} ms into the drain",
                    began.elapsed().as_millis()
                );
                workers.retain(|(h, _)| !h.is_finished());
            }
            deadline = Some(until);
        }
        if let Some(until) = deadline {
            if workers.is_empty() {
                return Ok(());
            }
            if until.is_some_and(|d| Instant::now() >= d) {
                return Err(DataError::Timeout(format!(
                    "{} connection(s) still open at the shutdown deadline",
                    workers.len()
                )));
            }
            thread::sleep(ACCEPT_POLL_SLEEP);
            continue;
        }
        let Some(l) = &listener else { continue };
        match l.accept() {
            Ok(stream) => {
                let flag = on_writes_stopped
                    .is_some()
                    .then(|| Arc::new(AtomicU16::new(0)));
                workers.extend(spawn(stream, flag.clone()).map(|h| (h, flag)));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(ACCEPT_POLL_SLEEP),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                close_listener(listener.take().expect("listener"));
                return Err(DataError::Io(e.to_string()));
            }
        }
    }
}

fn close_listener(listener: Listener) {
    #[cfg(unix)]
    if let Listener::Unix(_, path) = listener {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leadership_transfer_budget_is_monotonic_and_leaves_shutdown_slack() {
        assert_eq!(leadership_transfer_budget(None), Duration::from_millis(500));
        assert_eq!(
            leadership_transfer_budget(Some(Duration::ZERO)),
            Duration::ZERO
        );

        let mut prev = Duration::ZERO;
        for ms in 0..=1_000u64 {
            let rem = Duration::from_millis(ms);
            let b = leadership_transfer_budget(Some(rem));
            assert!(
                b >= prev,
                "budget decreased at rem={ms}ms: prev={prev:?}, cur={b:?}"
            );
            assert!(b <= Duration::from_millis(500));
            if ms > 0 {
                assert!(b < rem, "budget {b:?} must leave slack below rem={rem:?}");
            }
            prev = b;
        }
        // Smooth across the 100 ms slack boundary (no cliff).
        assert_eq!(
            leadership_transfer_budget(Some(Duration::from_millis(100))),
            Duration::from_millis(50)
        );
        assert_eq!(
            leadership_transfer_budget(Some(Duration::from_millis(101))),
            Duration::from_micros(50_500)
        );
        assert_eq!(
            leadership_transfer_budget(Some(Duration::from_millis(600))),
            Duration::from_millis(500)
        );
    }
}
