//! Zero-thread-hop synchronous unary client speaking the 16-byte `RVRP` v2 wire protocol.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream as StdTcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream as StdUnixStream;
#[cfg(unix)]
use std::path::Path;
use std::time::{Duration, Instant};

use super::client::ClientConnectConfig;
use super::frame::{
    CallOptions, FLAG_ACK, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_DATA,
    FRAME_END_STREAM, FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN, FRAME_PING,
    FrameHeader, HelloPayload, MAX_HARD_FRAME_PAYLOAD, MIN_PROTOCOL_VERSION, RpcError, StatusCode,
    compute_deadline, decode_end_stream_payload, encode_open_payload,
};

enum SyncStream {
    Tcp(StdTcpStream),
    #[cfg(unix)]
    Unix(StdUnixStream),
}

impl SyncStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(u) => u.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            #[cfg(unix)]
            Self::Unix(u) => u.set_write_timeout(dur),
        }
    }
}

impl Read for SyncStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.read(buf),
        }
    }
}

impl Write for SyncStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(u) => u.flush(),
        }
    }
}

/// One unary call entry for [`SyncClientConn::call_unary_batch`].
pub struct UnaryCall<'a> {
    pub method_id: u16,
    pub body: &'a [u8],
    pub opts: &'a CallOptions,
}

impl<'a> UnaryCall<'a> {
    pub fn new(method_id: u16, body: &'a [u8], opts: &'a CallOptions) -> Self {
        Self {
            method_id,
            body,
            opts,
        }
    }
}

/// Zero-thread-hop synchronous unary client speaking the exact 16-byte `RVRP` v2 wire
/// protocol against any [`crate::RvrpServer`].
///
/// Ideal for single-request-in-flight callers, pipelined batch writers, or connection pools
/// (such as `rvisor-worker-data` / `rvisor-warden-data`) that want blocking-socket latency
/// over TCP or `unix://` with zero background I/O thread wakeup overhead while staying 100%
/// wire-compatible with multiplexed [`super::ClientConn`] servers.
pub struct SyncClientConn {
    stream: SyncStream,
    negotiated_version: u16,
    max_message_bytes: usize,
    next_stream_id: u32,
    goaway_last_stream_id: Option<u32>,
    poisoned: bool,
    tx_buf: Vec<u8>,
    rx_buf: Vec<u8>,
    frame_buf: Vec<u8>,
}

#[inline]
fn next_stream_id_after(sid: u32) -> u32 {
    let next = sid.wrapping_add(2);
    if next == 0 { 1 } else { next }
}

impl SyncClientConn {
    pub fn connect(addr: SocketAddr, cfg: ClientConnectConfig) -> Result<Self, RpcError> {
        if cfg.tls.is_some() {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "SyncClientConn supports plaintext TCP/unix only; use ClientConn for TLS 1.3",
            ));
        }
        let stream = StdTcpStream::connect_timeout(&addr, cfg.connect_timeout)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("connect {addr}: {e}")))?;
        let _ = stream.set_nodelay(true);
        Self::connect_stream(SyncStream::Tcp(stream), cfg)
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
                "SyncClientConn supports plaintext TCP/unix only; use ClientConn for TLS 1.3",
            ));
        }
        let path_ref = path.as_ref();
        let stream = StdUnixStream::connect(path_ref).map_err(|e| {
            RpcError::new(
                StatusCode::Unavailable,
                format!("connect unix `{}`: {e}", path_ref.display()),
            )
        })?;
        Self::connect_stream(SyncStream::Unix(stream), cfg)
    }

    fn connect_stream(mut stream: SyncStream, cfg: ClientConnectConfig) -> Result<Self, RpcError> {
        let _ = stream.set_read_timeout(Some(cfg.connect_timeout));
        let _ = stream.set_write_timeout(Some(cfg.connect_timeout));

        let hello = HelloPayload {
            min_version: cfg.min_version,
            max_version: cfg.max_version,
            max_message_bytes: cfg.max_message_bytes,
            initial_stream_window: cfg.initial_stream_window,
            initial_conn_window: cfg.initial_conn_window,
        };
        let hello_bytes = hello.encode();
        let hdr = FrameHeader {
            frame_type: FRAME_HELLO,
            flags: 0,
            method_id: 0,
            stream_id: 0,
            payload_len: hello_bytes.len() as u32,
            aux: 0,
        };
        let mut tx_buf = Vec::with_capacity(32768);
        tx_buf.extend_from_slice(&hdr.encode());
        tx_buf.extend_from_slice(&hello_bytes);
        stream
            .write_all(&tx_buf)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("write HELLO: {e}")))?;

        let mut rh = [0u8; FRAME_HEADER_LEN];
        stream
            .read_exact(&mut rh)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, format!("read HELLO ACK: {e}")))?;
        let resp_hdr = FrameHeader::decode(&rh);
        resp_hdr.validate(MAX_HARD_FRAME_PAYLOAD as usize)?;
        let plen = resp_hdr.payload_len as usize;
        let mut rx_buf = Vec::with_capacity(32768);
        rx_buf.resize(plen, 0);
        if plen > 0 {
            stream.read_exact(&mut rx_buf).map_err(|e| {
                RpcError::new(StatusCode::Unavailable, format!("read HELLO body: {e}"))
            })?;
        }
        if resp_hdr.frame_type == FRAME_GOAWAY {
            let msg = String::from_utf8_lossy(&rx_buf).into_owned();
            return Err(RpcError::new(StatusCode::InvalidArgument, msg));
        }
        if resp_hdr.frame_type != FRAME_HELLO || (resp_hdr.flags & FLAG_ACK) == 0 {
            return Err(RpcError::protocol("expected HELLO(ACK)"));
        }
        let ack = HelloPayload::decode(&rx_buf)?;
        if ack.min_version != ack.max_version
            || ack.max_version < MIN_PROTOCOL_VERSION
            || ack.max_version < cfg.min_version
            || ack.max_version > cfg.max_version
        {
            return Err(RpcError::protocol(format!(
                "server negotiated out-of-range version {}..={} for offered {}..={}",
                ack.min_version, ack.max_version, cfg.min_version, cfg.max_version
            )));
        }

        Ok(Self {
            stream,
            negotiated_version: ack.max_version,
            max_message_bytes: (cfg.max_message_bytes.min(ack.max_message_bytes)) as usize,
            next_stream_id: 1,
            goaway_last_stream_id: None,
            poisoned: false,
            tx_buf,
            rx_buf,
            frame_buf: Vec::with_capacity(32768),
        })
    }

    pub fn negotiated_version(&self) -> u16 {
        self.negotiated_version
    }

    pub fn is_draining(&self) -> bool {
        self.goaway_last_stream_id.is_some()
    }

    /// Returns `true` if the connection has not been poisoned by a partial I/O error,
    /// timeout, or framing desynchronization and is not draining (`GOAWAY`).
    pub fn is_healthy(&self) -> bool {
        !self.poisoned && self.goaway_last_stream_id.is_none()
    }

    /// Validate and append one `FRAME_OPEN | FLAG_HALF_CLOSE` frame into `self.tx_buf`,
    /// returning its computed `deadline_at`.
    fn encode_open_into(
        &mut self,
        stream_id: u32,
        method_id: u16,
        body: &[u8],
        opts: &CallOptions,
    ) -> Result<Instant, RpcError> {
        let (deadline_at, deadline_ms) = compute_deadline(opts.deadline);
        if deadline_ms == 0 {
            return Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline already expired",
            ));
        }
        if let Some(last_id) = self.goaway_last_stream_id
            && stream_id > last_id
        {
            return Err(RpcError::new(
                StatusCode::Unavailable,
                "connection is draining (GOAWAY received)",
            ));
        }

        let meta_buf;
        let (flags, payload): (u8, &[u8]) = if opts.is_meta_empty() {
            (FLAG_HALF_CLOSE | FLAG_NO_META | opts.extra_flags(), body)
        } else {
            meta_buf = encode_open_payload(opts, Some(body))?;
            (FLAG_HALF_CLOSE | opts.extra_flags(), &meta_buf)
        };
        if payload.len() > self.max_message_bytes {
            return Err(RpcError::new(
                StatusCode::ResourceExhausted,
                format!(
                    "request payload {} exceeds max_message_bytes {}",
                    payload.len(),
                    self.max_message_bytes
                ),
            ));
        }

        let hdr = FrameHeader {
            frame_type: FRAME_OPEN,
            flags,
            method_id,
            stream_id,
            payload_len: payload.len() as u32,
            aux: deadline_ms,
        };
        self.tx_buf.extend_from_slice(&hdr.encode());
        self.tx_buf.extend_from_slice(payload);
        Ok(deadline_at)
    }

    /// Flush `self.tx_buf` under `deadline`, poisoning the connection on any I/O failure.
    fn write_tx_buf(&mut self, deadline: Instant, op: &str) -> Result<(), RpcError> {
        let rem_w = deadline.saturating_duration_since(Instant::now());
        if rem_w.is_zero() {
            return Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                format!("{op} deadline exceeded before send"),
            ));
        }
        let _ = self.stream.set_write_timeout(Some(rem_w));
        if let Err(e) = self.stream.write_all(&self.tx_buf) {
            self.poisoned = true;
            return Err(
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                    RpcError::new(StatusCode::DeadlineExceeded, format!("{op} timed out"))
                } else {
                    RpcError::new(StatusCode::Unavailable, format!("{op}: {e}"))
                },
            );
        }
        Ok(())
    }

    /// Read and validate the next non-`PING` frame into `self.frame_buf` under `deadline`.
    /// Inbound `PING` probes are answered immediately with `PING(ACK)`.
    fn read_next_frame(
        &mut self,
        deadline: Instant,
        context: &str,
    ) -> Result<FrameHeader, RpcError> {
        let mut rh = [0u8; FRAME_HEADER_LEN];
        loop {
            let rem_r = deadline.saturating_duration_since(Instant::now());
            if rem_r.is_zero() {
                self.poisoned = true;
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    format!("{context} deadline exceeded waiting for response"),
                ));
            }
            let _ = self.stream.set_read_timeout(Some(rem_r));
            if let Err(e) = self.stream.read_exact(&mut rh) {
                self.poisoned = true;
                return Err(
                    if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                        RpcError::new(StatusCode::DeadlineExceeded, "read frame hdr timed out")
                    } else {
                        RpcError::new(StatusCode::Unavailable, format!("read frame hdr: {e}"))
                    },
                );
            }
            let fh = FrameHeader::decode(&rh);
            if let Err(e) = fh.validate(self.max_message_bytes.saturating_add(4096)) {
                self.poisoned = true;
                return Err(e);
            }
            let plen = fh.payload_len as usize;
            self.frame_buf.resize(plen, 0);
            if plen > 0 {
                let rem_b = deadline.saturating_duration_since(Instant::now());
                if rem_b.is_zero() {
                    self.poisoned = true;
                    return Err(RpcError::new(
                        StatusCode::DeadlineExceeded,
                        format!("{context} deadline exceeded reading body"),
                    ));
                }
                let _ = self.stream.set_read_timeout(Some(rem_b));
                if let Err(e) = self.stream.read_exact(&mut self.frame_buf) {
                    self.poisoned = true;
                    return Err(
                        if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                            RpcError::new(StatusCode::DeadlineExceeded, "read body timed out")
                        } else {
                            RpcError::new(StatusCode::Unavailable, format!("read body: {e}"))
                        },
                    );
                }
            }
            if fh.frame_type == FRAME_PING && (fh.flags & FLAG_ACK) == 0 {
                let ack = FrameHeader {
                    frame_type: FRAME_PING,
                    flags: FLAG_ACK,
                    method_id: 0,
                    stream_id: 0,
                    payload_len: 0,
                    aux: fh.aux,
                };
                let _ = self.stream.write_all(&ack.encode());
                continue;
            }
            return Ok(fh);
        }
    }

    /// Execute one unary RPC over the 16-byte `RVRP` frame header directly on the socket,
    /// returning a borrowed slice into the connection's reusable receive buffer (zero per-call alloc).
    pub fn call_unary_slice(
        &mut self,
        method_id: u16,
        body: &[u8],
        opts: &CallOptions,
    ) -> Result<&[u8], RpcError> {
        if self.poisoned {
            return Err(RpcError::new(
                StatusCode::Unavailable,
                "SyncClientConn is poisoned after prior transport/framing error; reconnect",
            ));
        }
        let stream_id = self.next_stream_id;
        let next_sid = next_stream_id_after(stream_id);
        self.tx_buf.clear();
        let deadline_at = self.encode_open_into(stream_id, method_id, body, opts)?;
        self.next_stream_id = next_sid;
        self.write_tx_buf(deadline_at, "write OPEN")?;

        self.rx_buf.clear();
        loop {
            let fh = self.read_next_frame(deadline_at, "call")?;
            let plen = fh.payload_len as usize;
            match fh.frame_type {
                FRAME_DATA if fh.stream_id == stream_id => {
                    if self.rx_buf.len().saturating_add(plen) > self.max_message_bytes {
                        if (fh.flags & FLAG_END_STREAM) == 0 {
                            self.poisoned = true;
                        }
                        return Err(RpcError::new(
                            StatusCode::ResourceExhausted,
                            "accumulated unary response exceeds max_message_bytes",
                        ));
                    }
                    if self.rx_buf.is_empty() && (fh.flags & FLAG_END_STREAM) != 0 {
                        std::mem::swap(&mut self.rx_buf, &mut self.frame_buf);
                    } else if plen > 0 {
                        self.rx_buf.extend_from_slice(&self.frame_buf);
                    }
                    if (fh.flags & FLAG_END_STREAM) != 0 {
                        let code = StatusCode::from_u32(fh.aux);
                        if code == StatusCode::Ok {
                            return Ok(&self.rx_buf);
                        }
                        return Err(RpcError::new(code, "rpc failed"));
                    }
                }
                FRAME_END_STREAM if fh.stream_id == stream_id => {
                    let code = StatusCode::from_u32(fh.aux);
                    if code == StatusCode::Ok {
                        return Ok(&self.rx_buf);
                    }
                    let (msg, details) = match decode_end_stream_payload(fh.flags, &self.frame_buf)
                    {
                        Ok(v) => v,
                        Err(e) => {
                            self.poisoned = true;
                            return Err(e);
                        }
                    };
                    return Err(RpcError::with_details(code, msg, details));
                }
                FRAME_GOAWAY => {
                    self.goaway_last_stream_id = Some(fh.aux);
                    if stream_id > fh.aux {
                        return Err(RpcError::new(
                            StatusCode::Unavailable,
                            "server sent GOAWAY before accepting stream",
                        ));
                    }
                    // Otherwise keep waiting for our accepted in-flight stream to finish.
                }
                _ => continue,
            }
        }
    }

    /// Pipeline `calls` in a single outbound `write_all` syscall and collect all responses
    /// in submission order (tolerating out-of-order server completion, `PING`, and `GOAWAY`).
    ///
    /// Each call carries its own `deadline_ms` in its `OPEN.aux` frame header for server-side
    /// enforcement, while the client socket wait uses `max(deadlines)` across the batch.
    /// Any transport timeout, I/O error, or framing error poisons the connection (`is_healthy() == false`)
    /// so connection pools discard and reconnect rather than reading desynchronized bytes.
    ///
    /// Pairs with [`crate::server::RpcHandler::flush_durable_batch`] so pipelined
    /// `FLAG_DURABLE` bursts coalesce into a single server-side group-commit `fdatasync`.
    pub fn call_unary_batch(
        &mut self,
        calls: &[UnaryCall<'_>],
    ) -> Result<Vec<Result<Vec<u8>, RpcError>>, RpcError> {
        if self.poisoned {
            return Err(RpcError::new(
                StatusCode::Unavailable,
                "SyncClientConn is poisoned after prior transport/framing error; reconnect",
            ));
        }
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut overall_deadline = Instant::now();
        // Track `(index, accumulated_bytes, overflowed)` so multi-frame responses that exceed
        // `max_message_bytes` on a non-final chunk still drain cleanly through `END_STREAM`.
        let mut pending: HashMap<u32, (usize, Vec<u8>, bool)> = HashMap::with_capacity(calls.len());
        let mut results: Vec<Option<Result<Vec<u8>, RpcError>>> =
            (0..calls.len()).map(|_| None).collect();

        // Pre-validate and encode all frames into `self.tx_buf` before writing any bytes.
        self.tx_buf.clear();
        let mut next_sid = self.next_stream_id;
        for (idx, call) in calls.iter().enumerate() {
            let stream_id = next_sid;
            let deadline_at =
                self.encode_open_into(stream_id, call.method_id, call.body, call.opts)?;
            if deadline_at > overall_deadline {
                overall_deadline = deadline_at;
            }
            next_sid = next_stream_id_after(stream_id);
            pending.insert(stream_id, (idx, Vec::new(), false));
        }

        self.next_stream_id = next_sid;
        self.write_tx_buf(overall_deadline, "write OPEN batch")?;

        while !pending.is_empty() {
            let fh = self.read_next_frame(overall_deadline, "batch")?;
            let plen = fh.payload_len as usize;
            match fh.frame_type {
                FRAME_DATA => {
                    if let Some((idx, mut acc, mut overflowed)) = pending.remove(&fh.stream_id) {
                        if !overflowed {
                            if acc.len().saturating_add(plen) > self.max_message_bytes {
                                overflowed = true;
                                acc.clear();
                            } else if plen > 0 {
                                acc.extend_from_slice(&self.frame_buf);
                            }
                        }
                        if (fh.flags & FLAG_END_STREAM) != 0 {
                            if overflowed {
                                results[idx] = Some(Err(RpcError::new(
                                    StatusCode::ResourceExhausted,
                                    "accumulated unary response exceeds max_message_bytes",
                                )));
                            } else {
                                let code = StatusCode::from_u32(fh.aux);
                                if code == StatusCode::Ok {
                                    results[idx] = Some(Ok(acc));
                                } else {
                                    results[idx] = Some(Err(RpcError::new(code, "rpc failed")));
                                }
                            }
                        } else {
                            pending.insert(fh.stream_id, (idx, acc, overflowed));
                        }
                    }
                }
                FRAME_END_STREAM => {
                    if let Some((idx, acc, overflowed)) = pending.remove(&fh.stream_id) {
                        if overflowed {
                            results[idx] = Some(Err(RpcError::new(
                                StatusCode::ResourceExhausted,
                                "accumulated unary response exceeds max_message_bytes",
                            )));
                        } else {
                            let code = StatusCode::from_u32(fh.aux);
                            if code == StatusCode::Ok {
                                results[idx] = Some(Ok(acc));
                            } else {
                                let (msg, details) =
                                    match decode_end_stream_payload(fh.flags, &self.frame_buf) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            self.poisoned = true;
                                            return Err(e);
                                        }
                                    };
                                results[idx] =
                                    Some(Err(RpcError::with_details(code, msg, details)));
                            }
                        }
                    }
                }
                FRAME_GOAWAY => {
                    self.goaway_last_stream_id = Some(fh.aux);
                    let rejected: Vec<u32> = pending
                        .keys()
                        .copied()
                        .filter(|&sid| sid > fh.aux)
                        .collect();
                    for sid in rejected {
                        if let Some((idx, _, _)) = pending.remove(&sid) {
                            results[idx] = Some(Err(RpcError::new(
                                StatusCode::Unavailable,
                                "server sent GOAWAY before accepting stream",
                            )));
                        }
                    }
                }
                _ => continue,
            }
        }

        Ok(results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| {
                    Err(RpcError::new(
                        StatusCode::Internal,
                        "missing batch response entry",
                    ))
                })
            })
            .collect())
    }
}
