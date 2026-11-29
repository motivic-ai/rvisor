//! Generic trait-based multiplexed `rvisor-rpc` (`RVRP`) server.
//!
//! Any rvisor service (`rvisor-infra-api`, `rvisor-infra-data`, test backends) plugs
//! directly into [`RvrpServer`] by implementing [`RpcHandler`]. Supports plaintext TCP
//! and `rustls` TLS 1.3 (`ring`), connect-time `HELLO` version negotiation, zero-thread-spawn
//! unary inline dispatch, concurrent bidirectional streams with per-stream + per-connection
//! credit flow control, deadline enforcement, far-end `CANCEL`, structured `END_STREAM`
//! details, `PING`/`PING(ACK)` keepalive, `GOAWAY` graceful drain, and non-disconnecting
//! `max_message_bytes` enforcement.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::net::TcpStream as MioTcpStream;
use mio::{Events, Interest, Poll, Token, Waker};
use rustls::{ServerConfig, ServerConnection};

use crate::wire::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CONN_WINDOW, DEFAULT_MAX_MSG_BYTES, DEFAULT_STREAM_WINDOW,
    FLAG_ACK, FLAG_DURABLE, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_NO_META, FLAG_STALE_OK,
    FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM, FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO,
    FRAME_OPEN, FRAME_PING, FRAME_WINDOW_UPDATE, FrameHeader, HelloPayload, MAX_HARD_FRAME_PAYLOAD,
    MAX_READ_BYTES_PER_TICK, MIN_PROTOCOL_VERSION, MioTransport, OutBuf, RawFrame, RpcError,
    StatusCode, StreamEvent, StreamState, decode_open_payload_with_flags,
    encode_end_stream_payload, enqueue_frame, enqueue_frame_parts, enqueue_window_update,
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

/// Service handler trait implemented by control-plane, data-plane, and test services.
pub trait RpcHandler: Send + Sync + 'static {
    /// Return `true` if `method_id` uses the bidirectional streaming handler
    /// (`handle_stream`) instead of the inline unary fast path (`handle_unary`).
    fn is_streaming(&self, _method_id: u16) -> bool {
        false
    }

    /// Handle a unary RPC inline on the connection I/O thread (zero thread spawn).
    ///
    /// Note: Because inline unary handlers run directly on the connection's event loop,
    /// long-blocking operations (such as long-poll waits) should either return `true` from
    /// [`Self::is_streaming`] so they run on a dedicated stream thread, or stay short to
    /// avoid head-of-line blocking sibling streams, `PING`, `CANCEL`, and `WINDOW_UPDATE`.
    fn handle_unary(&self, ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError>;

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

struct ServerConnShared {
    inner: Mutex<ServerConnInner>,
    cv: Condvar,
    waker: Waker,
    closed: AtomicBool,
    force_drop_tcp: AtomicBool,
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
            self.shared.cv.notify_all();
        }
    }
}

/// Running `RVRP` server handle supporting graceful `GOAWAY` drain and clean drop shutdown.
pub struct RvrpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    conns: Arc<Mutex<Vec<Arc<ServerConnShared>>>>,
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

        let stop_c = Arc::clone(&stop);
        let draining_c = Arc::clone(&draining);
        let conns_c = Arc::clone(&conns);

        let accept_handle = thread::Builder::new()
            .name("rvrpc-accept".to_owned())
            .spawn(move || {
                let mut conn_threads: Vec<JoinHandle<()>> = Vec::new();
                while !stop_c.load(Ordering::Acquire) && !draining_c.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((std_tcp, _)) => {
                            conn_threads.retain(|h| !h.is_finished());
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
            addr,
            stop,
            draining,
            conns,
            accept_handle: Some(accept_handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Initiate graceful drain (`GOAWAY`): stop accepting new TCP connections and
    /// refuse new streams on every open connection while letting all currently
    /// active streams finish cleanly.
    pub fn initiate_graceful_drain(&self) {
        self.draining.store(true, Ordering::Release);
        let list = self.conns.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for conn in list {
            let mut g = conn.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.draining {
                g.draining = true;
                let last_id = g.last_accepted_stream_id;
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
    }
}

impl Drop for RvrpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_server_conn(
    mut transport: MioTransport,
    cfg: RvrpServerConfig,
    handler: Arc<dyn RpcHandler>,
    registry: Arc<Mutex<Vec<Arc<ServerConnShared>>>>,
    server_stop: Arc<AtomicBool>,
    server_draining: Arc<AtomicBool>,
) {
    let Ok(mut poll) = Poll::new() else {
        return;
    };
    if poll
        .registry()
        .register(
            transport.tcp_mut(),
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
    });

    {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        if server_stop.load(Ordering::Acquire) {
            return;
        }
        if server_draining.load(Ordering::Acquire) {
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.draining = true;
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
            match transport.drive_read_bounded(&mut read_buf, MAX_READ_BYTES_PER_TICK) {
                Ok((eof, capped)) => {
                    hit_read_cap = capped;
                    if !parse_server_frames(
                        &shared,
                        &cfg,
                        &handler,
                        &read_buf,
                        &mut read_pos,
                        &mut handler_threads,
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

fn parse_server_frames(
    shared: &Arc<ServerConnShared>,
    cfg: &RvrpServerConfig,
    handler: &Arc<dyn RpcHandler>,
    buf: &[u8],
    pos: &mut usize,
    handler_threads: &mut Vec<JoinHandle<()>>,
) -> bool {
    let mut need_notify = false;
    while buf.len() - *pos >= FRAME_HEADER_LEN {
        let mut hdr_arr = [0u8; FRAME_HEADER_LEN];
        hdr_arr.copy_from_slice(&buf[*pos..*pos + FRAME_HEADER_LEN]);
        let hdr = FrameHeader::decode(&hdr_arr);
        if hdr.validate(MAX_HARD_FRAME_PAYLOAD as usize).is_err() {
            return false;
        }
        let (handshake_done, max_msg) = {
            let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.handshake_done, g.max_message_bytes)
        };
        let plen = hdr.payload_len as usize;
        if buf.len() - *pos < FRAME_HEADER_LEN + plen {
            break;
        }
        let payload = &buf[*pos + FRAME_HEADER_LEN..*pos + FRAME_HEADER_LEN + plen];
        *pos += FRAME_HEADER_LEN + plen;

        // Enforce connect-time HELLO before any other frame, and reject duplicate
        // or ACK-flagged HELLO frames from clients.
        if !handshake_done {
            if hdr.frame_type != FRAME_HELLO || (hdr.flags & FLAG_ACK) != 0 {
                return false;
            }
        } else if hdr.frame_type == FRAME_HELLO {
            return false;
        }

        // Enforce exact `max_message_bytes` on inbound RPC frames WITHOUT tearing down
        // the connection so sibling/subsequent RPCs continue cleanly.
        if (hdr.frame_type == FRAME_OPEN || hdr.frame_type == FRAME_DATA) && plen > max_msg {
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            let msg = format!("message size {plen} exceeds max_message_bytes {max_msg}");
            if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                // Active streaming handler thread owns emitting the single authoritative
                // END_STREAM via `finish_result`; queue the ResourceExhausted error cleanly.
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
                handle_open_frame(shared, handler, hdr, payload, handler_threads);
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

fn send_unary_reply(
    outbound: &mut OutBuf,
    stream_id: u32,
    max_message_bytes: usize,
    result: Result<Vec<u8>, RpcError>,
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
            enqueue_frame_parts(outbound, &hdr, &body);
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

fn handle_open_frame(
    shared: &Arc<ServerConnShared>,
    handler: &Arc<dyn RpcHandler>,
    hdr: FrameHeader,
    payload: &[u8],
    handler_threads: &mut Vec<JoinHandle<()>>,
) {
    if hdr.stream_id == 0 {
        return;
    }
    let max_msg = {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.draining && hdr.stream_id > g.last_accepted_stream_id {
            let lim = g.max_message_bytes;
            send_unary_reply(
                &mut g.outbound,
                hdr.stream_id,
                lim,
                Err(RpcError::new(
                    StatusCode::Unavailable,
                    "server is draining (GOAWAY)",
                )),
            );
            return;
        }
        if hdr.stream_id > g.last_accepted_stream_id {
            g.last_accepted_stream_id = hdr.stream_id;
        }
        g.max_message_bytes
    };

    let deadline_ms = hdr.aux;
    if deadline_ms == 0 {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        send_unary_reply(
            &mut g.outbound,
            hdr.stream_id,
            max_msg,
            Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline already expired",
            )),
        );
        return;
    }

    let deadline_at = Instant::now() + Duration::from_millis(u64::from(deadline_ms));
    let is_streaming = handler.is_streaming(hdr.method_id);

    // Zero-copy inline fast path for unary FLAG_NO_META | FLAG_HALF_CLOSE calls:
    // pass `payload` directly without cloning into OpenMeta.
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
        let res = handler.handle_unary(&ctx, payload);
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let lim = g.max_message_bytes;
        send_unary_reply(&mut g.outbound, hdr.stream_id, lim, res);
        return;
    }

    let meta = match decode_open_payload_with_flags(hdr.flags, payload) {
        Ok(m) => m,
        Err(e) => {
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            send_unary_reply(&mut g.outbound, hdr.stream_id, max_msg, Err(e));
            return;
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
        let res = handler.handle_unary(&ctx, body);
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let lim = g.max_message_bytes;
        send_unary_reply(&mut g.outbound, hdr.stream_id, lim, res);
        return;
    }

    let cancelled = {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.streams.contains_key(&hdr.stream_id) {
            let lim = g.max_message_bytes;
            send_unary_reply(
                &mut g.outbound,
                hdr.stream_id,
                lim,
                Err(RpcError::new(
                    StatusCode::InvalidArgument,
                    format!("duplicate active stream_id {}", hdr.stream_id),
                )),
            );
            return;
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
                    None => match handler_c.handle_unary(&ctx, &req_buf) {
                        Ok(resp) => stream.send_data(&resp),
                        Err(e) => Err(e),
                    },
                }
            };
            stream.finish_result(res);
        })
    {
        handler_threads.push(h);
    }
}
