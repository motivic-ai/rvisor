#![forbid(unsafe_code)]

//! `rvisor-rpc` (`RVRP`) multiplexed binary RPC transport (Candidate 2 for Issue #98).
//!
//! Built to meet every gRPC guarantee before benchmarking:
//! - Single-connection multi-stream multiplexing (`u32` stream IDs, independent ordering)
//! - Credit-based per-stream AND per-connection flow control (`WINDOW_UPDATE`)
//! - Monotonic per-call deadline carried in `OPEN` and enforced on both ends
//! - Far-end cancellation (`CANCEL`) stopping in-flight server work
//! - Explicit `END_STREAM` with structured status code & message (truncation/EOF is always `Unavailable`)
//! - Half-close (`FLAG_HALF_CLOSE`) on request & response streams
//! - Keepalive (`PING` / `PING(ACK)`) and graceful drain (`GOAWAY(last_stream_id)`)
//! - Hard bound on message size (`max_message_bytes`) & bounded receive queues
//! - Per-call credentials & metadata carried over `rustls` TLS 1.3 (`ring` crypto) or plaintext TCP
//! - Connect-time `HELLO` version negotiation (`CURRENT` & `CURRENT - 1`)

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream as StdTcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::net::TcpStream as MioTcpStream;
use mio::{Events, Interest, Poll, Token, Waker};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

pub const RVRP_MAGIC: [u8; 4] = *b"RVRP";
pub const FRAME_HEADER_LEN: usize = 16;
pub const CURRENT_PROTOCOL_VERSION: u16 = 2;
pub const MIN_PROTOCOL_VERSION: u16 = 1;

pub const DEFAULT_MAX_MSG_BYTES: u32 = 1024 * 1024;
pub const DEFAULT_STREAM_WINDOW: u32 = 64 * 1024;
pub const DEFAULT_CONN_WINDOW: u32 = 4 * 1024 * 1024;

// Frame types
pub const FRAME_HELLO: u8 = 1;
pub const FRAME_OPEN: u8 = 2;
pub const FRAME_DATA: u8 = 3;
pub const FRAME_END_STREAM: u8 = 4;
pub const FRAME_WINDOW_UPDATE: u8 = 5;
pub const FRAME_CANCEL: u8 = 6;
pub const FRAME_PING: u8 = 7;
pub const FRAME_GOAWAY: u8 = 8;

// Frame flags
pub const FLAG_HALF_CLOSE: u8 = 0x01;
pub const FLAG_ACK: u8 = 0x02;
pub const FLAG_END_STREAM: u8 = 0x04;

/// Structured RPC status codes matching gRPC semantics.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum StatusCode {
    Ok = 0,
    Cancelled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    Unauthenticated = 16,
}

impl StatusCode {
    pub fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::Cancelled,
            3 => Self::InvalidArgument,
            4 => Self::DeadlineExceeded,
            5 => Self::NotFound,
            7 => Self::PermissionDenied,
            8 => Self::ResourceExhausted,
            12 => Self::Unimplemented,
            13 => Self::Internal,
            14 => Self::Unavailable,
            16 => Self::Unauthenticated,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RpcError {
    pub code: StatusCode,
    pub message: String,
}

impl RpcError {
    pub fn new(code: StatusCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn protocol(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::InvalidArgument, msg)
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

/// Safe bounds-checked little-endian wire cursor used by generated codecs.
pub struct WireCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireCursor<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub fn read_slice(&mut self, len: usize) -> Result<&'a [u8], RpcError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| RpcError::protocol("length overflow"))?;
        if end > self.buf.len() {
            return Err(RpcError::protocol(format!(
                "truncated wire message: need {len} bytes, have {}",
                self.remaining()
            )));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub fn read_array<const N: usize>(&mut self) -> Result<[u8; N], RpcError> {
        let s = self.read_slice(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(s);
        Ok(arr)
    }

    pub fn read_u8(&mut self) -> Result<u8, RpcError> {
        Ok(self.read_array::<1>()?[0])
    }

    pub fn read_u16(&mut self) -> Result<u16, RpcError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    pub fn read_u32(&mut self) -> Result<u32, RpcError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    pub fn read_u64(&mut self) -> Result<u64, RpcError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    pub fn read_i32(&mut self) -> Result<i32, RpcError> {
        Ok(i32::from_le_bytes(self.read_array::<4>()?))
    }

    pub fn read_bytes(&mut self) -> Result<Vec<u8>, RpcError> {
        let len = self.read_u32()? as usize;
        Ok(self.read_slice(len)?.to_vec())
    }

    pub fn read_string(&mut self) -> Result<String, RpcError> {
        let b = self.read_bytes()?;
        String::from_utf8(b).map_err(|_| RpcError::protocol("invalid utf-8 string"))
    }
}

/// Fixed 16-byte `RVRP` frame header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub frame_type: u8,
    pub flags: u8,
    pub method_id: u16,
    pub stream_id: u32,
    pub payload_len: u32,
    pub aux: u32,
}

impl FrameHeader {
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0] = self.frame_type;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.method_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.stream_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..16].copy_from_slice(&self.aux.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8; FRAME_HEADER_LEN]) -> Self {
        Self {
            frame_type: b[0],
            flags: b[1],
            method_id: u16::from_le_bytes([b[2], b[3]]),
            stream_id: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            payload_len: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            aux: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RawFrame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

impl RawFrame {
    pub fn encode_into(&self, dst: &mut Vec<u8>) {
        dst.extend_from_slice(&self.header.encode());
        dst.extend_from_slice(&self.payload);
    }
}

/// Connect-time handshake parameters carried in `HELLO` / `HELLO(ACK)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HelloPayload {
    pub min_version: u16,
    pub max_version: u16,
    pub max_message_bytes: u32,
    pub initial_stream_window: u32,
    pub initial_conn_window: u32,
}

impl HelloPayload {
    pub const WIRE_LEN: usize = 20;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::WIRE_LEN);
        out.extend_from_slice(&RVRP_MAGIC);
        out.extend_from_slice(&self.min_version.to_le_bytes());
        out.extend_from_slice(&self.max_version.to_le_bytes());
        out.extend_from_slice(&self.max_message_bytes.to_le_bytes());
        out.extend_from_slice(&self.initial_stream_window.to_le_bytes());
        out.extend_from_slice(&self.initial_conn_window.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, RpcError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(RpcError::protocol("HELLO payload too short"));
        }
        if bytes[0..4] != RVRP_MAGIC {
            return Err(RpcError::protocol("invalid RVRP magic in HELLO"));
        }
        Ok(Self {
            min_version: u16::from_le_bytes([bytes[4], bytes[5]]),
            max_version: u16::from_le_bytes([bytes[6], bytes[7]]),
            max_message_bytes: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            initial_stream_window: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            initial_conn_window: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
        })
    }
}

/// Per-call options: deadline, bearer token, and arbitrary key-value metadata.
#[derive(Clone, Debug)]
pub struct CallOptions {
    pub deadline: Duration,
    pub auth_token: Option<String>,
    pub metadata: Vec<(String, String)>,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(10),
            auth_token: None,
            metadata: Vec::new(),
        }
    }
}

impl CallOptions {
    pub fn with_auth(token: impl Into<String>) -> Self {
        Self {
            auth_token: Some(token.into()),
            ..Self::default()
        }
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn with_meta(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.metadata.push((key.into(), val.into()));
        self
    }
}

/// Metadata decoded from an `OPEN` frame header.
#[derive(Clone, Debug, Default)]
pub struct OpenMeta {
    pub auth_token: Option<String>,
    pub metadata: Vec<(String, String)>,
    pub inline_body: Option<Vec<u8>>,
}

pub fn encode_open_payload(opts: &CallOptions, inline_body: Option<&[u8]>) -> Vec<u8> {
    let auth_bytes = opts.auth_token.as_deref().unwrap_or("").as_bytes();
    let mut out = Vec::with_capacity(
        4 + auth_bytes.len() + inline_body.map_or(0, |b| b.len()) + opts.metadata.len() * 24,
    );
    out.extend_from_slice(&(auth_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(auth_bytes);
    out.extend_from_slice(&(opts.metadata.len() as u16).to_le_bytes());
    for (k, v) in &opts.metadata {
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        out.extend_from_slice(&(kb.len() as u16).to_le_bytes());
        out.extend_from_slice(kb);
        out.extend_from_slice(&(vb.len() as u16).to_le_bytes());
        out.extend_from_slice(vb);
    }
    if let Some(body) = inline_body {
        out.extend_from_slice(body);
    }
    out
}

pub fn decode_open_payload(bytes: &[u8]) -> Result<OpenMeta, RpcError> {
    let mut cur = WireCursor::new(bytes);
    let auth_len = cur.read_u16()? as usize;
    let auth_slice = cur.read_slice(auth_len)?;
    let auth_token = if auth_len == 0 {
        None
    } else {
        Some(
            String::from_utf8(auth_slice.to_vec())
                .map_err(|_| RpcError::protocol("invalid utf-8 auth token"))?,
        )
    };
    let meta_count = cur.read_u16()? as usize;
    let mut metadata = Vec::with_capacity(meta_count.min(64));
    for _ in 0..meta_count {
        let klen = cur.read_u16()? as usize;
        let k = String::from_utf8(cur.read_slice(klen)?.to_vec())
            .map_err(|_| RpcError::protocol("invalid utf-8 metadata key"))?;
        let vlen = cur.read_u16()? as usize;
        let v = String::from_utf8(cur.read_slice(vlen)?.to_vec())
            .map_err(|_| RpcError::protocol("invalid utf-8 metadata value"))?;
        metadata.push((k, v));
    }
    let rem = cur.remaining();
    let inline_body = if rem > 0 {
        Some(cur.read_slice(rem)?.to_vec())
    } else {
        None
    };
    Ok(OpenMeta {
        auth_token,
        metadata,
        inline_body,
    })
}

/// Build a `rustls::ClientConfig` trusting the provided PEM certificate (`ring` provider).
pub fn build_client_tls_config(ca_cert_pem: &[u8]) -> Result<Arc<ClientConfig>, RpcError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    let mut rd = io::Cursor::new(ca_cert_pem);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut rd)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse ca cert: {e}")))?;
    for c in certs {
        roots
            .add(c)
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("add root cert: {e}")))?;
    }
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("tls versions: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Build a `rustls::ServerConfig` from PEM cert & key (`ring` provider).
pub fn build_server_tls_config(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<ServerConfig>, RpcError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cert_rd = io::Cursor::new(cert_pem);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_rd)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse server cert: {e}")))?;
    let mut key_rd = io::Cursor::new(key_pem);
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_rd)
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("parse server key: {e}")))?
        .ok_or_else(|| RpcError::new(StatusCode::Internal, "no private key found in PEM"))?;
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("tls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| RpcError::new(StatusCode::Internal, format!("server tls cert/key: {e}")))?;
    Ok(Arc::new(cfg))
}

/// Non-blocking plaintext or TLS 1.3 transport driven by `mio::Poll` inside one I/O thread.
pub enum MioTransport {
    Plain(MioTcpStream),
    TlsClient(MioTcpStream, Box<ClientConnection>),
    TlsServer(MioTcpStream, Box<ServerConnection>),
}

impl MioTransport {
    pub fn tcp_mut(&mut self) -> &mut MioTcpStream {
        match self {
            Self::Plain(s) | Self::TlsClient(s, _) | Self::TlsServer(s, _) => s,
        }
    }

    pub fn wants_write(&self, out_plain: &VecDeque<u8>) -> bool {
        match self {
            Self::Plain(_) => !out_plain.is_empty(),
            Self::TlsClient(_, tls) => !out_plain.is_empty() || tls.wants_write(),
            Self::TlsServer(_, tls) => !out_plain.is_empty() || tls.wants_write(),
        }
    }

    /// Read available plaintext bytes into `dst`. Returns `Ok(true)` on clean EOF.
    pub fn drive_read(&mut self, dst: &mut Vec<u8>) -> io::Result<bool> {
        let mut scratch = [0u8; 16384];
        match self {
            Self::Plain(tcp) => loop {
                match tcp.read(&mut scratch) {
                    Ok(0) => return Ok(true),
                    Ok(n) => dst.extend_from_slice(&scratch[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(false),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            },
            Self::TlsClient(tcp, tls) => drive_tls_read_client(tcp, tls, dst),
            Self::TlsServer(tcp, tls) => drive_tls_read_server(tcp, tls, dst),
        }
    }

    /// Flush queued plaintext bytes from `src` out to TCP (encrypting via TLS if enabled).
    pub fn drive_write(&mut self, src: &mut VecDeque<u8>) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => {
                while !src.is_empty() {
                    let (a, _) = src.as_slices();
                    match tcp.write(a) {
                        Ok(0) => {
                            return Err(io::Error::new(ErrorKind::WriteZero, "tcp write zero"));
                        }
                        Ok(n) => {
                            src.drain(..n);
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
            Self::TlsClient(tcp, tls) => {
                loop {
                    let mut fed_any = false;
                    while !src.is_empty() && !tls.is_handshaking() {
                        let (a, _) = src.as_slices();
                        match tls.writer().write(a) {
                            Ok(0) => break,
                            Ok(n) => {
                                src.drain(..n);
                                fed_any = true;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    let mut would_block = false;
                    let mut wrote_any = false;
                    while tls.wants_write() {
                        match tls.write_tls(tcp) {
                            Ok(0) => break,
                            Ok(_) => wrote_any = true,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                would_block = true;
                                break;
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                    }
                    if would_block
                        || src.is_empty()
                        || tls.is_handshaking()
                        || (!fed_any && !wrote_any)
                    {
                        break;
                    }
                }
                Ok(())
            }
            Self::TlsServer(tcp, tls) => {
                loop {
                    let mut fed_any = false;
                    while !src.is_empty() && !tls.is_handshaking() {
                        let (a, _) = src.as_slices();
                        match tls.writer().write(a) {
                            Ok(0) => break,
                            Ok(n) => {
                                src.drain(..n);
                                fed_any = true;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    let mut would_block = false;
                    let mut wrote_any = false;
                    while tls.wants_write() {
                        match tls.write_tls(tcp) {
                            Ok(0) => break,
                            Ok(_) => wrote_any = true,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                would_block = true;
                                break;
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                    }
                    if would_block
                        || src.is_empty()
                        || tls.is_handshaking()
                        || (!fed_any && !wrote_any)
                    {
                        break;
                    }
                }
                Ok(())
            }
        }
    }
}

fn drive_tls_read_client(
    tcp: &mut MioTcpStream,
    tls: &mut ClientConnection,
    dst: &mut Vec<u8>,
) -> io::Result<bool> {
    let mut eof = false;
    let mut scratch = [0u8; 16384];
    loop {
        let mut drained_any = false;
        loop {
            match tls.reader().read(&mut scratch) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    dst.extend_from_slice(&scratch[..n]);
                    drained_any = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(true),
                Err(e) => return Err(e),
            }
        }
        match tls.read_tls(tcp) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(_) => {
                tls.process_new_packets()
                    .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !drained_any {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    loop {
        match tls.reader().read(&mut scratch) {
            Ok(0) => return Ok(true),
            Ok(n) => dst.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(true),
            Err(e) => return Err(e),
        }
    }
    Ok(eof)
}

fn drive_tls_read_server(
    tcp: &mut MioTcpStream,
    tls: &mut ServerConnection,
    dst: &mut Vec<u8>,
) -> io::Result<bool> {
    let mut eof = false;
    let mut scratch = [0u8; 16384];
    loop {
        let mut drained_any = false;
        loop {
            match tls.reader().read(&mut scratch) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    dst.extend_from_slice(&scratch[..n]);
                    drained_any = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(true),
                Err(e) => return Err(e),
            }
        }
        match tls.read_tls(tcp) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(_) => {
                tls.process_new_packets()
                    .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !drained_any {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    loop {
        match tls.reader().read(&mut scratch) {
            Ok(0) => return Ok(true),
            Ok(n) => dst.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(true),
            Err(e) => return Err(e),
        }
    }
    Ok(eof)
}

/// Items delivered to a stream's receive queue.
#[derive(Debug)]
pub enum StreamEvent {
    Data(Vec<u8>),
    DataAndEndOk(Vec<u8>),
    HalfClose,
    EndStream(StatusCode, String),
    TransportError(String),
}

/// Per-stream notification inbox so receiving frames on stream K wakes ONLY
/// stream K's waiting thread (zero thundering-herd wakeups across concurrent streams).
pub struct StreamInbox {
    pub queue: Mutex<VecDeque<StreamEvent>>,
    pub cv: Condvar,
}

impl StreamInbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::with_capacity(4)),
            cv: Condvar::new(),
        })
    }

    pub fn push(&self, ev: StreamEvent) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(ev);
        }
        self.cv.notify_one();
    }
}

pub struct StreamState {
    pub send_window: usize,
    pub recv_unacked: usize,
    pub buffered_recv_bytes: usize,
    pub recv_queue: VecDeque<StreamEvent>,
    pub inbox: Arc<StreamInbox>,
    pub recv_ended: bool,
    pub cancelled: Arc<AtomicBool>,
}

impl StreamState {
    pub fn new(initial_send_window: usize) -> Self {
        Self {
            send_window: initial_send_window,
            recv_unacked: 0,
            buffered_recv_bytes: 0,
            recv_queue: VecDeque::new(),
            inbox: StreamInbox::new(),
            recv_ended: false,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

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
    outbound: VecDeque<u8>,
    streams: HashMap<u32, StreamState>,
    conn_send_window: usize,
    conn_recv_unacked: usize,
    peer_stream_window: usize,
    local_stream_window: usize,
    local_conn_window: usize,
    max_message_bytes: usize,
    enforce_client_max_send: bool,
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

        let mut transport = match cfg.tls {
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

        let poll = Poll::new()
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("mio poll: {e}")))?;
        poll.registry()
            .register(
                transport.tcp_mut(),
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
        let mut init_out = Vec::with_capacity(64);
        hello_frame.encode_into(&mut init_out);

        let shared = Arc::new(ClientShared {
            inner: Mutex::new(ClientInner {
                outbound: VecDeque::from(init_out),
                streams: HashMap::new(),
                conn_send_window: cfg.initial_conn_window as usize,
                conn_recv_unacked: 0,
                peer_stream_window: cfg.initial_stream_window as usize,
                local_stream_window: cfg.initial_stream_window as usize,
                local_conn_window: cfg.initial_conn_window as usize,
                max_message_bytes: cfg.max_message_bytes as usize,
                enforce_client_max_send: cfg.enforce_client_max_send,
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
            .spawn(move || run_client_io_loop(poll, transport, io_shared))
            .map_err(|e| RpcError::new(StatusCode::Internal, format!("spawn io thread: {e}")))?;

        let guard = Arc::new(IoThreadGuard {
            shared: Arc::clone(&shared),
            handle: Mutex::new(Some(handle)),
        });

        // Wait for HELLO(ACK) or handshake rejection.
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
    pub fn call_unary(
        &self,
        method_id: u16,
        body: &[u8],
        opts: &CallOptions,
    ) -> Result<Vec<u8>, RpcError> {
        let deadline_at = Instant::now() + opts.deadline;
        let deadline_ms = opts.deadline.as_millis().min(u32::MAX as u128) as u32;
        let payload = encode_open_payload(opts, Some(body));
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
            let f = RawFrame {
                header: FrameHeader {
                    frame_type: FRAME_OPEN,
                    flags: FLAG_HALF_CLOSE,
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
        let deadline_at = Instant::now() + opts.deadline;
        let deadline_ms = opts.deadline.as_millis().min(u32::MAX as u128) as u32;
        let payload = encode_open_payload(opts, None);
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
                    flags: 0,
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

        // Wait for flow-control credit if sending non-empty DATA.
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

    /// Explicitly cancel this stream and notify the server so it stops in-flight work.
    pub fn cancel(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        send_cancel_locked(&mut g, self.stream_id, StatusCode::Cancelled);
        g.streams.remove(&self.stream_id);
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
                StreamEvent::EndStream(StatusCode::Ok, _) => {
                    self.finished = true;
                    return Ok(RecvItem::EndOk);
                }
                StreamEvent::EndStream(code, msg) => {
                    self.finished = true;
                    return Err(RpcError::new(code, msg));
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

pub fn enqueue_frame(outbound: &mut VecDeque<u8>, f: &RawFrame) {
    let hdr = f.header.encode();
    outbound.extend(&hdr);
    outbound.extend(&f.payload);
}

pub fn enqueue_window_update(outbound: &mut VecDeque<u8>, stream_id: u32, delta: u32) {
    let f = RawFrame {
        header: FrameHeader {
            frame_type: FRAME_WINDOW_UPDATE,
            flags: 0,
            method_id: 0,
            stream_id,
            payload_len: 0,
            aux: delta,
        },
        payload: Vec::new(),
    };
    enqueue_frame(outbound, &f);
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

fn run_client_io_loop(mut poll: Poll, mut transport: MioTransport, shared: Arc<ClientShared>) {
    let mut events = Events::with_capacity(64);
    let mut read_buf: Vec<u8> = Vec::with_capacity(65536);
    let mut read_pos: usize = 0;

    // Kick off initial HELLO / TLS ClientHello immediately.
    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = transport.drive_write(&mut g.outbound);
    }

    let fail_reason: Option<String> = loop {
        if shared.closed.load(Ordering::Acquire) {
            break None;
        }
        if let Err(e) = poll.poll(&mut events, Some(Duration::from_millis(50))) {
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            break Some(format!("mio poll error: {e}"));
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

        // 1. Flush outbound bytes whenever woken, writable, or pending bytes remain.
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

        // 2. Read incoming bytes & parse complete frames when socket is readable.
        if readable {
            match transport.drive_read(&mut read_buf) {
                Ok(eof) => {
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
                    // Flush any immediate PING(ACK) / TLS handshake reply generated by read.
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

    // Fail any remaining open streams so truncation is NEVER mistaken for clean END_STREAM.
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
    let mut deliveries: Vec<(Arc<StreamInbox>, StreamEvent)> = Vec::with_capacity(16);
    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        while buf.len() - *pos >= FRAME_HEADER_LEN {
            let mut hdr_arr = [0u8; FRAME_HEADER_LEN];
            hdr_arr.copy_from_slice(&buf[*pos..*pos + FRAME_HEADER_LEN]);
            let hdr = FrameHeader::decode(&hdr_arr);
            let max_msg = g.max_message_bytes;
            let plen = hdr.payload_len as usize;
            if plen > max_msg.saturating_add(4096) {
                return Err(format!("peer sent oversized frame {plen} > max {max_msg}"));
            }
            if buf.len() - *pos < FRAME_HEADER_LEN + plen {
                break;
            }
            let payload = &buf[*pos + FRAME_HEADER_LEN..*pos + FRAME_HEADER_LEN + plen];
            *pos += FRAME_HEADER_LEN + plen;

            match hdr.frame_type {
                FRAME_HELLO if (hdr.flags & FLAG_ACK) != 0 => match HelloPayload::decode(payload) {
                    Ok(hp) => {
                        g.negotiated_version = Some(hp.max_version);
                        g.max_message_bytes =
                            g.max_message_bytes.min(hp.max_message_bytes as usize);
                        g.peer_stream_window = hp.initial_stream_window as usize;
                        g.conn_send_window = hp.initial_conn_window as usize;
                        need_notify = true;
                    }
                    Err(e) => {
                        g.handshake_err = Some(e);
                        need_notify = true;
                    }
                },
                FRAME_DATA => {
                    if (hdr.flags & FLAG_END_STREAM) != 0 && hdr.aux == StatusCode::Ok as u32 {
                        // Single-frame unary response with explicit END_STREAM(OK): remove stream
                        // immediately and credit connection window without a second lock in caller.
                        let len = payload.len();
                        if let Some(st) = g.streams.remove(&hdr.stream_id) {
                            deliveries
                                .push((st.inbox, StreamEvent::DataAndEndOk(payload.to_vec())));
                        }
                        g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(len);
                        let conn_thresh = (g.local_conn_window / 2).max(1);
                        if g.conn_recv_unacked >= conn_thresh {
                            let c_delta = g.conn_recv_unacked as u32;
                            g.conn_recv_unacked = 0;
                            enqueue_window_update(&mut g.outbound, 0, c_delta);
                        }
                    } else if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                        if !payload.is_empty() {
                            st.buffered_recv_bytes += payload.len();
                            deliveries
                                .push((Arc::clone(&st.inbox), StreamEvent::Data(payload.to_vec())));
                        }
                        if (hdr.flags & FLAG_HALF_CLOSE) != 0 {
                            deliveries.push((Arc::clone(&st.inbox), StreamEvent::HalfClose));
                        }
                        if (hdr.flags & FLAG_END_STREAM) != 0 {
                            let code = StatusCode::from_u32(hdr.aux);
                            if let Some(removed) = g.streams.remove(&hdr.stream_id) {
                                deliveries.push((
                                    removed.inbox,
                                    StreamEvent::EndStream(code, String::new()),
                                ));
                            }
                        }
                    }
                }
                FRAME_END_STREAM => {
                    let code = StatusCode::from_u32(hdr.aux);
                    let msg = String::from_utf8_lossy(payload).into_owned();
                    if let Some(st) = g.streams.remove(&hdr.stream_id) {
                        deliveries.push((st.inbox, StreamEvent::EndStream(code, msg)));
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
    // Deliver to per-stream inboxes AFTER dropping `shared.inner` so woken callers
    // never block on the connection lock!
    for (inbox, ev) in deliveries {
        inbox.push(ev);
    }
    if need_notify {
        shared.cv.notify_all();
    }
    Ok(())
}
