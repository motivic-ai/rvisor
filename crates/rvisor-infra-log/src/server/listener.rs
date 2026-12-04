use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream, MtlsTransportError};

use super::raft_server::ReplicatedLogService;
use super::shared::SharedShardLog;
use super::{
    ACCEPT_POLL_SLEEP, ACTIVE_IO_TIMEOUT, IDLE_READ_POLL, MAX_CONCURRENT_CLIENTS,
    SHUTDOWN_JOIN_TIMEOUT,
};
use crate::mtls::{LogMtlsConfig, LogMtlsError, LogMtlsListener};
use crate::raft::{NodeId, ReplicatedShardLog};
use crate::rpc::{
    CONTROL_FRAME_MAGIC, ControlMessage, RpcError, read_frame_after_magic, write_control_frame,
};

#[derive(Clone)]
enum LogServerBackend {
    Single(SharedShardLog),
    Replicated(ReplicatedLogService),
}

impl LogServerBackend {
    fn reset_shutdown(&self) {
        match self {
            Self::Single(log) => log.reset_shutdown(),
            Self::Replicated(svc) => svc.reset_shutdown(),
        }
    }

    fn signal_shutdown(&self) {
        match self {
            Self::Single(log) => log.signal_shutdown(),
            Self::Replicated(svc) => svc.signal_shutdown(),
        }
    }

    fn is_shutdown(&self) -> bool {
        match self {
            Self::Single(log) => log.is_shutdown(),
            Self::Replicated(svc) => svc.is_shutdown(),
        }
    }

    fn handle_control_message(&self, msg: ControlMessage) -> Result<ControlMessage, RpcError> {
        match self {
            Self::Single(log) => log.handle_control_message(msg),
            Self::Replicated(svc) => svc.handle_control_message(msg),
        }
    }
}

enum LogServerIo {
    Plain(TcpStream),
    Mtls(Box<MtlsServerStream>),
}

impl LogServerIo {
    pub(super) fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Mtls(stream) => stream.get_ref(),
        }
    }
}

impl Read for LogServerIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Mtls(stream) => stream.read(buf),
        }
    }
}

impl Write for LogServerIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Mtls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Mtls(stream) => stream.flush(),
        }
    }
}

pub(super) enum LogClientIo {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl LogClientIo {
    pub(super) fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Mtls(stream) => stream.get_ref(),
        }
    }
}

impl Read for LogClientIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Mtls(stream) => stream.read(buf),
        }
    }
}

impl Write for LogClientIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Mtls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Mtls(stream) => stream.flush(),
        }
    }
}

pub(super) fn mtls_error_to_io(err: LogMtlsError) -> io::Error {
    match err {
        LogMtlsError::Io(e) | LogMtlsError::Transport(MtlsTransportError::Io(e)) => e,
        other => io::Error::other(other),
    }
}

/// Serve a persistent `"RVSC"` control stream until client EOF, protocol error,
/// or [`SharedShardLog::signal_shutdown`].
///
/// Set `magic_already_read = true` when the caller has already read the leading
/// 4 magic bytes (`b"RVSC"`) to multiplex worker (`b"RVSP"`) and log client
/// connections on the same TCP listener.
pub fn handle_control_stream(
    stream: TcpStream,
    magic_already_read: bool,
    shared_log: &SharedShardLog,
) -> Result<(), RpcError> {
    let backend = LogServerBackend::Single(shared_log.clone());
    handle_control_stream_inner(LogServerIo::Plain(stream), magic_already_read, &backend)
}

/// Serve a persistent `"RVSC"` control stream over an authenticated mTLS 1.3
/// [`MtlsServerStream`] until client EOF, protocol error, or [`SharedShardLog::signal_shutdown`].
pub fn handle_control_stream_mtls(
    stream: MtlsServerStream,
    magic_already_read: bool,
    shared_log: &SharedShardLog,
) -> Result<(), RpcError> {
    let backend = LogServerBackend::Single(shared_log.clone());
    handle_control_stream_inner(
        LogServerIo::Mtls(Box::new(stream)),
        magic_already_read,
        &backend,
    )
}

fn handle_control_stream_inner(
    mut stream: LogServerIo,
    magic_already_read: bool,
    backend: &LogServerBackend,
) -> Result<(), RpcError> {
    let _ = stream.tcp_stream().set_nodelay(true);
    let _ = stream
        .tcp_stream()
        .set_write_timeout(Some(ACTIVE_IO_TIMEOUT));
    let mut first_has_magic = magic_already_read;

    loop {
        let (hdr, msg) = if first_has_magic {
            first_has_magic = false;
            let _ = stream
                .tcp_stream()
                .set_read_timeout(Some(ACTIVE_IO_TIMEOUT));
            read_frame_after_magic(&mut stream, CONTROL_FRAME_MAGIC)?
        } else {
            let _ = stream.tcp_stream().set_read_timeout(Some(IDLE_READ_POLL));
            let mut first_byte = [0u8; 1];
            loop {
                if backend.is_shutdown() {
                    return Ok(());
                }
                match stream.read(&mut first_byte) {
                    Ok(0) => return Ok(()),
                    Ok(_) => break,
                    Err(err)
                        if matches!(
                            err.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(err) => return Err(RpcError::Io(err)),
                }
            }
            let _ = stream
                .tcp_stream()
                .set_read_timeout(Some(ACTIVE_IO_TIMEOUT));
            let mut rest_magic = [0u8; 3];
            stream.read_exact(&mut rest_magic)?;
            let magic = [first_byte[0], rest_magic[0], rest_magic[1], rest_magic[2]];
            read_frame_after_magic(&mut stream, magic)?
        };

        let reply = backend.handle_control_message(msg)?;
        write_control_frame(&mut stream, hdr.correlation_id, &reply)?;
    }
}

struct ClientSlotGuard {
    active_clients: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.active_clients;
        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        cv.notify_all();
    }
}

/// Threaded TCP server exposing [`SharedShardLog`] over the `"RVSC"` binary RPC protocol.
///
/// Supports ephemeral port binding (`127.0.0.1:0`), bounded concurrent client
/// threads, socket read/write timeouts, and clean shutdown on [`Drop`].
pub struct LogServer {
    addr: SocketAddr,
    backend: LogServerBackend,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    active_clients: Arc<(Mutex<usize>, Condvar)>,
}

impl LogServer {
    /// Bind a TCP listener on `addr` (e.g. `"127.0.0.1:0"`) and start serving `shared_log`.
    pub fn bind(addr: impl ToSocketAddrs, shared_log: SharedShardLog) -> std::io::Result<Self> {
        Self::bind_backend(addr, LogServerBackend::Single(shared_log))
    }

    /// Bind an mTLS 1.3 TCP listener on `addr` (e.g. `"127.0.0.1:0"`) and start serving
    /// `shared_log` only to SPIFFE-authenticated peers permitted by `mtls_config`.
    ///
    /// TLS 1.3 handshakes and [`crate::verify_log_peer`] authorization execute on each
    /// connection's worker thread so slow or malicious peers cannot block the accept loop.
    pub fn bind_with_mtls(
        addr: impl ToSocketAddrs,
        shared_log: SharedShardLog,
        mtls_config: LogMtlsConfig,
    ) -> std::io::Result<Self> {
        Self::bind_backend_with_mtls(addr, LogServerBackend::Single(shared_log), mtls_config)
    }

    /// Bind a TCP listener on `addr` and start serving a Raft-replicated [`ReplicatedShardLog`].
    ///
    /// `peer_rpc_addrs` maps peer [`NodeId`]s to their client `"RVSC"` RPC addresses so
    /// `NotLeader` replies can include a `leader_rpc=<addr>` redirect hint.
    pub fn bind_replicated(
        addr: impl ToSocketAddrs,
        replicated_log: Arc<ReplicatedShardLog>,
        peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
    ) -> std::io::Result<Self> {
        Self::bind_backend(
            addr,
            LogServerBackend::Replicated(ReplicatedLogService::new(replicated_log, peer_rpc_addrs)),
        )
    }

    /// Bind an mTLS 1.3 TCP listener on `addr` and start serving a Raft-replicated
    /// [`ReplicatedShardLog`] only to SPIFFE-authenticated peers permitted by `mtls_config`.
    pub fn bind_replicated_with_mtls(
        addr: impl ToSocketAddrs,
        replicated_log: Arc<ReplicatedShardLog>,
        peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
        mtls_config: LogMtlsConfig,
    ) -> std::io::Result<Self> {
        Self::bind_backend_with_mtls(
            addr,
            LogServerBackend::Replicated(ReplicatedLogService::new(replicated_log, peer_rpc_addrs)),
            mtls_config,
        )
    }

    fn bind_backend(addr: impl ToSocketAddrs, backend: LogServerBackend) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        backend.reset_shutdown();

        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_backend = backend.clone();
        let accept_clients = Arc::clone(&active_clients);

        let accept_thread = thread::Builder::new()
            .name("rvisor-log-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let (lock, _) = &*accept_clients;
                            let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                            if *count >= MAX_CONCURRENT_CLIENTS {
                                drop(count);
                                drop(stream);
                                continue;
                            }
                            *count += 1;
                            drop(count);

                            let client_backend = accept_backend.clone();
                            let client_slots = Arc::clone(&accept_clients);
                            let spawn_res = thread::Builder::new()
                                .name("rvisor-log-client".into())
                                .spawn(move || {
                                    let _slot = ClientSlotGuard {
                                        active_clients: client_slots,
                                    };
                                    if stream.set_nonblocking(false).is_ok() {
                                        let _ = handle_control_stream_inner(
                                            LogServerIo::Plain(stream),
                                            false,
                                            &client_backend,
                                        );
                                    }
                                });
                            if spawn_res.is_err() {
                                let (lock, cv) = &*accept_clients;
                                let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                                *count = count.saturating_sub(1);
                                cv.notify_all();
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                        Err(_) => {
                            if accept_stop.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                    }
                }
            })?;

        Ok(Self {
            addr: local_addr,
            backend,
            stop,
            accept_thread: Some(accept_thread),
            active_clients,
        })
    }

    fn bind_backend_with_mtls(
        addr: impl ToSocketAddrs,
        backend: LogServerBackend,
        mtls_config: LogMtlsConfig,
    ) -> std::io::Result<Self> {
        let mtls_listener =
            Arc::new(LogMtlsListener::bind(addr, mtls_config).map_err(mtls_error_to_io)?);
        let local_addr = mtls_listener.local_addr()?;
        mtls_listener.tcp_listener().set_nonblocking(true)?;
        backend.reset_shutdown();

        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_backend = backend.clone();
        let accept_clients = Arc::clone(&active_clients);

        let accept_thread = thread::Builder::new()
            .name("rvisor-log-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match mtls_listener.tcp_listener().accept() {
                        Ok((stream, _peer)) => {
                            let (lock, _) = &*accept_clients;
                            let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                            if *count >= MAX_CONCURRENT_CLIENTS {
                                drop(count);
                                drop(stream);
                                continue;
                            }
                            *count += 1;
                            drop(count);

                            let client_backend = accept_backend.clone();
                            let client_slots = Arc::clone(&accept_clients);
                            let worker_listener = Arc::clone(&mtls_listener);
                            let spawn_res = thread::Builder::new()
                                .name("rvisor-log-client".into())
                                .spawn(move || {
                                    let _slot = ClientSlotGuard {
                                        active_clients: client_slots,
                                    };
                                    if stream.set_nonblocking(false).is_ok()
                                        && let Ok((tls_stream, _verified_peer)) =
                                            worker_listener.accept_stream(stream)
                                    {
                                        let _ = handle_control_stream_inner(
                                            LogServerIo::Mtls(Box::new(tls_stream)),
                                            false,
                                            &client_backend,
                                        );
                                    }
                                });
                            if spawn_res.is_err() {
                                let (lock, cv) = &*accept_clients;
                                let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                                *count = count.saturating_sub(1);
                                cv.notify_all();
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                        Err(_) => {
                            if accept_stop.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                    }
                }
            })?;

        Ok(Self {
            addr: local_addr,
            backend,
            stop,
            accept_thread: Some(accept_thread),
            active_clients,
        })
    }

    /// Return the bound local socket address (useful when bound to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Access the underlying single-node [`SharedShardLog`].
    ///
    /// Panics if this server was created with [`Self::bind_replicated`] or
    /// [`Self::bind_replicated_with_mtls`]; use [`Self::try_shared_log`] or
    /// [`Self::replicated_log`] when the backend mode is dynamic.
    pub fn shared_log(&self) -> &SharedShardLog {
        self.try_shared_log()
            .expect("LogServer::shared_log called on a replicated LogServer")
    }

    /// Access the underlying single-node [`SharedShardLog`], if this server is in single-node mode.
    pub fn try_shared_log(&self) -> Option<&SharedShardLog> {
        match &self.backend {
            LogServerBackend::Single(log) => Some(log),
            LogServerBackend::Replicated(_) => None,
        }
    }

    /// Access the underlying [`ReplicatedShardLog`], if this server is in Raft-replicated mode.
    pub fn replicated_log(&self) -> Option<&Arc<ReplicatedShardLog>> {
        match &self.backend {
            LogServerBackend::Single(_) => None,
            LogServerBackend::Replicated(svc) => Some(svc.replicated()),
        }
    }

    /// Stop accepting new connections, wake all blocked handlers, and wait for
    /// active client threads to finish.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.backend.signal_shutdown();
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let (lock, cv) = &*self.active_clients;
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_count, wait_res) = cv
                .wait_timeout(count, deadline.saturating_duration_since(now))
                .unwrap_or_else(|p| p.into_inner());
            count = next_count;
            if wait_res.timed_out() {
                break;
            }
        }
    }
}

impl Drop for LogServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
