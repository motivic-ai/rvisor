//! Generic trait-based multiplexed `rvisor-rpc` (`RVRP`) server.
//!
//! Any rvisor service (`rvisor-infra-api`, `rvisor-infra-data`, test backends) plugs
//! directly into [`RvrpServer`] by implementing [`RpcHandler`]. Supports plaintext TCP
//! and `rustls` TLS 1.3 (`ring`), connect-time `HELLO` version negotiation, zero-thread-spawn
//! unary inline dispatch, concurrent bidirectional streams with per-stream + per-connection
//! credit flow control, deadline enforcement, far-end `CANCEL`, structured `END_STREAM`
//! details, `PING`/`PING(ACK)` keepalive, `GOAWAY` graceful drain, and non-disconnecting
//! `max_message_bytes` enforcement.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::net::TcpStream as MioTcpStream;
#[cfg(unix)]
use mio::net::UnixStream as MioUnixStream;
use mio::{Events, Interest, Poll, Token, Waker};
use rustls::{ServerConfig, ServerConnection};

use crate::wire::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CONN_WINDOW, DEFAULT_MAX_MSG_BYTES, DEFAULT_STREAM_WINDOW,
    FLAG_ACK, FLAG_DURABLE, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_NO_META, FLAG_STALE_OK,
    FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM, FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO,
    FRAME_OPEN, FRAME_PING, FRAME_WINDOW_UPDATE, FrameHeader, HelloPayload, MAX_HARD_FRAME_PAYLOAD,
    MAX_READ_BYTES_PER_TICK, MIN_PROTOCOL_VERSION, MioTransport, OutBuf, RawFrame, RpcError,
    StatusCode, StreamEvent, StreamState, decode_open_payload_with_flags,
    effective_read_cap_per_tick, encode_end_stream_payload, enqueue_frame, enqueue_frame_parts,
    enqueue_window_update,
};

/// Server configuration for [`RvrpServer`].
#[derive(Clone)]
pub struct RvrpServerConfig {
    pub listen_addr: String,
    pub min_version: u16,
    pub max_version: u16,
    pub max_message_bytes: u32,
    pub initial_stream_window: u32,
    pub initial_conn_window: u32,
    pub tls: Option<Arc<ServerConfig>>,
    /// Optional cap on concurrent active client connections. When `Some(n)`, inbound
    /// connections beyond `n` are dropped immediately before spawning a connection thread.
    pub max_connections: Option<usize>,
    /// Minimum bytes read per `mio` poll tick before parsing frames. Automatically scales
    /// up to `min(negotiated_max_message_bytes, 4 MiB)` so large batched frames ingest in 1 tick.
    pub max_read_bytes_per_tick: usize,
}

impl Default for RvrpServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:0".to_owned(),
            min_version: MIN_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: DEFAULT_MAX_MSG_BYTES,
            initial_stream_window: DEFAULT_STREAM_WINDOW,
            initial_conn_window: DEFAULT_CONN_WINDOW,
            tls: None,
            max_connections: None,
            max_read_bytes_per_tick: MAX_READ_BYTES_PER_TICK,
        }
    }
}

/// Per-call request metadata passed to [`RpcHandler`].
#[derive(Clone, Debug)]
pub struct RequestContext {
    pub method_id: u16,
    pub stream_id: u32,
    pub flags: u8,
    pub deadline_at: Instant,
    pub auth_token: Option<String>,
    pub metadata: Vec<(String, String)>,
}

impl RequestContext {
    #[inline]
    pub fn is_durable(&self) -> bool {
        (self.flags & FLAG_DURABLE) != 0
    }

    #[inline]
    pub fn is_stale_ok(&self) -> bool {
        (self.flags & FLAG_STALE_OK) != 0
    }

    pub fn meta(&self, key: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

/// Outcome returned by [`RpcHandler::handle_unary_async`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryAction {
    /// Reply bytes written into `reply_out` are ready to send inline (zero thread spawn).
    Ready,
    /// Handler parked the request via [`LazyResponder::park`] and will complete it later.
    Pending,
}

/// Zero-overhead parking handle passed to [`RpcHandler::handle_unary_async`].
///
/// On the 99% hot path where a call completes immediately, the handler simply writes into
/// `reply_out` and returns `Ok(UnaryAction::Ready)` with zero allocation, zero mutex lock,
/// and zero thread spawn. When a long-poll call (`wait_ms > 0` on an empty ring/queue or
/// contended lock) needs to park without blocking the connection event loop, calling
/// [`Self::park`] registers the stream for `CANCEL` / `GOAWAY` tracking and returns a
/// [`UnaryResponder`] that can be resolved from any thread later.
pub struct LazyResponder<'a> {
    shared: &'a Arc<ServerConnShared>,
    stream_id: u32,
    max_message_bytes: usize,
    deadline_at: Instant,
    parked: Cell<bool>,
}

impl<'a> LazyResponder<'a> {
    /// Park this unary RPC asynchronously without spawning a thread.
    pub fn park(&self) -> Result<UnaryResponder, RpcError> {
        if self.parked.get() {
            return Err(RpcError::new(
                StatusCode::Internal,
                "unary call already parked",
            ));
        }
        let cancelled = {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.draining && self.stream_id > g.last_accepted_stream_id {
                return Err(RpcError::new(
                    StatusCode::Unavailable,
                    "server is draining (GOAWAY)",
                ));
            }
            if g.streams.contains_key(&self.stream_id) {
                return Err(RpcError::new(
                    StatusCode::InvalidArgument,
                    format!("duplicate active stream_id {}", self.stream_id),
                ));
            }
            let st = StreamState::new(g.peer_stream_window);
            let cancelled = Arc::clone(&st.cancelled);
            g.streams.insert(self.stream_id, st);
            g.active_handlers += 1;
            self.shared
                .active_streams
                .store(g.streams.len(), Ordering::Release);
            cancelled
        };
        self.parked.set(true);
        Ok(UnaryResponder {
            shared: Arc::clone(self.shared),
            stream_id: self.stream_id,
            max_message_bytes: self.max_message_bytes,
            deadline_at: self.deadline_at,
            cancelled,
            completed: false,
        })
    }

    pub fn is_parked(&self) -> bool {
        self.parked.get()
    }
}

/// Thread-safe completion capability for a parked unary RPC (returned by [`LazyResponder::park`]).
///
/// Resolving via [`Self::finish_ok`] / [`Self::finish_err`] enqueues the single authoritative
/// reply frame, decrements `active_handlers` (allowing graceful `GOAWAY` drain to finish),
/// and wakes the connection's `mio` loop. Dropping without resolving automatically emits
/// [`StatusCode::Internal`] so clients never hang and `active_handlers` never leaks.
pub struct UnaryResponder {
    shared: Arc<ServerConnShared>,
    stream_id: u32,
    max_message_bytes: usize,
    deadline_at: Instant,
    cancelled: Arc<AtomicBool>,
    completed: bool,
}

impl UnaryResponder {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn deadline_at(&self) -> Instant {
        self.deadline_at
    }

    pub fn deadline_exceeded(&self) -> bool {
        Instant::now() >= self.deadline_at
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.shared.closed.load(Ordering::Acquire)
    }

    pub fn finish_ok(mut self, body: &[u8]) {
        self.finish_inner(Ok(body));
    }

    pub fn finish_err(mut self, err: RpcError) {
        self.finish_inner(Err(err));
    }

    pub fn finish(mut self, result: Result<&[u8], RpcError>) {
        self.finish_inner(result);
    }

    fn finish_inner(&mut self, result: Result<&[u8], RpcError>) {
        if self.completed {
            return;
        }
        self.completed = true;
        let mut wake = true;
        {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.streams.remove(&self.stream_id);
            g.active_handlers = g.active_handlers.saturating_sub(1);
            self.shared
                .active_streams
                .store(g.streams.len(), Ordering::Release);
            if !self.shared.closed.load(Ordering::Acquire) {
                let idle = g.outbound.is_empty();
                send_unary_reply_slice(
                    &mut g.outbound,
                    self.stream_id,
                    self.max_message_bytes,
                    result,
                );
                // The connection thread clears `in_parse` before it takes this lock to write,
                // so a reply queued while it is set is written by that pass.
                if self.shared.in_parse.load(Ordering::Acquire) {
                    wake = !EXPERIMENT_SKIP_WAKE.load(Ordering::Relaxed);
                } else if idle
                    && EXPERIMENT_DIRECT_WRITE.load(Ordering::Relaxed)
                    && let Some(sock) = &self.shared.direct
                {
                    let mut sock = sock;
                    let _ = crate::wire::drive_plain_write(&mut sock, &mut g.outbound);
                    wake = !g.outbound.is_empty() || g.draining;
                }
            }
        }
        if wake {
            let _ = self.shared.waker.wake();
        }
    }
}

impl Drop for UnaryResponder {
    fn drop(&mut self) {
        if !self.completed {
            self.finish_inner(Err(RpcError::new(
                StatusCode::Internal,
                "parked unary responder dropped without completing",
            )));
        }
    }
}

/// Service handler trait implemented by control-plane, data-plane, and test services.
pub trait RpcHandler: Send + Sync + 'static {
    /// Return `true` if `method_id` uses the bidirectional streaming handler
    /// (`handle_stream`) instead of the inline unary fast path (`handle_unary` /
    /// `handle_unary_into` / `handle_unary_async`).
    fn is_streaming(&self, _method_id: u16) -> bool {
        false
    }

    /// Handle a unary RPC inline on the connection I/O thread (zero thread spawn).
    fn handle_unary(&self, ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError>;

    /// Zero-allocation unary variant that writes its response bytes directly into a
    /// connection-reused `reply_out` buffer. Defaults to calling [`Self::handle_unary`].
    fn handle_unary_into(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
    ) -> Result<(), RpcError> {
        let bytes = self.handle_unary(ctx, req_body)?;
        reply_out.extend_from_slice(&bytes);
        Ok(())
    }

    /// Non-spawning lazy-parking unary hook for services with runtime-conditional
    /// long-poll waits (e.g., `RingFetch`, `QueueGet`, `LockAcquire`, `FutureAwait`).
    ///
    /// Hot calls write into `reply_out` and return `Ok(UnaryAction::Ready)` inline with
    /// zero allocation and zero thread spawn. Calls that must wait call `responder.park()?`
    /// and return `Ok(UnaryAction::Pending)`. Defaults to [`Self::handle_unary_into`].
    fn handle_unary_async(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
        _responder: &LazyResponder<'_>,
    ) -> Result<UnaryAction, RpcError> {
        self.handle_unary_into(ctx, req_body, reply_out)?;
        Ok(UnaryAction::Ready)
    }

    /// End-of-read-chunk durability hook for pipelined `FLAG_DURABLE` bursts.
    ///
    /// Called on the connection thread, once per read chunk, before the chunk's buffered
    /// unary replies are sent, whenever at least one inline unary call in it carried
    /// `FLAG_DURABLE` and either returned `Ok(UnaryAction::Ready)` or was parked with
    /// [`LazyResponder::park`]. Services such as `rvisor-infra-data` can coalesce N durable
    /// appends from one read chunk into a single group-commit `fdatasync`.
    ///
    /// A handler that must commit before it can build a reply parks its durable calls,
    /// commits them here and finishes their [`UnaryResponder`]s before returning. Those
    /// replies are sent in the order they were finished, ahead of the chunk's `Ready`
    /// replies, with no hop to another thread. Per-connection state can live in a
    /// `thread_local!`: every inline call and this hook run on the connection's own thread.
    ///
    /// A chunk is also cut, and the hook run, before a `PING(ACK)`, an oversize-frame
    /// error, a streaming `OPEN` and a connection-closing protocol error, so nothing
    /// overtakes the replies of the calls before it.
    ///
    /// Returning `Err(e)` turns the chunk's `Ready` `FLAG_DURABLE` `Ok` replies into
    /// `Err(e)`. Parked calls are not touched: their responders belong to the handler.
    fn flush_durable_batch(&self) -> Result<(), RpcError> {
        Ok(())
    }

    /// Handle a streaming RPC on its own handler thread.
    fn handle_stream(
        &self,
        ctx: &RequestContext,
        stream: &mut ServerStream,
    ) -> Result<(), RpcError> {
        let _ = stream;
        Err(RpcError::new(
            StatusCode::Unimplemented,
            format!("streaming method {} not implemented", ctx.method_id),
        ))
    }
}

pub static EXPERIMENT_SKIP_WAKE: AtomicBool = AtomicBool::new(false);
pub static EXPERIMENT_DIRECT_WRITE: AtomicBool = AtomicBool::new(false);

struct ServerConnShared {
    in_parse: AtomicBool,
    direct: Option<std::net::TcpStream>,
    inner: Mutex<ServerConnInner>,
    cv: Condvar,
    waker: Waker,
    closed: AtomicBool,
    force_drop_tcp: AtomicBool,
    draining: AtomicBool,
    last_accepted_stream_id: AtomicU32,
    active_streams: AtomicUsize,
}

struct ServerConnInner {
    outbound: OutBuf,
    streams: HashMap<u32, StreamState>,
    conn_send_window: usize,
    conn_recv_unacked: usize,
    peer_stream_window: usize,
    local_stream_window: usize,
    local_conn_window: usize,
    max_message_bytes: usize,
    handshake_done: bool,
    draining: bool,
    last_accepted_stream_id: u32,
    active_handlers: usize,
}

/// Server-side bidirectional stream handle passed to [`RpcHandler::handle_stream`].
pub struct ServerStream {
    shared: Arc<ServerConnShared>,
    stream_id: u32,
    deadline_at: Instant,
    cancelled: Arc<AtomicBool>,
    ended: bool,
}

impl ServerStream {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.shared.closed.load(Ordering::Acquire)
    }

    pub fn deadline_exceeded(&self) -> bool {
        Instant::now() >= self.deadline_at
    }

    pub fn deadline_at(&self) -> Instant {
        self.deadline_at
    }

    /// Abruptly drop the underlying TCP connection without sending `END_STREAM`
    /// (for truncation / fault-injection conformance testing).
    pub fn force_drop_connection(&mut self) {
        self.ended = true;
        self.shared.force_drop_tcp.store(true, Ordering::Release);
        let _ = self.shared.waker.wake();
    }

    /// Read next client `DATA` payload or `None` on client `HALF_CLOSE`.
    pub fn recv_next(&mut self) -> Result<Option<Vec<u8>>, RpcError> {
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // Drain queued stream events BEFORE checking `is_cancelled()` so specific
            // terminal errors (`ResourceExhausted`, `DeadlineExceeded`, etc.) pushed by
            // `parse_server_frames` are surfaced verbatim instead of masked as `Cancelled`.
            let next_ev = g
                .streams
                .get_mut(&self.stream_id)
                .and_then(|s| s.recv_queue.pop_front());
            if let Some(ev) = next_ev {
                match ev {
                    StreamEvent::Data(bytes) => {
                        let len = bytes.len();
                        let mut wake = false;
                        let st_thresh = (g.local_stream_window / 2).max(1);
                        let conn_thresh = (g.local_conn_window / 2).max(1);
                        let mut st_delta = 0u32;
                        if let Some(st) = g.streams.get_mut(&self.stream_id) {
                            st.buffered_recv_bytes = st.buffered_recv_bytes.saturating_sub(len);
                            st.recv_unacked = st.recv_unacked.saturating_add(len);
                            if st.recv_unacked >= st_thresh {
                                st_delta = st.recv_unacked as u32;
                                st.recv_unacked = 0;
                            }
                        }
                        if st_delta > 0 {
                            enqueue_window_update(&mut g.outbound, self.stream_id, st_delta);
                            wake = true;
                        }
                        g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(len);
                        if g.conn_recv_unacked >= conn_thresh {
                            let c_delta = g.conn_recv_unacked as u32;
                            g.conn_recv_unacked = 0;
                            enqueue_window_update(&mut g.outbound, 0, c_delta);
                            wake = true;
                        }
                        drop(g);
                        if wake {
                            let _ = self.shared.waker.wake();
                        }
                        return Ok(Some(bytes));
                    }
                    StreamEvent::DataAndEndOk(bytes) => return Ok(Some(bytes)),
                    StreamEvent::HalfClose => return Ok(None),
                    StreamEvent::EndStream(c, m, d) => return Err(RpcError::with_details(c, m, d)),
                    StreamEvent::TransportError(m) => {
                        return Err(RpcError::new(StatusCode::Unavailable, m));
                    }
                }
            }
            if self.is_cancelled() {
                return Err(RpcError::new(StatusCode::Cancelled, "cancelled by client"));
            }
            let now = Instant::now();
            if now >= self.deadline_at {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "server deadline exceeded",
                ));
            }
            let (ng, _) = self
                .shared
                .cv
                .wait_timeout(
                    g,
                    self.deadline_at
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20)),
                )
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }

    /// Send one response chunk respecting BOTH per-stream and per-connection flow control.
    pub fn send_data(&mut self, data: &[u8]) -> Result<(), RpcError> {
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if data.len() > g.max_message_bytes {
            return Err(RpcError::new(
                StatusCode::ResourceExhausted,
                "server response exceeds max_message_bytes",
            ));
        }
        loop {
            if self.is_cancelled() {
                return Err(RpcError::new(StatusCode::Cancelled, "cancelled by client"));
            }
            let st_win = g
                .streams
                .get(&self.stream_id)
                .map(|s| s.send_window)
                .unwrap_or(0);
            if st_win >= data.len() && g.conn_send_window >= data.len() {
                if let Some(st) = g.streams.get_mut(&self.stream_id) {
                    st.send_window -= data.len();
                }
                g.conn_send_window -= data.len();
                break;
            }
            let now = Instant::now();
            if now >= self.deadline_at {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "deadline exceeded waiting for client flow-control window",
                ));
            }
            let (ng, _) = self
                .shared
                .cv
                .wait_timeout(
                    g,
                    self.deadline_at
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20)),
                )
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
        let f = RawFrame {
            header: FrameHeader {
                frame_type: FRAME_DATA,
                flags: 0,
                method_id: 0,
                stream_id: self.stream_id,
                payload_len: data.len() as u32,
                aux: 0,
            },
            payload: data.to_vec(),
        };
        enqueue_frame(&mut g.outbound, &f);
        drop(g);
        let _ = self.shared.waker.wake();
        Ok(())
    }

    fn finish_result(&mut self, res: Result<(), RpcError>) {
        if self.ended {
            return;
        }
        self.ended = true;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let max_msg = g.max_message_bytes;
        let (code, flags, payload) = match res {
            Ok(()) => (StatusCode::Ok, 0u8, Vec::new()),
            Err(err) => {
                let (f, p) = encode_bounded_end_stream_error(&err, max_msg);
                (err.code, f, p)
            }
        };
        let hdr = FrameHeader {
            frame_type: FRAME_END_STREAM,
            flags,
            method_id: 0,
            stream_id: self.stream_id,
            payload_len: payload.len() as u32,
            aux: code as u32,
        };
        enqueue_frame_parts(&mut g.outbound, &hdr, &payload);
        g.streams.remove(&self.stream_id);
        g.active_handlers = g.active_handlers.saturating_sub(1);
        self.shared
            .active_streams
            .store(g.streams.len(), Ordering::Release);
        self.shared.cv.notify_all();
        drop(g);
        let _ = self.shared.waker.wake();
    }
}

impl Drop for ServerStream {
    fn drop(&mut self) {
        if !self.ended {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.streams.remove(&self.stream_id);
            g.active_handlers = g.active_handlers.saturating_sub(1);
            self.shared
                .active_streams
                .store(g.streams.len(), Ordering::Release);
            self.shared.cv.notify_all();
        }
    }
}

struct ConnSlotGuard {
    active_conns: Arc<AtomicUsize>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_conn_slot(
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
                            let direct = if cfg.tls.is_none() {
                                std_tcp.try_clone().ok()
                            } else {
                                None
                            };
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
                                        direct,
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
                            let direct = None;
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
                                        direct,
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

struct ConnParseState {
    handshake_done: bool,
    max_message_bytes: usize,
    reply_slab: Vec<u8>,
    staged: Vec<StagedUnaryReply>,
    staged_stream_ids: HashSet<u32>,
}

struct StagedUnaryReply {
    stream_id: u32,
    durable: bool,
    result: Result<(usize, usize), RpcError>,
}

fn run_server_conn(
    mut transport: MioTransport,
    cfg: RvrpServerConfig,
    handler: Arc<dyn RpcHandler>,
    registry: Arc<Mutex<Vec<Arc<ServerConnShared>>>>,
    server_stop: Arc<AtomicBool>,
    server_draining: Arc<AtomicBool>,
    direct: Option<std::net::TcpStream>,
) {
    let Ok(mut poll) = Poll::new() else {
        return;
    };
    if transport
        .register(
            poll.registry(),
            Token(0),
            Interest::READABLE | Interest::WRITABLE,
        )
        .is_err()
    {
        return;
    }
    let Ok(waker) = Waker::new(poll.registry(), Token(1)) else {
        return;
    };

    let shared = Arc::new(ServerConnShared {
        in_parse: AtomicBool::new(false),
        direct,
        inner: Mutex::new(ServerConnInner {
            outbound: OutBuf::with_capacity(65536),
            streams: HashMap::new(),
            conn_send_window: cfg.initial_conn_window as usize,
            conn_recv_unacked: 0,
            peer_stream_window: cfg.initial_stream_window as usize,
            local_stream_window: cfg.initial_stream_window as usize,
            local_conn_window: cfg.initial_conn_window as usize,
            max_message_bytes: cfg.max_message_bytes as usize,
            handshake_done: false,
            draining: false,
            last_accepted_stream_id: 0,
            active_handlers: 0,
        }),
        cv: Condvar::new(),
        waker,
        closed: AtomicBool::new(false),
        force_drop_tcp: AtomicBool::new(false),
        draining: AtomicBool::new(false),
        last_accepted_stream_id: AtomicU32::new(0),
        active_streams: AtomicUsize::new(0),
    });

    {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        if server_stop.load(Ordering::Acquire) {
            return;
        }
        if server_draining.load(Ordering::Acquire) {
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.draining = true;
            shared.draining.store(true, Ordering::Release);
            let hdr = FrameHeader {
                frame_type: FRAME_GOAWAY,
                flags: 0,
                method_id: 0,
                stream_id: 0,
                payload_len: 0,
                aux: 0,
            };
            enqueue_frame_parts(&mut g.outbound, &hdr, &[]);
        }
        reg.push(Arc::clone(&shared));
    }

    let mut events = Events::with_capacity(64);
    let mut read_buf: Vec<u8> = Vec::with_capacity(65536);
    let mut read_pos: usize = 0;
    let mut handler_threads: Vec<JoinHandle<()>> = Vec::new();
    let mut hit_read_cap = false;
    let mut parse_state = ConnParseState {
        handshake_done: false,
        max_message_bytes: cfg.max_message_bytes as usize,
        reply_slab: Vec::with_capacity(16384),
        staged: Vec::with_capacity(64),
        staged_stream_ids: HashSet::with_capacity(64),
    };

    loop {
        if shared.closed.load(Ordering::Acquire)
            || shared.force_drop_tcp.load(Ordering::Acquire)
            || server_stop.load(Ordering::Acquire)
        {
            break;
        }
        let poll_timeout = if hit_read_cap {
            Duration::ZERO
        } else {
            Duration::from_millis(25)
        };
        if let Err(e) = poll.poll(&mut events, Some(poll_timeout)) {
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shared.force_drop_tcp.load(Ordering::Acquire) || server_stop.load(Ordering::Acquire) {
            break;
        }

        let mut readable = hit_read_cap || events.is_empty();
        for ev in events.iter() {
            if ev.token() == Token(0) && ev.is_readable() {
                readable = true;
            }
        }

        hit_read_cap = false;
        if readable {
            shared.in_parse.store(true, Ordering::Release);
            let read_cap = effective_read_cap_per_tick(
                cfg.max_read_bytes_per_tick,
                parse_state.max_message_bytes,
            );
            match transport.drive_read_bounded(&mut read_buf, read_cap) {
                Ok((eof, capped)) => {
                    hit_read_cap = capped;
                    if !parse_server_frames(
                        &shared,
                        &cfg,
                        &handler,
                        &read_buf,
                        &mut read_pos,
                        &mut handler_threads,
                        &mut parse_state,
                    ) {
                        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = transport.drive_write(&mut g.outbound);
                        break;
                    }
                    if read_pos > 0 {
                        if read_pos == read_buf.len() {
                            read_buf.clear();
                            read_pos = 0;
                        } else if read_pos >= 32768 {
                            read_buf.drain(..read_pos);
                            read_pos = 0;
                        }
                    }
                    if eof {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        shared.in_parse.store(false, Ordering::Release);

        {
            let write_ok = {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if transport.wants_write(&g.outbound) {
                    transport.drive_write(&mut g.outbound).is_ok()
                } else {
                    true
                }
            };
            if !write_ok {
                break;
            }
        }

        let done_draining = {
            let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.draining && g.active_handlers == 0 && !transport.wants_write(&g.outbound)
        };
        if done_draining {
            break;
        }
    }

    shared.closed.store(true, Ordering::Release);
    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        for st in g.streams.values_mut() {
            st.cancelled.store(true, Ordering::Release);
        }
    }
    shared.cv.notify_all();
    drop(transport);

    for h in handler_threads {
        let _ = h.join();
    }
    let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
    reg.retain(|c| !Arc::ptr_eq(c, &shared));
}

const REPLY_SLAB_SHRINK_THRESHOLD: usize = 256 * 1024;
const REPLY_SLAB_RETAINED_CAP: usize = 64 * 1024;

fn flush_staged_unary_replies(
    shared: &Arc<ServerConnShared>,
    handler: &Arc<dyn RpcHandler>,
    state: &mut ConnParseState,
    saw_durable: &mut bool,
) {
    let durable_flush_err = if *saw_durable {
        handler.flush_durable_batch().err()
    } else {
        None
    };
    *saw_durable = false;
    if state.staged.is_empty() {
        state.staged_stream_ids.clear();
        return;
    }

    let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    let lim = g.max_message_bytes;
    for item in state.staged.drain(..) {
        match item.result {
            Ok((start, end)) => {
                if item.durable
                    && let Some(ref flush_err) = durable_flush_err
                {
                    send_unary_reply_slice(
                        &mut g.outbound,
                        item.stream_id,
                        lim,
                        Err(flush_err.clone()),
                    );
                } else {
                    send_unary_reply_slice(
                        &mut g.outbound,
                        item.stream_id,
                        lim,
                        Ok(&state.reply_slab[start..end]),
                    );
                }
            }
            Err(err) => {
                send_unary_reply_slice(&mut g.outbound, item.stream_id, lim, Err(err));
            }
        }
    }
    state.staged_stream_ids.clear();
    state.reply_slab.clear();
    if state.reply_slab.capacity() > REPLY_SLAB_SHRINK_THRESHOLD {
        state.reply_slab.shrink_to(REPLY_SLAB_RETAINED_CAP);
    }
}

enum OpenOutcome {
    Continue,
    Durable,
    ProtocolViolation,
}

fn parse_server_frames(
    shared: &Arc<ServerConnShared>,
    cfg: &RvrpServerConfig,
    handler: &Arc<dyn RpcHandler>,
    buf: &[u8],
    pos: &mut usize,
    handler_threads: &mut Vec<JoinHandle<()>>,
    state: &mut ConnParseState,
) -> bool {
    let mut need_notify = false;
    let mut saw_durable = false;
    state.reply_slab.clear();
    state.staged.clear();
    state.staged_stream_ids.clear();

    while buf.len() - *pos >= FRAME_HEADER_LEN {
        let mut hdr_arr = [0u8; FRAME_HEADER_LEN];
        hdr_arr.copy_from_slice(&buf[*pos..*pos + FRAME_HEADER_LEN]);
        let hdr = FrameHeader::decode(&hdr_arr);
        if hdr.validate(MAX_HARD_FRAME_PAYLOAD as usize).is_err() {
            flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
            return false;
        }
        let plen = hdr.payload_len as usize;
        if buf.len() - *pos < FRAME_HEADER_LEN + plen {
            break;
        }
        let payload = &buf[*pos + FRAME_HEADER_LEN..*pos + FRAME_HEADER_LEN + plen];
        *pos += FRAME_HEADER_LEN + plen;

        // Enforce connect-time HELLO before any other frame, and reject duplicate
        // or ACK-flagged HELLO frames from clients (lock-free via connection-local state).
        if !state.handshake_done {
            if hdr.frame_type != FRAME_HELLO || (hdr.flags & FLAG_ACK) != 0 {
                return false;
            }
        } else if hdr.frame_type == FRAME_HELLO {
            flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
            return false;
        }

        // Enforce exact `max_message_bytes` on inbound RPC frames WITHOUT tearing down
        // the connection so sibling/subsequent RPCs continue cleanly.
        let max_msg = state.max_message_bytes;
        if (hdr.frame_type == FRAME_OPEN || hdr.frame_type == FRAME_DATA) && plen > max_msg {
            flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            let msg = format!("message size {plen} exceeds max_message_bytes {max_msg}");
            if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                st.recv_queue.push_back(StreamEvent::EndStream(
                    StatusCode::ResourceExhausted,
                    msg,
                    Vec::new(),
                ));
                st.cancelled.store(true, Ordering::Release);
                need_notify = true;
            } else {
                let f = RawFrame {
                    header: FrameHeader {
                        frame_type: FRAME_END_STREAM,
                        flags: 0,
                        method_id: 0,
                        stream_id: hdr.stream_id,
                        payload_len: msg.len() as u32,
                        aux: StatusCode::ResourceExhausted as u32,
                    },
                    payload: msg.into_bytes(),
                };
                enqueue_frame(&mut g.outbound, &f);
            }
            continue;
        }

        match hdr.frame_type {
            FRAME_HELLO => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let Ok(hp) = HelloPayload::decode(payload) else {
                    return false;
                };
                let lo = hp.min_version.max(cfg.min_version);
                let hi = hp.max_version.min(cfg.max_version);
                if lo > hi {
                    let msg = format!(
                        "incompatible RVRP version range [{}, {}] vs server [{}, {}]",
                        hp.min_version, hp.max_version, cfg.min_version, cfg.max_version
                    );
                    let f = RawFrame {
                        header: FrameHeader {
                            frame_type: FRAME_GOAWAY,
                            flags: 0,
                            method_id: 0,
                            stream_id: 0,
                            payload_len: msg.len() as u32,
                            aux: 0,
                        },
                        payload: msg.into_bytes(),
                    };
                    enqueue_frame(&mut g.outbound, &f);
                    return false;
                }
                let negotiated = hi;
                let agreed_max_msg = hp.max_message_bytes.min(cfg.max_message_bytes);
                g.handshake_done = true;
                g.max_message_bytes = agreed_max_msg as usize;
                g.peer_stream_window = hp.initial_stream_window as usize;
                g.conn_send_window = hp.initial_conn_window as usize;
                state.handshake_done = true;
                state.max_message_bytes = agreed_max_msg as usize;

                let ack_hp = HelloPayload {
                    min_version: negotiated,
                    max_version: negotiated,
                    max_message_bytes: agreed_max_msg,
                    initial_stream_window: cfg.initial_stream_window,
                    initial_conn_window: cfg.initial_conn_window,
                };
                let ack_bytes = ack_hp.encode();
                let ack = RawFrame {
                    header: FrameHeader {
                        frame_type: FRAME_HELLO,
                        flags: FLAG_ACK,
                        method_id: 0,
                        stream_id: 0,
                        payload_len: ack_bytes.len() as u32,
                        aux: 0,
                    },
                    payload: ack_bytes,
                };
                enqueue_frame(&mut g.outbound, &ack);
            }
            FRAME_OPEN => {
                match handle_open_frame(
                    shared,
                    handler,
                    hdr,
                    payload,
                    handler_threads,
                    state,
                    &mut saw_durable,
                ) {
                    OpenOutcome::Continue => {}
                    OpenOutcome::Durable => saw_durable = true,
                    OpenOutcome::ProtocolViolation => {
                        flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
                        return false;
                    }
                }
                // Cap in-flight `reply_slab` growth mid-chunk to bound memory on dense pipelines.
                let slab_cap = state.max_message_bytes.max(MAX_READ_BYTES_PER_TICK);
                if state.reply_slab.len() >= slab_cap {
                    flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
                }
            }
            FRAME_DATA => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let max_buf = g.local_stream_window.saturating_mul(2).max(4096);
                if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                    if st.buffered_recv_bytes + payload.len() > max_buf {
                        st.cancelled.store(true, Ordering::Release);
                        st.recv_queue.push_back(StreamEvent::EndStream(
                            StatusCode::ResourceExhausted,
                            "peer violated stream flow-control window".to_owned(),
                            Vec::new(),
                        ));
                    } else {
                        if !payload.is_empty() {
                            st.buffered_recv_bytes += payload.len();
                            st.recv_queue.push_back(StreamEvent::Data(payload.to_vec()));
                        }
                        if (hdr.flags & FLAG_HALF_CLOSE) != 0 {
                            st.recv_queue.push_back(StreamEvent::HalfClose);
                        }
                    }
                    need_notify = true;
                }
            }
            FRAME_WINDOW_UPDATE => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let delta = hdr.aux as usize;
                if hdr.stream_id == 0 {
                    g.conn_send_window = g.conn_send_window.saturating_add(delta);
                } else if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                    st.send_window = st.send_window.saturating_add(delta);
                }
                need_notify = true;
            }
            FRAME_CANCEL => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                    st.cancelled.store(true, Ordering::Release);
                    st.recv_queue.push_back(StreamEvent::EndStream(
                        StatusCode::from_u32(hdr.aux),
                        "cancelled by peer".to_owned(),
                        Vec::new(),
                    ));
                    need_notify = true;
                }
            }
            FRAME_PING if (hdr.flags & FLAG_ACK) == 0 => {
                // Flush staged replies first so PING(ACK) never reorders ahead of prior RPCs.
                flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let ack = RawFrame {
                    header: FrameHeader {
                        frame_type: FRAME_PING,
                        flags: FLAG_ACK,
                        method_id: 0,
                        stream_id: 0,
                        payload_len: 0,
                        aux: hdr.aux,
                    },
                    payload: Vec::new(),
                };
                enqueue_frame(&mut g.outbound, &ack);
            }
            _ => {}
        }
    }

    flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
    if need_notify {
        shared.cv.notify_all();
    }
    true
}

fn encode_bounded_end_stream_error(err: &RpcError, max_message_bytes: usize) -> (u8, Vec<u8>) {
    let cap = max_message_bytes.min(MAX_HARD_FRAME_PAYLOAD as usize);
    let (flags, payload) = encode_end_stream_payload(&err.message, &err.details);
    if payload.len() <= cap {
        return (flags, payload);
    }
    // Truncate to a valid UTF-8 prefix without details so we never violate max_message_bytes.
    let mut end = cap.min(err.message.len());
    while end > 0 && !err.message.is_char_boundary(end) {
        end -= 1;
    }
    (0, err.message.as_bytes()[..end].to_vec())
}

fn send_unary_reply_slice(
    outbound: &mut OutBuf,
    stream_id: u32,
    max_message_bytes: usize,
    result: Result<&[u8], RpcError>,
) {
    let checked = match result {
        Ok(body) if body.len() > max_message_bytes => Err(RpcError::new(
            StatusCode::ResourceExhausted,
            format!(
                "response size {} exceeds max_message_bytes {max_message_bytes}",
                body.len()
            ),
        )),
        other => other,
    };
    match checked {
        Ok(body) => {
            let hdr = FrameHeader {
                frame_type: FRAME_DATA,
                flags: FLAG_HALF_CLOSE | FLAG_END_STREAM,
                method_id: 0,
                stream_id,
                payload_len: body.len() as u32,
                aux: StatusCode::Ok as u32,
            };
            enqueue_frame_parts(outbound, &hdr, body);
        }
        Err(err) => {
            let (flags, payload) = encode_bounded_end_stream_error(&err, max_message_bytes);
            let hdr = FrameHeader {
                frame_type: FRAME_END_STREAM,
                flags,
                method_id: 0,
                stream_id,
                payload_len: payload.len() as u32,
                aux: err.code as u32,
            };
            enqueue_frame_parts(outbound, &hdr, &payload);
        }
    }
}

/// Check whether `stream_id` collides with an active parked/streaming stream or a
/// reply already staged in the current read chunk (zero mutex locks when `active_streams == 0`).
fn is_duplicate_stream_id(
    shared: &Arc<ServerConnShared>,
    state: &ConnParseState,
    stream_id: u32,
) -> bool {
    if state.staged_stream_ids.contains(&stream_id) {
        return true;
    }
    if shared.active_streams.load(Ordering::Acquire) > 0 {
        let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        return g.streams.contains_key(&stream_id);
    }
    false
}

/// Dispatch one `FRAME_OPEN`.
fn handle_open_frame(
    shared: &Arc<ServerConnShared>,
    handler: &Arc<dyn RpcHandler>,
    hdr: FrameHeader,
    payload: &[u8],
    handler_threads: &mut Vec<JoinHandle<()>>,
    state: &mut ConnParseState,
    saw_durable: &mut bool,
) -> OpenOutcome {
    if hdr.stream_id == 0 {
        return OpenOutcome::Continue;
    }
    if is_duplicate_stream_id(shared, state, hdr.stream_id) {
        return OpenOutcome::ProtocolViolation;
    }

    let max_msg = state.max_message_bytes;
    // SeqCst Dekker pair with `initiate_graceful_drain`: publish `last_accepted_stream_id`
    // BEFORE reading `draining` so no stream > `GOAWAY.aux` can ever execute.
    let refused_by_goaway = if !shared.draining.load(Ordering::Acquire) {
        shared
            .last_accepted_stream_id
            .fetch_max(hdr.stream_id, Ordering::SeqCst);
        if shared.draining.load(Ordering::SeqCst) {
            let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.draining && hdr.stream_id > g.last_accepted_stream_id
        } else {
            false
        }
    } else {
        let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.draining && hdr.stream_id > g.last_accepted_stream_id
    };

    if refused_by_goaway {
        state.staged_stream_ids.insert(hdr.stream_id);
        state.staged.push(StagedUnaryReply {
            stream_id: hdr.stream_id,
            durable: false,
            result: Err(RpcError::new(
                StatusCode::Unavailable,
                "server is draining (GOAWAY)",
            )),
        });
        return OpenOutcome::Continue;
    }

    let deadline_ms = hdr.aux;
    if deadline_ms == 0 {
        state.staged_stream_ids.insert(hdr.stream_id);
        state.staged.push(StagedUnaryReply {
            stream_id: hdr.stream_id,
            durable: false,
            result: Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline already expired",
            )),
        });
        return OpenOutcome::Continue;
    }

    let deadline_at = Instant::now() + Duration::from_millis(u64::from(deadline_ms));
    let is_streaming = handler.is_streaming(hdr.method_id);

    // Zero-copy, zero-lock, zero-per-call-alloc inline fast path for unary
    // `FLAG_NO_META | FLAG_HALF_CLOSE` calls (with optional non-spawning lazy parking).
    if !is_streaming
        && (hdr.flags & (FLAG_HALF_CLOSE | FLAG_NO_META)) == (FLAG_HALF_CLOSE | FLAG_NO_META)
    {
        let ctx = RequestContext {
            method_id: hdr.method_id,
            stream_id: hdr.stream_id,
            flags: hdr.flags,
            deadline_at,
            auth_token: None,
            metadata: Vec::new(),
        };
        let responder = LazyResponder {
            shared,
            stream_id: hdr.stream_id,
            max_message_bytes: max_msg,
            deadline_at,
            parked: Cell::new(false),
        };
        let start = state.reply_slab.len();
        let res = handler.handle_unary_async(&ctx, payload, &mut state.reply_slab, &responder);
        return if record_inline_unary_outcome(&ctx, res, &responder, start, state) {
            OpenOutcome::Durable
        } else {
            OpenOutcome::Continue
        };
    }

    let meta = match decode_open_payload_with_flags(hdr.flags, payload) {
        Ok(m) => m,
        Err(e) => {
            state.staged_stream_ids.insert(hdr.stream_id);
            state.staged.push(StagedUnaryReply {
                stream_id: hdr.stream_id,
                durable: false,
                result: Err(e),
            });
            return OpenOutcome::Continue;
        }
    };

    let ctx = RequestContext {
        method_id: hdr.method_id,
        stream_id: hdr.stream_id,
        flags: hdr.flags,
        deadline_at,
        auth_token: meta.auth_token,
        metadata: meta.metadata,
    };

    if !is_streaming && (hdr.flags & FLAG_HALF_CLOSE) != 0 {
        let body = meta.inline_body.as_deref().unwrap_or(&[]);
        let responder = LazyResponder {
            shared,
            stream_id: hdr.stream_id,
            max_message_bytes: max_msg,
            deadline_at,
            parked: Cell::new(false),
        };
        let start = state.reply_slab.len();
        let res = handler.handle_unary_async(&ctx, body, &mut state.reply_slab, &responder);
        return if record_inline_unary_outcome(&ctx, res, &responder, start, state) {
            OpenOutcome::Durable
        } else {
            OpenOutcome::Continue
        };
    }

    // Flush any prior staged unary/durable replies before spawning a streaming or non-inline
    // handler so causal ordering and durable group-commit boundaries are preserved.
    flush_staged_unary_replies(shared, handler, state, saw_durable);

    let cancelled = {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.draining && hdr.stream_id > g.last_accepted_stream_id {
            let lim = g.max_message_bytes;
            send_unary_reply_slice(
                &mut g.outbound,
                hdr.stream_id,
                lim,
                Err(RpcError::new(
                    StatusCode::Unavailable,
                    "server is draining (GOAWAY)",
                )),
            );
            return OpenOutcome::Continue;
        }
        if hdr.stream_id > g.last_accepted_stream_id {
            g.last_accepted_stream_id = hdr.stream_id;
        }
        if g.streams.contains_key(&hdr.stream_id) {
            return OpenOutcome::ProtocolViolation;
        }
        let peer_win = g.peer_stream_window;
        let mut st = StreamState::new(peer_win);
        if let Some(body) = meta.inline_body {
            st.buffered_recv_bytes += body.len();
            st.recv_queue.push_back(StreamEvent::Data(body));
        }
        if (hdr.flags & FLAG_HALF_CLOSE) != 0 {
            st.recv_queue.push_back(StreamEvent::HalfClose);
        }
        let cancelled = Arc::clone(&st.cancelled);
        g.streams.insert(hdr.stream_id, st);
        g.active_handlers += 1;
        shared
            .active_streams
            .store(g.streams.len(), Ordering::Release);
        cancelled
    };

    let mut stream = ServerStream {
        shared: Arc::clone(shared),
        stream_id: hdr.stream_id,
        deadline_at,
        cancelled,
        ended: false,
    };
    let handler_c = Arc::clone(handler);
    handler_threads.retain(|h| !h.is_finished());
    if let Ok(h) = thread::Builder::new()
        .name(format!("rvrpc-stream-{}", hdr.stream_id))
        .spawn(move || {
            let res = if is_streaming {
                handler_c.handle_stream(&ctx, &mut stream)
            } else {
                // Unary RPC sent without inline HALF_CLOSE: collect request chunks up to max_msg.
                let mut req_buf = Vec::new();
                let mut err: Option<RpcError> = None;
                loop {
                    match stream.recv_next() {
                        Ok(Some(chunk)) => {
                            if req_buf.len().saturating_add(chunk.len()) > max_msg {
                                err = Some(RpcError::new(
                                    StatusCode::ResourceExhausted,
                                    format!(
                                        "accumulated unary request exceeds max_message_bytes {max_msg}"
                                    ),
                                ));
                                break;
                            }
                            req_buf.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                match err {
                    Some(e) => Err(e),
                    None => {
                        let mut reply_buf = Vec::new();
                        match handler_c.handle_unary_into(&ctx, &req_buf, &mut reply_buf) {
                            Ok(()) => {
                                if ctx.is_durable() {
                                    match handler_c.flush_durable_batch() {
                                        Ok(()) => stream.send_data(&reply_buf),
                                        Err(e) => Err(e),
                                    }
                                } else {
                                    stream.send_data(&reply_buf)
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
            };
            stream.finish_result(res);
        })
    {
        handler_threads.push(h);
    }
    OpenOutcome::Continue
}

fn record_inline_unary_outcome(
    ctx: &RequestContext,
    res: Result<UnaryAction, RpcError>,
    responder: &LazyResponder<'_>,
    start: usize,
    state: &mut ConnParseState,
) -> bool {
    if responder.is_parked() {
        // The parked UnaryResponder owns completing this stream asynchronously.
        state.reply_slab.truncate(start);
        return ctx.is_durable();
    }
    state.staged_stream_ids.insert(ctx.stream_id);
    match res {
        Ok(UnaryAction::Ready) => {
            let end = state.reply_slab.len();
            let reply_len = end - start;
            if reply_len > state.max_message_bytes {
                state.reply_slab.truncate(start);
                state.staged.push(StagedUnaryReply {
                    stream_id: ctx.stream_id,
                    durable: false,
                    result: Err(RpcError::new(
                        StatusCode::ResourceExhausted,
                        format!(
                            "response size {reply_len} exceeds max_message_bytes {}",
                            state.max_message_bytes
                        ),
                    )),
                });
                return false;
            }
            let durable = ctx.is_durable();
            state.staged.push(StagedUnaryReply {
                stream_id: ctx.stream_id,
                durable,
                result: Ok((start, end)),
            });
            durable
        }
        Ok(UnaryAction::Pending) => {
            state.reply_slab.truncate(start);
            state.staged.push(StagedUnaryReply {
                stream_id: ctx.stream_id,
                durable: false,
                result: Err(RpcError::new(
                    StatusCode::Internal,
                    "handler returned UnaryAction::Pending without calling responder.park()",
                )),
            });
            false
        }
        Err(err) => {
            state.reply_slab.truncate(start);
            state.staged.push(StagedUnaryReply {
                stream_id: ctx.stream_id,
                durable: false,
                result: Err(err),
            });
            false
        }
    }
}
