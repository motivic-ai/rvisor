#![forbid(unsafe_code)]

//! Multiplexed `rvisor-rpc` (`RVRP`) server backed by `MockBackend`.
//!
//! Supports plaintext TCP and `rustls` TLS 1.3 (`ring`), connect-time `HELLO`
//! version negotiation, unary inline dispatch (zero thread spawn per unary call),
//! concurrent streaming with per-stream + per-connection credit flow control,
//! deadline enforcement, far-end `CANCEL` propagation, explicit `END_STREAM`,
//! `PING`/`PONG` keepalive, `GOAWAY` graceful drain, and max-message-size caps.

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use edge_proto_common::{BackendSandbox, MockBackend};
use mio::net::TcpStream as MioTcpStream;
use mio::{Events, Interest, Poll, Token, Waker};
use rustls::{ServerConfig, ServerConnection};

use crate::generated::{
    CreateSandboxRequest, CreateSandboxResponse, ExecStreamChunk, ExecStreamRequest,
    GetSandboxRequest, JobTier, ListSandboxesRequest, ListSandboxesResponse, METHOD_CREATE_SANDBOX,
    METHOD_GET_SANDBOX, METHOD_LIST_SANDBOXES, METHOD_STREAM_EXEC, METHOD_TERMINATE_SANDBOX,
    PreemptionOutcome, SandboxRecord, SandboxState, TerminateSandboxRequest,
    TerminateSandboxResponse,
};
use crate::wire::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CONN_WINDOW, DEFAULT_MAX_MSG_BYTES, DEFAULT_STREAM_WINDOW,
    FLAG_ACK, FLAG_END_STREAM, FLAG_HALF_CLOSE, FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM,
    FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN, FRAME_PING, FRAME_WINDOW_UPDATE,
    FrameHeader, HelloPayload, MIN_PROTOCOL_VERSION, MioTransport, RawFrame, RpcError, StatusCode,
    StreamEvent, StreamState, decode_open_payload, enqueue_frame, enqueue_window_update,
};

#[derive(Clone)]
pub struct RvrpServerConfig {
    pub listen_addr: String,
    pub min_version: u16,
    pub max_version: u16,
    pub max_message_bytes: u32,
    pub initial_stream_window: u32,
    pub initial_conn_window: u32,
    pub tls: Option<Arc<ServerConfig>>,
    /// Test hook: if set, abruptly close TCP socket after sending `N` stream chunks
    /// (without `END_STREAM`) so conformance tests can verify truncation detection.
    pub truncate_after_chunks: Option<u32>,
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
            truncate_after_chunks: None,
        }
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
    outbound: VecDeque<u8>,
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

/// Server-side bidirectional stream handle passed to streaming RPC handlers.
struct ServerStream {
    shared: Arc<ServerConnShared>,
    stream_id: u32,
    deadline_at: Instant,
    cancelled: Arc<AtomicBool>,
    ended: bool,
}

impl ServerStream {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.shared.closed.load(Ordering::Acquire)
    }

    fn deadline_exceeded(&self) -> bool {
        Instant::now() >= self.deadline_at
    }

    /// Read next client `DATA` payload or `None` on client `HALF_CLOSE`.
    fn recv_next(&mut self) -> Result<Option<Vec<u8>>, RpcError> {
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.is_cancelled() {
                return Err(RpcError::new(StatusCode::Cancelled, "cancelled by client"));
            }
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
                    StreamEvent::EndStream(c, m) => return Err(RpcError::new(c, m)),
                    StreamEvent::TransportError(m) => {
                        return Err(RpcError::new(StatusCode::Unavailable, m));
                    }
                }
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

    /// Send one response message respecting BOTH per-stream and per-connection flow control!
    fn send_data(&mut self, data: &[u8]) -> Result<(), RpcError> {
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

    fn finish(mut self, code: StatusCode, msg: &str) {
        self.ended = true;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let f = RawFrame {
            header: FrameHeader {
                frame_type: FRAME_END_STREAM,
                flags: 0,
                method_id: 0,
                stream_id: self.stream_id,
                payload_len: msg.len() as u32,
                aux: code as u32,
            },
            payload: msg.as_bytes().to_vec(),
        };
        enqueue_frame(&mut g.outbound, &f);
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
    backend: Arc<MockBackend>,
    stop: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    conns: Arc<Mutex<Vec<Arc<ServerConnShared>>>>,
    accept_handle: Option<JoinHandle<()>>,
}

impl RvrpServer {
    pub fn start(cfg: RvrpServerConfig) -> Result<Self, String> {
        Self::start_with_backend(cfg, Arc::new(MockBackend::new()))
    }

    pub fn start_with_backend(
        cfg: RvrpServerConfig,
        backend: Arc<MockBackend>,
    ) -> Result<Self, String> {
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
        let backend_c = Arc::clone(&backend);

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
                            let backend_t = Arc::clone(&backend_c);
                            let conns_t = Arc::clone(&conns_c);
                            if let Ok(h) = thread::Builder::new()
                                .name("rvrpc-srv-conn".to_owned())
                                .spawn(move || {
                                    run_server_conn(transport, cfg_t, backend_t, conns_t);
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
            backend,
            stop,
            draining,
            conns,
            accept_handle: Some(accept_handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn backend(&self) -> &Arc<MockBackend> {
        &self.backend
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
    backend: Arc<MockBackend>,
    registry: Arc<Mutex<Vec<Arc<ServerConnShared>>>>,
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
            outbound: VecDeque::with_capacity(4096),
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
        reg.push(Arc::clone(&shared));
    }

    let mut events = Events::with_capacity(64);
    let mut read_buf: Vec<u8> = Vec::with_capacity(65536);
    let mut read_pos: usize = 0;
    let mut handler_threads: Vec<JoinHandle<()>> = Vec::new();

    loop {
        if shared.closed.load(Ordering::Acquire) || shared.force_drop_tcp.load(Ordering::Acquire) {
            break;
        }
        if let Err(e) = poll.poll(&mut events, Some(Duration::from_millis(25))) {
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shared.force_drop_tcp.load(Ordering::Acquire) {
            break;
        }

        let mut readable = events.is_empty();
        let mut writable_or_woken = events.is_empty();
        for ev in events.iter() {
            if ev.token() == Token(0) {
                if ev.is_readable() {
                    readable = true;
                }
                if ev.is_writable() {
                    writable_or_woken = true;
                }
            } else {
                writable_or_woken = true;
            }
        }

        // 1. Read incoming bytes & parse frames when readable.
        if readable {
            match transport.drive_read(&mut read_buf) {
                Ok(eof) => {
                    if !parse_server_frames(
                        &shared,
                        &cfg,
                        &backend,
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
                    writable_or_woken = true;
                    if eof {
                        break;
                    }
                }
                Err(_) => break,
            }
        }

        // 2. Flush outbound bytes whenever buffered TLS/outbound data remains.
        let _ = writable_or_woken;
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

        // If draining and all in-flight handlers finished AND outbound drained, close cleanly.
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
    backend: &Arc<MockBackend>,
    buf: &[u8],
    pos: &mut usize,
    handler_threads: &mut Vec<JoinHandle<()>>,
) -> bool {
    let mut need_notify = false;
    while buf.len() - *pos >= FRAME_HEADER_LEN {
        let mut hdr_arr = [0u8; FRAME_HEADER_LEN];
        hdr_arr.copy_from_slice(&buf[*pos..*pos + FRAME_HEADER_LEN]);
        let hdr = FrameHeader::decode(&hdr_arr);
        let max_msg = {
            let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.max_message_bytes
        };
        const HARD_WIRE_FRAME_LIMIT: usize = 16 * 1024 * 1024;
        let plen = hdr.payload_len as usize;
        if plen > HARD_WIRE_FRAME_LIMIT {
            return false;
        }
        if buf.len() - *pos < FRAME_HEADER_LEN + plen {
            break;
        }
        let payload = &buf[*pos + FRAME_HEADER_LEN..*pos + FRAME_HEADER_LEN + plen];
        *pos += FRAME_HEADER_LEN + plen;

        // Enforce exact `max_message_bytes` on inbound RPC frames WITHOUT tearing down
        // the connection so sibling/subsequent RPCs continue cleanly.
        if (hdr.frame_type == FRAME_OPEN || hdr.frame_type == FRAME_DATA) && plen > max_msg {
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if hdr.stream_id != 0 {
                if let Some(st) = g.streams.remove(&hdr.stream_id) {
                    st.cancelled.store(true, Ordering::Release);
                    need_notify = true;
                }
                let msg = format!("message size {plen} exceeds max_message_bytes {max_msg}");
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
                handle_open_frame(shared, cfg, backend, hdr, payload, handler_threads);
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

fn send_unary_reply(
    outbound: &mut VecDeque<u8>,
    stream_id: u32,
    result: Result<Vec<u8>, RpcError>,
) {
    match result {
        Ok(body) => {
            let data_f = RawFrame {
                header: FrameHeader {
                    frame_type: FRAME_DATA,
                    flags: FLAG_HALF_CLOSE | FLAG_END_STREAM,
                    method_id: 0,
                    stream_id,
                    payload_len: body.len() as u32,
                    aux: StatusCode::Ok as u32,
                },
                payload: body,
            };
            enqueue_frame(outbound, &data_f);
        }
        Err(err) => {
            let msg = err.message.into_bytes();
            let end_f = RawFrame {
                header: FrameHeader {
                    frame_type: FRAME_END_STREAM,
                    flags: 0,
                    method_id: 0,
                    stream_id,
                    payload_len: msg.len() as u32,
                    aux: err.code as u32,
                },
                payload: msg,
            };
            enqueue_frame(outbound, &end_f);
        }
    }
}

fn handle_open_frame(
    shared: &Arc<ServerConnShared>,
    cfg: &RvrpServerConfig,
    backend: &Arc<MockBackend>,
    hdr: FrameHeader,
    payload: &[u8],
    handler_threads: &mut Vec<JoinHandle<()>>,
) {
    let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    if g.draining && hdr.stream_id > g.last_accepted_stream_id {
        send_unary_reply(
            &mut g.outbound,
            hdr.stream_id,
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

    let meta = match decode_open_payload(payload) {
        Ok(m) => m,
        Err(e) => {
            send_unary_reply(&mut g.outbound, hdr.stream_id, Err(e));
            return;
        }
    };
    if !MockBackend::verify_auth(meta.auth_token.as_deref()) {
        send_unary_reply(
            &mut g.outbound,
            hdr.stream_id,
            Err(RpcError::new(
                StatusCode::Unauthenticated,
                "missing or invalid bearer token",
            )),
        );
        return;
    }

    let deadline_ms = hdr.aux;
    if deadline_ms == 0 {
        send_unary_reply(
            &mut g.outbound,
            hdr.stream_id,
            Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline already expired",
            )),
        );
        return;
    }

    // Fast inline path for unary RPCs (zero thread spawn, zero extra context switch).
    if hdr.method_id != METHOD_STREAM_EXEC && (hdr.flags & FLAG_HALF_CLOSE) != 0 {
        let body = meta.inline_body.unwrap_or_default();
        let res = dispatch_unary(backend, hdr.method_id, &body);
        send_unary_reply(&mut g.outbound, hdr.stream_id, res);
        return;
    }

    // Streaming RPC (`StreamExec`): register stream state and run handler on its own thread.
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
    drop(g);

    let stream = ServerStream {
        shared: Arc::clone(shared),
        stream_id: hdr.stream_id,
        deadline_at: Instant::now() + Duration::from_millis(deadline_ms as u64),
        cancelled,
        ended: false,
    };
    let backend_c = Arc::clone(backend);
    let truncate_after = cfg.truncate_after_chunks;
    handler_threads.retain(|h| !h.is_finished());
    if let Ok(h) = thread::Builder::new()
        .name("rvrpc-stream".to_owned())
        .spawn(move || handle_stream_exec(stream, backend_c, truncate_after))
    {
        handler_threads.push(h);
    }
}

fn handle_stream_exec(
    mut stream: ServerStream,
    backend: Arc<MockBackend>,
    truncate_after: Option<u32>,
) {
    // Read all client request chunks until client HALF_CLOSE!
    let mut cfg_req: Option<ExecStreamRequest> = None;
    let mut total_stdin_bytes = 0usize;
    loop {
        match stream.recv_next() {
            Ok(Some(raw)) => match ExecStreamRequest::decode(&raw) {
                Ok(req) => {
                    total_stdin_bytes += req.stdin_chunk.len();
                    if cfg_req.is_none() {
                        cfg_req = Some(req);
                    }
                }
                Err(e) => {
                    stream.finish(e.code, &e.message);
                    return;
                }
            },
            Ok(None) => break, // client half-closed!
            Err(e) => {
                if e.code == StatusCode::Cancelled {
                    backend.record_cancellation();
                }
                stream.finish(e.code, &e.message);
                return;
            }
        }
    }

    let Some(req) = cfg_req else {
        stream.finish(StatusCode::InvalidArgument, "missing ExecStreamRequest");
        return;
    };

    let payload_data = if total_stdin_bytes > 0 && req.chunk_bytes == 0 {
        vec![b'e'; total_stdin_bytes]
    } else {
        vec![0x5Au8; req.chunk_bytes as usize]
    };

    for seq in 0..req.chunk_count {
        if stream.is_cancelled() {
            backend.record_cancellation();
            stream.finish(StatusCode::Cancelled, "stream cancelled");
            return;
        }
        if stream.deadline_exceeded() {
            stream.finish(StatusCode::DeadlineExceeded, "stream deadline exceeded");
            return;
        }
        if req.delay_ms > 0 {
            let sleep_end = Instant::now() + Duration::from_millis(req.delay_ms as u64);
            while Instant::now() < sleep_end {
                if stream.is_cancelled() {
                    backend.record_cancellation();
                    stream.finish(StatusCode::Cancelled, "stream cancelled during delay");
                    return;
                }
                if stream.deadline_exceeded() {
                    stream.finish(StatusCode::DeadlineExceeded, "stream deadline exceeded");
                    return;
                }
                let step = sleep_end
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(5));
                thread::sleep(step);
            }
        }

        let chunk = ExecStreamChunk {
            seq,
            data: payload_data.clone(),
        };
        if let Err(e) = stream.send_data(&chunk.encode()) {
            if e.code == StatusCode::Cancelled {
                backend.record_cancellation();
            }
            stream.finish(e.code, &e.message);
            return;
        }

        // Conformance test hook: drop TCP connection abruptly without sending END_STREAM!
        if truncate_after == Some(seq + 1) {
            // Brief flush wait so the partial chunk reaches the wire before abrupt cut.
            thread::sleep(Duration::from_millis(20));
            stream.shared.force_drop_tcp.store(true, Ordering::Release);
            let _ = stream.shared.waker.wake();
            return;
        }
    }

    stream.finish(StatusCode::Ok, "");
}

fn dispatch_unary(backend: &MockBackend, method_id: u16, body: &[u8]) -> Result<Vec<u8>, RpcError> {
    match method_id {
        METHOD_CREATE_SANDBOX => {
            let req = CreateSandboxRequest::decode(body)?;
            let (sb, deduplicated) = backend.create(
                req.request_id,
                req.tier as u8,
                req.preemption as u8,
                req.cpu_millis,
                req.memory_mib,
                req.name,
            );
            let resp = CreateSandboxResponse {
                job_shard: sb.job_shard,
                job_seq: sb.job_seq,
                state: SandboxState::from_u8(sb.state)?,
                deduplicated,
                worker_id: sb.worker_id,
                attempt: sb.attempt,
                epoch: sb.epoch,
            };
            Ok(resp.encode())
        }
        METHOD_GET_SANDBOX => {
            let req = GetSandboxRequest::decode(body)?;
            let sb = backend
                .get(req.job_seq)
                .ok_or_else(|| RpcError::new(StatusCode::NotFound, "sandbox not found"))?;
            Ok(to_record(&sb)?.encode())
        }
        METHOD_LIST_SANDBOXES => {
            let req = ListSandboxesRequest::decode(body)?;
            let list = backend.list(req.limit as usize);
            let mut sandboxes = Vec::with_capacity(list.len());
            for sb in &list {
                sandboxes.push(to_record(sb)?);
            }
            Ok(ListSandboxesResponse { sandboxes }.encode())
        }
        METHOD_TERMINATE_SANDBOX => {
            let req = TerminateSandboxRequest::decode(body)?;
            let (status, exit_code) = backend
                .terminate(req.job_seq)
                .ok_or_else(|| RpcError::new(StatusCode::NotFound, "sandbox not found"))?;
            let resp = TerminateSandboxResponse {
                job_shard: req.job_shard,
                job_seq: req.job_seq,
                status,
                exit_code,
            };
            Ok(resp.encode())
        }
        other => Err(RpcError::new(
            StatusCode::Unimplemented,
            format!("unknown method_id {other}"),
        )),
    }
}

fn to_record(sb: &BackendSandbox) -> Result<SandboxRecord, RpcError> {
    Ok(SandboxRecord {
        job_shard: sb.job_shard,
        job_seq: sb.job_seq,
        state: SandboxState::from_u8(sb.state)?,
        tier: JobTier::from_u8(sb.tier)?,
        preemption: PreemptionOutcome::from_u8(sb.preemption)?,
        worker_id: sb.worker_id,
        attempt: sb.attempt,
        epoch: sb.epoch,
        cpu_millis: sb.cpu_millis,
        memory_mib: sb.memory_mib,
        exit_code: sb.exit_code,
        exit_count: sb.exit_count,
        name: sb.name.clone(),
    })
}
