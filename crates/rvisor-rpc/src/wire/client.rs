//! Multiplexed `mio`-backed `RVRP` client connection (`ClientConn`, `ClientStream`).

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream as StdTcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream as StdUnixStream;
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::net::TcpStream as MioTcpStream;
#[cfg(unix)]
use mio::net::UnixStream as MioUnixStream;
use mio::{Events, Interest, Poll, Token, Waker};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection};

use super::frame::{
    CURRENT_PROTOCOL_VERSION, CallOptions, DEFAULT_CONN_WINDOW, DEFAULT_MAX_MSG_BYTES,
    DEFAULT_STREAM_WINDOW, FLAG_ACK, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_CANCEL,
    FRAME_DATA, FRAME_END_STREAM, FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN,
    FRAME_PING, FRAME_WINDOW_UPDATE, FrameHeader, HelloPayload, MIN_PROTOCOL_VERSION, RawFrame,
    RpcError, StatusCode, StreamEvent, StreamInbox, StreamState, compute_deadline,
    decode_end_stream_payload, encode_open_payload, enqueue_frame, enqueue_frame_parts,
    enqueue_window_update,
};
use super::transport::{
    MAX_READ_BYTES_PER_TICK, MioTransport, OutBuf, effective_read_cap_per_tick,
};

/// Shared client connection state between application threads and the `mio` I/O thread.
pub struct ClientShared {
    inner: Mutex<ClientInner>,
    cv: Condvar,
    waker: Waker,
    next_stream_id: AtomicU32,
    next_ping_seq: AtomicU32,
    closed: AtomicBool,
}

struct ClientInner {
    outbound: OutBuf,
    streams: HashMap<u32, StreamState>,
    conn_send_window: usize,
    conn_recv_unacked: usize,
    peer_stream_window: usize,
    local_stream_window: usize,
    local_conn_window: usize,
    max_message_bytes: usize,
    enforce_client_max_send: bool,
    offered_min_version: u16,
    offered_max_version: u16,
    negotiated_version: Option<u16>,
    handshake_err: Option<RpcError>,
    goaway_last_stream_id: Option<u32>,
    pong_received: HashMap<u32, Instant>,
    transport_err: Option<String>,
}

/// Configuration for connecting an `RVRP` client.
#[derive(Clone)]
pub struct ClientConnectConfig {
    pub min_version: u16,
    pub max_version: u16,
    pub max_message_bytes: u32,
    /// When `true` (default), reject oversized outbound payloads locally before writing.
    /// Set to `false` in conformance tests to exercise server-side `max_message_bytes` enforcement.
    pub enforce_client_max_send: bool,
    pub initial_stream_window: u32,
    pub initial_conn_window: u32,
    pub tls: Option<Arc<ClientConfig>>,
    pub tls_server_name: String,
    pub connect_timeout: Duration,
    /// Minimum bytes read per `mio` poll tick before yielding to frame parsing.
    /// Automatically scales up to `min(negotiated_max_message_bytes, 4 MiB)`.
    pub max_read_bytes_per_tick: usize,
}

impl Default for ClientConnectConfig {
    fn default() -> Self {
        Self {
            min_version: MIN_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: DEFAULT_MAX_MSG_BYTES,
            enforce_client_max_send: true,
            initial_stream_window: DEFAULT_STREAM_WINDOW,
            initial_conn_window: DEFAULT_CONN_WINDOW,
            tls: None,
            tls_server_name: "localhost".to_owned(),
            connect_timeout: Duration::from_secs(5),
            max_read_bytes_per_tick: MAX_READ_BYTES_PER_TICK,
        }
    }
}

/// Multiplexed `RVRP` client connection supporting arbitrary concurrent streams over one TCP/TLS socket.
#[derive(Clone)]
pub struct ClientConn {
    shared: Arc<ClientShared>,
    _io_guard: Arc<IoThreadGuard>,
}

struct IoThreadGuard {
    shared: Arc<ClientShared>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for IoThreadGuard {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let _ = self.shared.waker.wake();
        if let Some(h) = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl ClientConn {
    pub fn connect(addr: SocketAddr, cfg: ClientConnectConfig) -> Result<Self, RpcError> {
        let std_tcp = StdTcpStream::connect_timeout(&addr, cfg.connect_timeout)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("connect {addr}: {e}")))?;
        let _ = std_tcp.set_nodelay(true);
        std_tcp
            .set_nonblocking(true)
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("set_nonblocking: {e}")))?;
        let mio_tcp = MioTcpStream::from_std(std_tcp);

        let transport = match cfg.tls.clone() {
            Some(tls_cfg) => {
                let sni = ServerName::try_from(cfg.tls_server_name.clone()).map_err(|e| {
                    RpcError::new(StatusCode::InvalidArgument, format!("invalid sni: {e}"))
                })?;
                let conn = ClientConnection::new(tls_cfg, sni).map_err(|e| {
                    RpcError::new(StatusCode::Internal, format!("tls client init: {e}"))
                })?;
                MioTransport::TlsClient(mio_tcp, Box::new(conn))
            }
            None => MioTransport::Plain(mio_tcp),
        };
        Self::connect_with_transport(transport, cfg)
    }

    /// Connect to a local `RvrpServer` over a Unix domain socket (`unix://` IPC).
    #[cfg(unix)]
    pub fn connect_unix(
        path: impl AsRef<Path>,
        cfg: ClientConnectConfig,
    ) -> Result<Self, RpcError> {
        if cfg.tls.is_some() {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "TLS over Unix domain sockets is not supported; use plaintext unix://",
            ));
        }
        let path_ref = path.as_ref();
        let std_unix = StdUnixStream::connect(path_ref).map_err(|e| {
            RpcError::new(
                StatusCode::Unavailable,
                format!("connect unix `{}`: {e}", path_ref.display()),
            )
        })?;
        std_unix
            .set_nonblocking(true)
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("set_nonblocking: {e}")))?;
        let mio_unix = MioUnixStream::from_std(std_unix);
        Self::connect_with_transport(MioTransport::PlainUnix(mio_unix), cfg)
    }

    fn connect_with_transport(
        mut transport: MioTransport,
        cfg: ClientConnectConfig,
    ) -> Result<Self, RpcError> {
        let poll = Poll::new()
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("mio poll: {e}")))?;
        transport
            .register(
                poll.registry(),
                Token(0),
                Interest::READABLE | Interest::WRITABLE,
            )
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("mio register: {e}")))?;
        let waker = Waker::new(poll.registry(), Token(1))
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("mio waker: {e}")))?;

        let hello = HelloPayload {
            min_version: cfg.min_version,
            max_version: cfg.max_version,
            max_message_bytes: cfg.max_message_bytes,
            initial_stream_window: cfg.initial_stream_window,
            initial_conn_window: cfg.initial_conn_window,
        };
        let hello_bytes = hello.encode();
        let hello_frame = RawFrame {
            header: FrameHeader {
                frame_type: FRAME_HELLO,
                flags: 0,
                method_id: 0,
                stream_id: 0,
                payload_len: hello_bytes.len() as u32,
                aux: 0,
            },
            payload: hello_bytes,
        };
        let mut init_out = OutBuf::with_capacity(64);
        enqueue_frame(&mut init_out, &hello_frame);

        let configured_read_cap = cfg.max_read_bytes_per_tick;
        let shared = Arc::new(ClientShared {
            inner: Mutex::new(ClientInner {
                outbound: init_out,
                streams: HashMap::new(),
                conn_send_window: cfg.initial_conn_window as usize,
                conn_recv_unacked: 0,
                peer_stream_window: cfg.initial_stream_window as usize,
                local_stream_window: cfg.initial_stream_window as usize,
                local_conn_window: cfg.initial_conn_window as usize,
                max_message_bytes: cfg.max_message_bytes as usize,
                enforce_client_max_send: cfg.enforce_client_max_send,
                offered_min_version: cfg.min_version,
                offered_max_version: cfg.max_version,
                negotiated_version: None,
                handshake_err: None,
                goaway_last_stream_id: None,
                pong_received: HashMap::new(),
                transport_err: None,
            }),
            cv: Condvar::new(),
            waker,
            next_stream_id: AtomicU32::new(1),
            next_ping_seq: AtomicU32::new(1),
            closed: AtomicBool::new(false),
        });

        let io_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rvrpc-client-io".to_owned())
            .spawn(move || run_client_io_loop(poll, transport, io_shared, configured_read_cap))
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("spawn io thread: {e}")))?;

        let guard = Arc::new(IoThreadGuard {
            shared: Arc::clone(&shared),
            handle: Mutex::new(Some(handle)),
        });

        let deadline = Instant::now() + cfg.connect_timeout;
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        while g.negotiated_version.is_none()
            && g.handshake_err.is_none()
            && g.transport_err.is_none()
        {
            let now = Instant::now();
            if now >= deadline {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "timed out waiting for RVRP HELLO(ACK)",
                ));
            }
            let (guard_res, _) = shared
                .cv
                .wait_timeout(g, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            g = guard_res;
        }
        if let Some(err) = g.handshake_err.clone() {
            return Err(err);
        }
        if let Some(ref terr) = g.transport_err {
            return Err(RpcError::new(StatusCode::Unavailable, terr.clone()));
        }
        drop(g);

        Ok(Self {
            shared,
            _io_guard: guard,
        })
    }

    pub fn negotiated_version(&self) -> u16 {
        let g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.negotiated_version.unwrap_or(0)
    }

    pub fn max_message_bytes(&self) -> usize {
        let g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.max_message_bytes
    }

    pub fn goaway_received(&self) -> Option<u32> {
        let g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.goaway_last_stream_id
    }

    pub fn is_draining(&self) -> bool {
        self.goaway_received().is_some()
    }

    /// Send a keepalive `PING` and wait for the matching `PING(ACK)`.
    pub fn ping(&self, timeout: Duration) -> Result<Duration, RpcError> {
        let seq = self.shared.next_ping_seq.fetch_add(1, Ordering::Relaxed);
        let t0 = Instant::now();
        {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            let f = RawFrame {
                header: FrameHeader {
                    frame_type: FRAME_PING,
                    flags: 0,
                    method_id: 0,
                    stream_id: 0,
                    payload_len: 0,
                    aux: seq,
                },
                payload: Vec::new(),
            };
            enqueue_frame(&mut g.outbound, &f);
        }
        let _ = self.shared.waker.wake();

        let deadline = t0 + timeout;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(at) = g.pong_received.remove(&seq) {
                return Ok(at.saturating_duration_since(t0));
            }
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "PING timed out",
                ));
            }
            let (ng, _) = self
                .shared
                .cv
                .wait_timeout(g, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }

    /// Execute a unary RPC in ONE outbound `OPEN|HALF_CLOSE` frame and receive the response.
    ///
    /// When `opts` carries no auth token and no metadata, sets [`FLAG_NO_META`] so the
    /// request payload rides directly after the 16-byte header with zero framing overhead.
    pub fn call_unary(
        &self,
        method_id: u16,
        body: &[u8],
        opts: &CallOptions,
    ) -> Result<Vec<u8>, RpcError> {
        let (deadline_at, deadline_ms) = compute_deadline(opts.deadline);
        let meta_buf;
        let (flags, payload): (u8, &[u8]) = if opts.is_meta_empty() {
            (FLAG_HALF_CLOSE | FLAG_NO_META | opts.extra_flags(), body)
        } else {
            meta_buf = encode_open_payload(opts, Some(body))?;
            (FLAG_HALF_CLOSE | opts.extra_flags(), &meta_buf)
        };
        let stream_id = self.shared.next_stream_id.fetch_add(2, Ordering::Relaxed);

        let inbox = {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.enforce_client_max_send && payload.len() > g.max_message_bytes {
                return Err(RpcError::new(
                    StatusCode::ResourceExhausted,
                    format!(
                        "request payload {} exceeds max_message_bytes {}",
                        payload.len(),
                        g.max_message_bytes
                    ),
                ));
            }
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            if let Some(last_id) = g.goaway_last_stream_id
                && stream_id > last_id
            {
                return Err(RpcError::new(
                    StatusCode::Unavailable,
                    "connection is draining (GOAWAY received)",
                ));
            }
            let peer_win = g.peer_stream_window;
            let st = StreamState::new(peer_win);
            let inbox = Arc::clone(&st.inbox);
            g.streams.insert(stream_id, st);
            let hdr = FrameHeader {
                frame_type: FRAME_OPEN,
                flags,
                method_id,
                stream_id,
                payload_len: payload.len() as u32,
                aux: deadline_ms,
            };
            enqueue_frame_parts(&mut g.outbound, &hdr, payload);
            inbox
        };
        let _ = self.shared.waker.wake();

        let mut stream = ClientStream {
            shared: Arc::clone(&self.shared),
            stream_id,
            inbox,
            deadline_at,
            finished: false,
        };
        let mut resp_data: Option<Vec<u8>> = None;
        loop {
            match stream.recv_next()? {
                RecvItem::Data(chunk) => match &mut resp_data {
                    Some(existing) => existing.extend_from_slice(&chunk),
                    None => resp_data = Some(chunk),
                },
                RecvItem::DataAndEndOk(chunk) => {
                    return match resp_data {
                        Some(mut existing) => {
                            existing.extend_from_slice(&chunk);
                            Ok(existing)
                        }
                        None => Ok(chunk),
                    };
                }
                RecvItem::EndOk => {
                    return Ok(resp_data.unwrap_or_default());
                }
            }
        }
    }

    /// Open a bidirectional streaming call on this connection.
    pub fn open_stream(
        &self,
        method_id: u16,
        opts: &CallOptions,
    ) -> Result<ClientStream, RpcError> {
        let (deadline_at, deadline_ms) = compute_deadline(opts.deadline);
        let (flags, payload) = if opts.is_meta_empty() {
            (FLAG_NO_META | opts.extra_flags(), Vec::new())
        } else {
            (opts.extra_flags(), encode_open_payload(opts, None)?)
        };
        let stream_id = self.shared.next_stream_id.fetch_add(2, Ordering::Relaxed);

        let inbox = {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.enforce_client_max_send && payload.len() > g.max_message_bytes {
                return Err(RpcError::new(
                    StatusCode::ResourceExhausted,
                    "OPEN metadata exceeds max_message_bytes",
                ));
            }
            if let Some(ref e) = g.transport_err {
                return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
            }
            if let Some(last_id) = g.goaway_last_stream_id
                && stream_id > last_id
            {
                return Err(RpcError::new(
                    StatusCode::Unavailable,
                    "connection is draining (GOAWAY received)",
                ));
            }
            let peer_win = g.peer_stream_window;
            let st = StreamState::new(peer_win);
            let inbox = Arc::clone(&st.inbox);
            g.streams.insert(stream_id, st);
            let f = RawFrame {
                header: FrameHeader {
                    frame_type: FRAME_OPEN,
                    flags,
                    method_id,
                    stream_id,
                    payload_len: payload.len() as u32,
                    aux: deadline_ms,
                },
                payload,
            };
            enqueue_frame(&mut g.outbound, &f);
            inbox
        };
        let _ = self.shared.waker.wake();

        Ok(ClientStream {
            shared: Arc::clone(&self.shared),
            stream_id,
            inbox,
            deadline_at,
            finished: false,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum RecvItem {
    Data(Vec<u8>),
    DataAndEndOk(Vec<u8>),
    EndOk,
}

/// Active bidirectional client stream with per-stream flow control, half-close, deadline, and cancel.
pub struct ClientStream {
    shared: Arc<ClientShared>,
    stream_id: u32,
    inbox: Arc<StreamInbox>,
    deadline_at: Instant,
    finished: bool,
}

impl ClientStream {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Send one binary message on this stream, respecting per-stream and per-connection flow control.
    pub fn send(&mut self, data: &[u8]) -> Result<(), RpcError> {
        self.send_with_flags(data, 0)
    }

    /// Half-close the client send side while keeping the receive side open.
    pub fn close_send(&mut self) -> Result<(), RpcError> {
        self.send_with_flags(&[], FLAG_HALF_CLOSE)
    }

    fn send_with_flags(&mut self, data: &[u8], flags: u8) -> Result<(), RpcError> {
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.enforce_client_max_send && data.len() > g.max_message_bytes {
            return Err(RpcError::new(
                StatusCode::ResourceExhausted,
                format!(
                    "message size {} exceeds max_message_bytes {}",
                    data.len(),
                    g.max_message_bytes
                ),
            ));
        }

        if !data.is_empty() {
            loop {
                if let Some(ref e) = g.transport_err {
                    return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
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
                    send_cancel_locked(&mut g, self.stream_id, StatusCode::DeadlineExceeded);
                    g.streams.remove(&self.stream_id);
                    self.drain_unread_conn_credit(&mut g);
                    drop(g);
                    let _ = self.shared.waker.wake();
                    self.finished = true;
                    return Err(RpcError::new(
                        StatusCode::DeadlineExceeded,
                        "stream send exceeded deadline waiting for flow-control window",
                    ));
                }
                let (ng, _) = self
                    .shared
                    .cv
                    .wait_timeout(g, self.deadline_at.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                g = ng;
            }
        } else if let Some(ref e) = g.transport_err {
            return Err(RpcError::new(StatusCode::Unavailable, e.clone()));
        }

        let f = RawFrame {
            header: FrameHeader {
                frame_type: FRAME_DATA,
                flags,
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

    fn drain_unread_conn_credit(&self, g: &mut ClientInner) {
        let mut unread_bytes = 0usize;
        {
            let mut q = self.inbox.queue.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(ev) = q.pop_front() {
                if let StreamEvent::Data(b) = ev {
                    unread_bytes = unread_bytes.saturating_add(b.len());
                }
            }
        }
        if unread_bytes > 0 {
            g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(unread_bytes);
            let conn_thresh = (g.local_conn_window / 2).max(1);
            if g.conn_recv_unacked >= conn_thresh {
                let c_delta = g.conn_recv_unacked as u32;
                g.conn_recv_unacked = 0;
                enqueue_window_update(&mut g.outbound, 0, c_delta);
            }
        }
    }

    /// Explicitly cancel this stream and notify the server so it stops in-flight work.
    pub fn cancel(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        send_cancel_locked(&mut g, self.stream_id, StatusCode::Cancelled);
        g.streams.remove(&self.stream_id);
        self.drain_unread_conn_credit(&mut g);
        drop(g);
        let _ = self.shared.waker.wake();
    }

    /// Receive the next message or explicit `END_STREAM` status, replenishing flow-control credit.
    pub fn recv_next(&mut self) -> Result<RecvItem, RpcError> {
        loop {
            let ev = {
                let mut q = self.inbox.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(item) = q.pop_front() {
                        break item;
                    }
                    let now = Instant::now();
                    if now >= self.deadline_at {
                        drop(q);
                        self.finished = true;
                        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        send_cancel_locked(&mut g, self.stream_id, StatusCode::DeadlineExceeded);
                        g.streams.remove(&self.stream_id);
                        self.drain_unread_conn_credit(&mut g);
                        drop(g);
                        let _ = self.shared.waker.wake();
                        return Err(RpcError::new(
                            StatusCode::DeadlineExceeded,
                            "call deadline exceeded",
                        ));
                    }
                    let (nq, _) = self
                        .inbox
                        .cv
                        .wait_timeout(q, self.deadline_at.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    q = nq;
                }
            };

            match ev {
                StreamEvent::Data(bytes) => {
                    let len = bytes.len();
                    let mut wake = false;
                    {
                        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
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
                    }
                    if wake {
                        let _ = self.shared.waker.wake();
                    }
                    return Ok(RecvItem::Data(bytes));
                }
                StreamEvent::DataAndEndOk(bytes) => {
                    self.finished = true;
                    return Ok(RecvItem::DataAndEndOk(bytes));
                }
                StreamEvent::HalfClose => continue,
                StreamEvent::EndStream(StatusCode::Ok, _, _) => {
                    self.finished = true;
                    return Ok(RecvItem::EndOk);
                }
                StreamEvent::EndStream(code, msg, details) => {
                    self.finished = true;
                    return Err(RpcError::with_details(code, msg, details));
                }
                StreamEvent::TransportError(msg) => {
                    self.finished = true;
                    return Err(RpcError::new(StatusCode::Unavailable, msg));
                }
            }
        }
    }
}

impl Drop for ClientStream {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
        }
    }
}

fn send_cancel_locked(g: &mut ClientInner, stream_id: u32, code: StatusCode) {
    let f = RawFrame {
        header: FrameHeader {
            frame_type: FRAME_CANCEL,
            flags: 0,
            method_id: 0,
            stream_id,
            payload_len: 0,
            aux: code as u32,
        },
        payload: Vec::new(),
    };
    enqueue_frame(&mut g.outbound, &f);
}

fn run_client_io_loop(
    mut poll: Poll,
    mut transport: MioTransport,
    shared: Arc<ClientShared>,
    configured_read_cap: usize,
) {
    let mut events = Events::with_capacity(64);
    let mut read_buf: Vec<u8> = Vec::with_capacity(65536);
    let mut read_pos: usize = 0;

    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = transport.drive_write(&mut g.outbound);
    }

    let mut hit_read_cap = false;
    let fail_reason: Option<String> = loop {
        if shared.closed.load(Ordering::Acquire) {
            break None;
        }
        let poll_timeout = if hit_read_cap {
            Duration::ZERO
        } else {
            Duration::from_millis(50)
        };
        if let Err(e) = poll.poll(&mut events, Some(poll_timeout)) {
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            break Some(format!("mio poll error: {e}"));
        }

        let mut readable = hit_read_cap || events.is_empty();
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

        {
            let write_res = {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if writable_or_woken || transport.wants_write(&g.outbound) {
                    transport.drive_write(&mut g.outbound)
                } else {
                    Ok(())
                }
            };
            if let Err(e) = write_res {
                break Some(format!("transport write error: {e}"));
            }
        }

        hit_read_cap = false;
        if readable {
            let read_cap = {
                let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                effective_read_cap_per_tick(configured_read_cap, g.max_message_bytes)
            };
            match transport.drive_read_bounded(&mut read_buf, read_cap) {
                Ok((eof, capped)) => {
                    hit_read_cap = capped;
                    if let Err(proto_err) = parse_client_frames(&shared, &read_buf, &mut read_pos) {
                        break Some(proto_err);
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
                    let write_res = {
                        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if transport.wants_write(&g.outbound) {
                            transport.drive_write(&mut g.outbound)
                        } else {
                            Ok(())
                        }
                    };
                    if let Err(e) = write_res {
                        break Some(format!("transport write error: {e}"));
                    }
                    if eof {
                        break Some("connection closed before END_STREAM".to_owned());
                    }
                }
                Err(e) => break Some(format!("transport read error: {e}")),
            }
        }
    };

    let msg = fail_reason.unwrap_or_else(|| "client connection closed".to_owned());
    let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    if g.transport_err.is_none() {
        g.transport_err = Some(msg.clone());
    }
    for st in g.streams.values_mut() {
        if !st.recv_ended {
            st.recv_ended = true;
            st.inbox.push(StreamEvent::TransportError(msg.clone()));
        }
    }
    shared.cv.notify_all();
}

fn parse_client_frames(
    shared: &Arc<ClientShared>,
    buf: &[u8],
    pos: &mut usize,
) -> Result<(), String> {
    if buf.len() - *pos < FRAME_HEADER_LEN {
        return Ok(());
    }
    let mut need_notify = false;
    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        while buf.len() - *pos >= FRAME_HEADER_LEN {
            let mut hdr_arr = [0u8; FRAME_HEADER_LEN];
            hdr_arr.copy_from_slice(&buf[*pos..*pos + FRAME_HEADER_LEN]);
            let hdr = FrameHeader::decode(&hdr_arr);
            let max_msg = g.max_message_bytes;
            if let Err(e) = hdr.validate(max_msg.saturating_add(4096)) {
                return Err(format!("invalid frame header from server: {e}"));
            }
            let plen = hdr.payload_len as usize;
            if buf.len() - *pos < FRAME_HEADER_LEN + plen {
                break;
            }
            let payload = &buf[*pos + FRAME_HEADER_LEN..*pos + FRAME_HEADER_LEN + plen];
            *pos += FRAME_HEADER_LEN + plen;

            match hdr.frame_type {
                FRAME_HELLO if (hdr.flags & FLAG_ACK) != 0 => {
                    if g.negotiated_version.is_some() {
                        return Err("duplicate HELLO(ACK) from server".to_owned());
                    }
                    match HelloPayload::decode(payload) {
                        Ok(hp) => {
                            if hp.min_version != hp.max_version
                                || hp.max_version < MIN_PROTOCOL_VERSION
                                || hp.max_version < g.offered_min_version
                                || hp.max_version > g.offered_max_version
                            {
                                g.handshake_err = Some(RpcError::protocol(format!(
                                    "server negotiated out-of-range version {}..={} for offered {}..={}",
                                    hp.min_version,
                                    hp.max_version,
                                    g.offered_min_version,
                                    g.offered_max_version
                                )));
                            } else {
                                g.negotiated_version = Some(hp.max_version);
                                g.max_message_bytes =
                                    g.max_message_bytes.min(hp.max_message_bytes as usize);
                                g.peer_stream_window = hp.initial_stream_window as usize;
                                g.conn_send_window = hp.initial_conn_window as usize;
                            }
                            need_notify = true;
                        }
                        Err(e) => {
                            g.handshake_err = Some(e);
                            need_notify = true;
                        }
                    }
                }
                FRAME_HELLO => {
                    return Err("unexpected non-ACK HELLO frame from server".to_owned());
                }
                FRAME_DATA => {
                    if (hdr.flags & FLAG_END_STREAM) != 0 && hdr.aux == StatusCode::Ok as u32 {
                        // Single-frame unary reply (`send_unary_reply`) does not deduct
                        // connection flow-control credits, so we must not inflate
                        // `conn_recv_unacked` here.
                        if let Some(st) = g.streams.remove(&hdr.stream_id) {
                            st.inbox.push(StreamEvent::DataAndEndOk(payload.to_vec()));
                        }
                    } else if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                        // Push directly under `shared.inner` (strict lock order
                        // `shared.inner -> inbox.queue`, matching `drain_unread_conn_credit`
                        // and `fail_all_client_streams`) so a concurrent `ClientStream::cancel()`
                        // cannot remove the stream and drain its inbox before our `Data` lands.
                        if !payload.is_empty() {
                            st.buffered_recv_bytes += payload.len();
                            st.inbox.push(StreamEvent::Data(payload.to_vec()));
                        }
                        if (hdr.flags & FLAG_HALF_CLOSE) != 0 {
                            st.inbox.push(StreamEvent::HalfClose);
                        }
                        if (hdr.flags & FLAG_END_STREAM) != 0 {
                            let code = StatusCode::from_u32(hdr.aux);
                            if let Some(removed) = g.streams.remove(&hdr.stream_id) {
                                removed.inbox.push(StreamEvent::EndStream(
                                    code,
                                    String::new(),
                                    Vec::new(),
                                ));
                            }
                        }
                    } else if !payload.is_empty() && (hdr.flags & FLAG_END_STREAM) == 0 {
                        // Stream was already cancelled/dropped locally while DATA was in flight;
                        // return connection-level flow-control credit so sibling streams never stall.
                        g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(payload.len());
                        let conn_thresh = (g.local_conn_window / 2).max(1);
                        if g.conn_recv_unacked >= conn_thresh {
                            let c_delta = g.conn_recv_unacked as u32;
                            g.conn_recv_unacked = 0;
                            enqueue_window_update(&mut g.outbound, 0, c_delta);
                        }
                    }
                }
                FRAME_END_STREAM => {
                    let code = StatusCode::from_u32(hdr.aux);
                    let (msg, details) = decode_end_stream_payload(hdr.flags, payload)
                        .unwrap_or_else(|e| (e.message, Vec::new()));
                    if let Some(st) = g.streams.remove(&hdr.stream_id) {
                        st.inbox.push(StreamEvent::EndStream(code, msg, details));
                    }
                }
                FRAME_WINDOW_UPDATE => {
                    let delta = hdr.aux as usize;
                    if hdr.stream_id == 0 {
                        g.conn_send_window = g.conn_send_window.saturating_add(delta);
                    } else if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                        st.send_window = st.send_window.saturating_add(delta);
                    }
                    need_notify = true;
                }
                FRAME_PING => {
                    if (hdr.flags & FLAG_ACK) != 0 {
                        g.pong_received.insert(hdr.aux, Instant::now());
                        need_notify = true;
                    } else {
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
                }
                FRAME_GOAWAY => {
                    g.goaway_last_stream_id = Some(hdr.aux);
                    if g.negotiated_version.is_none() {
                        let msg = String::from_utf8_lossy(payload).into_owned();
                        g.handshake_err = Some(RpcError::new(
                            StatusCode::InvalidArgument,
                            if msg.is_empty() {
                                "server rejected handshake with GOAWAY".to_owned()
                            } else {
                                msg
                            },
                        ));
                    }
                    need_notify = true;
                }
                _ => {}
            }
        }
    }
    if need_notify {
        shared.cv.notify_all();
    }
    Ok(())
}
