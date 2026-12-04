//! TCP and Unix domain socket accept loop and [`RvrpServer`] lifecycle handle.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mio::net::TcpStream as MioTcpStream;
#[cfg(unix)]
use mio::net::UnixStream as MioUnixStream;
use rustls::ServerConnection;

use super::conn::{ServerConnShared, run_server_conn};
use super::handler::{RpcHandler, RvrpServerConfig};
use crate::wire::{FRAME_GOAWAY, FrameHeader, MioTransport, RawFrame, enqueue_frame};

pub(super) struct ConnSlotGuard {
    active_conns: Arc<AtomicUsize>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn try_acquire_conn_slot(
    active_conns: &Arc<AtomicUsize>,
    max_connections: Option<usize>,
) -> Option<ConnSlotGuard> {
    if let Some(limit) = max_connections {
        let mut cur = active_conns.load(Ordering::Acquire);
        loop {
            if cur >= limit {
                return None;
            }
            match active_conns.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ConnSlotGuard {
                        active_conns: Arc::clone(active_conns),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    } else {
        active_conns.fetch_add(1, Ordering::AcqRel);
        Some(ConnSlotGuard {
            active_conns: Arc::clone(active_conns),
        })
    }
}

/// Running `RVRP` server handle supporting graceful `GOAWAY` drain and clean drop shutdown.
pub struct RvrpServer {
    addr: Option<SocketAddr>,
    #[cfg(unix)]
    unix_path: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    conns: Arc<Mutex<Vec<Arc<ServerConnShared>>>>,
    active_conns: Arc<AtomicUsize>,
    accept_handle: Option<JoinHandle<()>>,
}

impl RvrpServer {
    pub fn start(cfg: RvrpServerConfig, handler: Arc<dyn RpcHandler>) -> Result<Self, String> {
        let listener = TcpListener::bind(&cfg.listen_addr)
            .map_err(|e| format!("bind RVRP server `{}`: {e}", cfg.listen_addr))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let draining = Arc::new(AtomicBool::new(false));
        let conns: Arc<Mutex<Vec<Arc<ServerConnShared>>>> = Arc::new(Mutex::new(Vec::new()));
        let active_conns = Arc::new(AtomicUsize::new(0));

        let stop_c = Arc::clone(&stop);
        let draining_c = Arc::clone(&draining);
        let conns_c = Arc::clone(&conns);
        let active_c = Arc::clone(&active_conns);

        let accept_handle = thread::Builder::new()
            .name("rvrpc-accept".to_owned())
            .spawn(move || {
                let mut conn_threads: Vec<JoinHandle<()>> = Vec::new();
                while !stop_c.load(Ordering::Acquire) && !draining_c.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((std_tcp, _)) => {
                            conn_threads.retain(|h| !h.is_finished());
                            let Some(slot) = try_acquire_conn_slot(&active_c, cfg.max_connections)
                            else {
                                drop(std_tcp);
                                continue;
                            };
                            let _ = std_tcp.set_nodelay(true);
                            if std_tcp.set_nonblocking(true).is_err() {
                                continue;
                            }
                            let mio_tcp = MioTcpStream::from_std(std_tcp);
                            let transport = match &cfg.tls {
                                Some(tls_cfg) => match ServerConnection::new(Arc::clone(tls_cfg)) {
                                    Ok(sc) => MioTransport::TlsServer(mio_tcp, Box::new(sc)),
                                    Err(_) => continue,
                                },
                                None => MioTransport::Plain(mio_tcp),
                            };
                            let cfg_t = cfg.clone();
                            let handler_t = Arc::clone(&handler);
                            let conns_t = Arc::clone(&conns_c);
                            let stop_t = Arc::clone(&stop_c);
                            let draining_t = Arc::clone(&draining_c);
                            if let Ok(h) = thread::Builder::new()
                                .name("rvrpc-srv-conn".to_owned())
                                .spawn(move || {
                                    let _slot = slot;
                                    run_server_conn(
                                        transport, cfg_t, handler_t, conns_t, stop_t, draining_t,
                                    );
                                })
                            {
                                conn_threads.push(h);
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                drop(listener);
                for h in conn_threads {
                    let _ = h.join();
                }
            })
            .map_err(|e| format!("spawn accept thread: {e}"))?;

        Ok(Self {
            addr: Some(addr),
            #[cfg(unix)]
            unix_path: None,
            stop,
            draining,
            conns,
            active_conns,
            accept_handle: Some(accept_handle),
        })
    }

    /// Start an `RVRP` server listening on a local Unix domain socket (`unix://` IPC).
    ///
    /// Fails with `AddrInUse` if `path` already exists (callers manage stale socket cleanup
    /// prior to bind); removes the bound socket file on [`Self::shutdown`] / [`Drop`].
    #[cfg(unix)]
    pub fn start_unix(
        path: impl AsRef<Path>,
        cfg: RvrpServerConfig,
        handler: Arc<dyn RpcHandler>,
    ) -> Result<Self, String> {
        if cfg.tls.is_some() {
            return Err(
                "TLS over Unix domain sockets is not supported; use plaintext unix://".to_owned(),
            );
        }
        let path_buf = path.as_ref().to_path_buf();
        let listener = UnixListener::bind(&path_buf)
            .map_err(|e| format!("bind RVRP unix server `{}`: {e}", path_buf.display()))?;
        if let Err(e) = listener.set_nonblocking(true) {
            drop(listener);
            let _ = std::fs::remove_file(&path_buf);
            return Err(format!("set_nonblocking: {e}"));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let draining = Arc::new(AtomicBool::new(false));
        let conns: Arc<Mutex<Vec<Arc<ServerConnShared>>>> = Arc::new(Mutex::new(Vec::new()));
        let active_conns = Arc::new(AtomicUsize::new(0));

        let stop_c = Arc::clone(&stop);
        let draining_c = Arc::clone(&draining);
        let conns_c = Arc::clone(&conns);
        let active_c = Arc::clone(&active_conns);

        let accept_handle = thread::Builder::new()
            .name("rvrpc-accept-unix".to_owned())
            .spawn(move || {
                let mut conn_threads: Vec<JoinHandle<()>> = Vec::new();
                while !stop_c.load(Ordering::Acquire) && !draining_c.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((std_unix, _)) => {
                            conn_threads.retain(|h| !h.is_finished());
                            let Some(slot) = try_acquire_conn_slot(&active_c, cfg.max_connections)
                            else {
                                drop(std_unix);
                                continue;
                            };
                            if std_unix.set_nonblocking(true).is_err() {
                                continue;
                            }
                            let mio_unix = MioUnixStream::from_std(std_unix);
                            let transport = MioTransport::PlainUnix(mio_unix);
                            let cfg_t = cfg.clone();
                            let handler_t = Arc::clone(&handler);
                            let conns_t = Arc::clone(&conns_c);
                            let stop_t = Arc::clone(&stop_c);
                            let draining_t = Arc::clone(&draining_c);
                            if let Ok(h) = thread::Builder::new()
                                .name("rvrpc-srv-uconn".to_owned())
                                .spawn(move || {
                                    let _slot = slot;
                                    run_server_conn(
                                        transport, cfg_t, handler_t, conns_t, stop_t, draining_t,
                                    );
                                })
                            {
                                conn_threads.push(h);
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                drop(listener);
                for h in conn_threads {
                    let _ = h.join();
                }
            })
            .map_err(|e| {
                let _ = std::fs::remove_file(&path_buf);
                format!("spawn unix accept thread: {e}")
            })?;

        Ok(Self {
            addr: None,
            unix_path: Some(path_buf),
            stop,
            draining,
            conns,
            active_conns,
            accept_handle: Some(accept_handle),
        })
    }

    /// Return the bound TCP socket address, or `0.0.0.0:0` for Unix-socket servers
    /// (prefer [`Self::listen_addr`] / [`Self::unix_path`] for transport-agnostic callers).
    pub fn addr(&self) -> SocketAddr {
        self.addr
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)))
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    #[cfg(unix)]
    pub fn unix_path(&self) -> Option<&Path> {
        self.unix_path.as_deref()
    }

    pub fn active_connections(&self) -> usize {
        self.active_conns.load(Ordering::Acquire)
    }

    /// Initiate graceful drain (`GOAWAY`): stop accepting new connections and
    /// refuse new streams on every open connection while letting all currently
    /// active streams finish cleanly.
    pub fn initiate_graceful_drain(&self) {
        self.draining.store(true, Ordering::Release);
        let list = self.conns.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for conn in list {
            let mut g = conn.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.draining {
                g.draining = true;
                // SeqCst Dekker pair with `handle_open_frame`: publish `draining=true`
                // BEFORE sampling `last_accepted_stream_id` so no stream > `last_id`
                // can slip into inline execution.
                conn.draining.store(true, Ordering::SeqCst);
                let last_id = conn
                    .last_accepted_stream_id
                    .load(Ordering::SeqCst)
                    .max(g.last_accepted_stream_id);
                g.last_accepted_stream_id = last_id;
                let f = RawFrame {
                    header: FrameHeader {
                        frame_type: FRAME_GOAWAY,
                        flags: 0,
                        method_id: 0,
                        stream_id: 0,
                        payload_len: 0,
                        aux: last_id,
                    },
                    payload: Vec::new(),
                };
                enqueue_frame(&mut g.outbound, &f);
            }
            drop(g);
            let _ = conn.waker.wake();
        }
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        let list = self.conns.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for conn in list {
            conn.closed.store(true, Ordering::Release);
            let _ = conn.waker.wake();
            conn.cv.notify_all();
        }
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        #[cfg(unix)]
        if let Some(path) = self.unix_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for RvrpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
