#![forbid(unsafe_code)]

//! Public HTTP/1.1 API front (`rvisor-infra-api` — Package N2):
//! create/resume ingest, readiness wait, status queries, worker listing,
//! bearer authentication, and direct `TerminateRequest` routing to workers.
//!
//! Per the control-plane architectural boundary (Issue #20 §5), this crate
//! never invents `JobId`s and never calls the scheduler over a private RPC:
//! `rvisor-infra-log` (`RVSC` frames or an embedded `SharedShardLog`) is the
//! sole control-plane interface, and `POST /v1/sandboxes/<id>/terminate`
//! delivers `WorkerMessage::TerminateRequest` (`RVSP` frame) directly to the
//! hosting worker's TCP listener.

mod backend;
mod http;
mod json;
mod routes;
mod worker_rpc;

use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use backend::{ApiBackend, BackendError, probe_remote_log};

use backend::LogBackend;
use routes::{ApiState, dispatch_request};

/// Default maximum number of concurrently handled HTTP/1.1 client connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_LOG_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WORKER_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_TERMINATE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for [`ApiServer`].
#[derive(Clone, Debug)]
pub struct ApiConfig {
    /// Local TCP address to bind (supports ephemeral port `127.0.0.1:0`).
    pub listen_addr: SocketAddr,
    /// Backing request log (remote `"RVSC"` `LogServer` or embedded `SharedShardLog`).
    pub backend: ApiBackend,
    /// Optional API key required as `Authorization: Bearer <key>` on `/v1/*`.
    /// `/healthz` is always unauthenticated.
    pub api_key: Option<String>,
    /// Hard cap on concurrently serviced HTTP client connections.
    pub max_connections: usize,
    /// Overall per-request read deadline covering headers + body (prevents slowloris stalls).
    pub request_read_timeout: Duration,
    /// Per-RPC connect/read/write timeout when calling a remote `LogServer`.
    pub log_rpc_timeout: Duration,
    /// Connect/read/write timeout when delivering direct `TerminateRequest` frames to workers.
    pub worker_rpc_timeout: Duration,
    /// Maximum time `POST /v1/sandboxes/<id>/terminate` waits for a `Pending` job to be placed.
    pub terminate_wait_timeout: Duration,
}

impl ApiConfig {
    /// Construct a configuration with sensible production and test defaults.
    pub fn new(listen_addr: SocketAddr, backend: ApiBackend) -> Self {
        Self {
            listen_addr,
            backend,
            api_key: None,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            request_read_timeout: http::DEFAULT_REQUEST_READ_TIMEOUT,
            log_rpc_timeout: DEFAULT_LOG_RPC_TIMEOUT,
            worker_rpc_timeout: DEFAULT_WORKER_RPC_TIMEOUT,
            terminate_wait_timeout: DEFAULT_TERMINATE_WAIT_TIMEOUT,
        }
    }

    /// Configure an optional Bearer API key (empty or whitespace-only keys are treated as unset).
    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = normalize_api_key(api_key);
        self
    }

    /// Override the maximum concurrent HTTP client connections.
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.max(1);
        self
    }

    /// Override the overall per-request HTTP header+body read timeout.
    pub fn with_request_read_timeout(mut self, timeout: Duration) -> Self {
        self.request_read_timeout = timeout;
        self
    }

    /// Override the timeout for remote `LogClient` RPCs.
    pub fn with_log_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.log_rpc_timeout = timeout;
        self
    }

    /// Override the timeout for direct worker `TerminateRequest` TCP calls.
    pub fn with_worker_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.worker_rpc_timeout = timeout;
        self
    }

    /// Override the maximum time `terminate` waits for a newly created job to be placed.
    pub fn with_terminate_wait_timeout(mut self, timeout: Duration) -> Self {
        self.terminate_wait_timeout = timeout;
        self
    }
}

fn normalize_api_key(key: Option<String>) -> Option<String> {
    key.and_then(|k| {
        let trimmed = k.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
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

/// Running HTTP/1.1 API v1 server instance with bounded worker threads and clean shutdown.
pub struct ApiServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    active_clients: Arc<(Mutex<usize>, Condvar)>,
}

impl ApiServer {
    /// Bind `config.listen_addr` and start serving HTTP/1.1 API v1 requests.
    pub fn start(config: ApiConfig) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));
        let max_connections = config.max_connections.max(1);
        let request_read_timeout = config.request_read_timeout;

        let state = Arc::new(ApiState {
            backend: LogBackend::from_config(config.backend, config.log_rpc_timeout),
            api_key: normalize_api_key(config.api_key),
            worker_rpc_timeout: config.worker_rpc_timeout,
            terminate_wait_timeout: config.terminate_wait_timeout,
            stop: Arc::clone(&stop),
        });

        let accept_stop = Arc::clone(&stop);
        let accept_clients = Arc::clone(&active_clients);
        let accept_state = Arc::clone(&state);

        let accept_thread = thread::Builder::new()
            .name("rvisor-api-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let (lock, _) = &*accept_clients;
                            let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                            if *count >= max_connections {
                                drop(count);
                                drop(stream);
                                continue;
                            }
                            *count += 1;
                            drop(count);

                            let client_stop = Arc::clone(&accept_stop);
                            let client_state = Arc::clone(&accept_state);
                            let client_slots = Arc::clone(&accept_clients);
                            let spawn_res = thread::Builder::new()
                                .name("rvisor-api-conn".into())
                                .spawn(move || {
                                    let _slot = ClientSlotGuard {
                                        active_clients: client_slots,
                                    };
                                    if stream.set_nonblocking(false).is_ok() {
                                        http::serve_connection(
                                            stream,
                                            &client_stop,
                                            request_read_timeout,
                                            |req| dispatch_request(req, &client_state),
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
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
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
            stop,
            accept_thread: Some(accept_thread),
            active_clients,
        })
    }

    /// Return the actual bound socket address (useful when binding port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Block until the accept loop terminates (used by the standalone CLI binary).
    pub fn wait(&mut self) {
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }

    /// Stop accepting new connections and wait cleanly for active client threads to finish.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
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

impl Drop for ApiServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
