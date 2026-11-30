//! Per-sandbox `RVDT` v1 request/response filter for [`crate::DataFile`].
//!
//! Enforces namespace pinning, a guest opcode allowlist, and per-sandbox `object_id` /
//! `session_id` isolation before bytes ever reach the upstream `rvisor-infra-data` socket.
//!
//! Memory is bounded per connection: headers and 8-byte id prefixes are inspected in small
//! fixed buffers, `CreateOrOpenObject` payloads are capped at [`MAX_CREATE_PAYLOAD`], and
//! validated data payloads stream straight through without full-frame buffering.

use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::sync::{Arc, RwLock};

use mio::net::UnixStream;
use rvisor_kernel_abi::errno::Errno;

/// Fixed `RVDT` v1 frame header size in bytes.
const FRAME_HEADER_LEN: usize = 24;
const DATA_FRAME_MAGIC: [u8; 4] = *b"RVDT";
const DATA_PROTO_VERSION: u16 = 1;
const MAX_DATA_FRAME_LEN: u32 = 16 * 1024 * 1024;
/// Maximum `CreateOrOpenObject` payload buffered for inspection.
const MAX_CREATE_PAYLOAD: usize = 64 * 1024;
/// Minimum valid `CreateOrOpenObject` prefix (`kind: u8` + `ns_len: u32` + `name_len: u32` + `session_id: u64`).
const MIN_CREATE_PAYLOAD: usize = 1 + 4 + 4 + 8;
/// Maximum `object_id`s or `session_id`s tracked per sandbox scope.
const MAX_TRACKED_IDS: usize = 65_536;
/// Maximum in-flight `CreateOrOpenObject` or `OpenSession` stream IDs tracked per connection.
const MAX_PENDING_CAPTURES: usize = 1024;
/// Maximum queued local error replies per connection before backpressure (`EAGAIN`).
const MAX_LOCAL_REPLY_BYTES: usize = 64 * 1024;

const FLAG_RESPONSE: u16 = 0x0001;
const FLAG_STREAM_END: u16 = 0x0008;
const FLAG_CANCEL: u16 = 0x0010;
const KNOWN_FLAGS_MASK: u16 = 0x001F;

const STATUS_OK: u16 = 0;
const STATUS_INVALID_FRAME: u16 = 1;
const STATUS_INVALID_ARGUMENT: u16 = 2;
const STATUS_UNAUTHORIZED: u16 = 12;

const OP_HELLO: u16 = 0x0001;
const OP_PING: u16 = 0x0002;
const OP_OPEN_SESSION: u16 = 0x0003;
const OP_HEARTBEAT_SESSION: u16 = 0x0004;
const OP_CLOSE_SESSION: u16 = 0x0005;
const OP_CREATE_OR_OPEN: u16 = 0x0006;
const OP_CANCEL_STREAM: u16 = 0x0009;

/// Per-sandbox isolation policy for [`crate::DataFile`].
///
/// When configured on a [`crate::DataFile`], only guest-permitted `RVDT` v1 opcodes pass to the
/// upstream socket:
/// - `CreateOrOpenObject` must name [`Self::namespace`] exactly and use `session_id == 0` or a
///   session opened by this sandbox.
/// - `HeartbeatSession` / `CloseSession` require a session opened by this sandbox.
/// - Ring, Queue, Dict, Counter, Lock, and Future operations require an `object_id` opened in
///   [`Self::namespace`] or pre-authorized in [`Self::allowed_objects`].
/// - Admin/replication opcodes (`DeleteObject`, `ListObjects`, `BlobRoots`, `0x07xx` sync) and
///   unknown opcodes are rejected locally with `StatusCode::Unauthorized` and never reach the
///   upstream server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataScope {
    /// Exact namespace this sandbox is pinned to.
    pub namespace: String,
    /// Pre-authorized `object_id`s (e.g., a Function pool queue or handed-off Future).
    pub allowed_objects: Vec<u64>,
}

impl DataScope {
    /// Create a scope pinned to `namespace` with no pre-authorized objects.
    pub fn new(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            allowed_objects: Vec::new(),
        }
    }

    /// Pre-authorize a single `object_id` for this sandbox.
    pub fn with_allowed_object(mut self, object_id: u64) -> Self {
        self.allowed_objects.push(object_id);
        self
    }

    /// Pre-authorize multiple `object_id`s for this sandbox.
    pub fn with_allowed_objects(mut self, ids: impl IntoIterator<Item = u64>) -> Self {
        self.allowed_objects.extend(ids);
        self
    }
}

/// Sandbox-wide scope state shared across all open descriptions of one [`crate::DataFile`].
pub(crate) struct ScopeState {
    namespace: String,
    allowed_objects: RwLock<HashSet<u64>>,
    allowed_sessions: RwLock<HashSet<u64>>,
}

impl ScopeState {
    pub(crate) fn new(scope: DataScope) -> Arc<Self> {
        let objects: HashSet<u64> = scope
            .allowed_objects
            .into_iter()
            .take(MAX_TRACKED_IDS)
            .collect();
        Arc::new(Self {
            namespace: scope.namespace,
            allowed_objects: RwLock::new(objects),
            allowed_sessions: RwLock::new(HashSet::new()),
        })
    }

    fn is_object_allowed(&self, id: u64) -> bool {
        self.allowed_objects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    fn allow_object(&self, id: u64) {
        let mut set = self
            .allowed_objects
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if set.len() < MAX_TRACKED_IDS {
            set.insert(id);
        }
    }

    fn is_session_allowed(&self, id: u64) -> bool {
        self.allowed_sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    fn allow_session(&self, id: u64) {
        let mut set = self
            .allowed_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if set.len() < MAX_TRACKED_IDS {
            set.insert(id);
        }
    }

    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Clear all granted object and session IDs (used on snapshot/clone so a clone cannot
    /// inherit parent `object_id` or `session_id` access).
    pub(crate) fn clear_grants(&self) {
        self.allowed_objects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.allowed_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Current `(allowed_objects, allowed_sessions)` counts.
    pub(crate) fn grant_counts(&self) -> (usize, usize) {
        let objs = self
            .allowed_objects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let sess = self
            .allowed_sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        (objs, sess)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum OpcodeClass {
    Passthrough,
    OpenSession,
    SessionIdPrefix,
    CreateOrOpen,
    ObjectIdPrefix,
    Forbidden,
}

const fn classify_opcode(op: u16) -> OpcodeClass {
    match op {
        OP_HELLO | OP_PING | OP_CANCEL_STREAM => OpcodeClass::Passthrough,
        OP_OPEN_SESSION => OpcodeClass::OpenSession,
        OP_HEARTBEAT_SESSION | OP_CLOSE_SESSION => OpcodeClass::SessionIdPrefix,
        OP_CREATE_OR_OPEN => OpcodeClass::CreateOrOpen,
        // Ring (0x0101..=0x0104)
        0x0101..=0x0104
        // Queue (0x0201..=0x0206, including QueueStatsV2)
        | 0x0201..=0x0206
        // Dict (0x0301..=0x0308)
        | 0x0301..=0x0308
        // Counter (0x0401..=0x0404)
        | 0x0401..=0x0404
        // Lock / RLock / RWLock (0x0501..=0x0504)
        | 0x0501..=0x0504
        // Future (0x0601..=0x0604)
        | 0x0601..=0x0604 => OpcodeClass::ObjectIdPrefix,
        _ => OpcodeClass::Forbidden,
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PrefixKind {
    Object,
    Session,
}

enum TxState {
    Header {
        buf: [u8; FRAME_HEADER_LEN],
        len: usize,
    },
    ReadPrefix {
        hdr: [u8; FRAME_HEADER_LEN],
        opcode: u16,
        stream_id: u64,
        kind: PrefixKind,
        buf: [u8; 8],
        len: usize,
        total_payload: usize,
    },
    BufferCreate {
        hdr: [u8; FRAME_HEADER_LEN],
        stream_id: u64,
        buf: Vec<u8>,
        target: usize,
    },
    StreamBody {
        remaining: usize,
    },
    Discard {
        remaining: usize,
        reply: Option<Vec<u8>>,
    },
    Poisoned,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum CaptureKind {
    Object,
    Session,
}

struct RxTracker {
    hdr: [u8; FRAME_HEADER_LEN],
    hdr_len: usize,
    body_rem: usize,
    capture: Option<CaptureKind>,
    cap_buf: [u8; 8],
    cap_len: usize,
    desynced: bool,
}

impl RxTracker {
    const fn new() -> Self {
        Self {
            hdr: [0u8; FRAME_HEADER_LEN],
            hdr_len: 0,
            body_rem: 0,
            capture: None,
            cap_buf: [0u8; 8],
            cap_len: 0,
            desynced: false,
        }
    }

    const fn at_frame_boundary(&self) -> bool {
        !self.desynced && self.hdr_len == 0 && self.body_rem == 0
    }

    /// Observe bytes read from the upstream server, capturing `object_id` / `session_id`
    /// from `Ok` replies to tracked `CreateOrOpenObject` / `OpenSession` streams.
    fn observe(
        &mut self,
        mut bytes: &[u8],
        scope: &ScopeState,
        pending_creates: &mut HashSet<u64>,
        pending_sessions: &mut HashSet<u64>,
    ) {
        if self.desynced {
            return;
        }
        while !bytes.is_empty() {
            if self.body_rem > 0 {
                let take = bytes.len().min(self.body_rem);
                if let Some(kind) = self.capture {
                    let need = 8 - self.cap_len;
                    let copy = take.min(need);
                    self.cap_buf[self.cap_len..self.cap_len + copy].copy_from_slice(&bytes[..copy]);
                    self.cap_len += copy;
                    if self.cap_len == 8 {
                        let id = u64::from_le_bytes(self.cap_buf);
                        match kind {
                            CaptureKind::Object => scope.allow_object(id),
                            CaptureKind::Session => scope.allow_session(id),
                        }
                        self.capture = None;
                    }
                }
                self.body_rem -= take;
                bytes = &bytes[take..];
                continue;
            }
            let need = FRAME_HEADER_LEN - self.hdr_len;
            let take = bytes.len().min(need);
            self.hdr[self.hdr_len..self.hdr_len + take].copy_from_slice(&bytes[..take]);
            self.hdr_len += take;
            bytes = &bytes[take..];
            if self.hdr_len == FRAME_HEADER_LEN {
                self.hdr_len = 0;
                let version = u16::from_le_bytes([self.hdr[4], self.hdr[5]]);
                let flags = u16::from_le_bytes([self.hdr[6], self.hdr[7]]);
                let opcode = u16::from_le_bytes([self.hdr[8], self.hdr[9]]);
                let status = u16::from_le_bytes([self.hdr[10], self.hdr[11]]);
                let stream_id = u64::from_le_bytes(self.hdr[12..20].try_into().unwrap());
                let payload_len = u32::from_le_bytes(self.hdr[20..24].try_into().unwrap());
                if self.hdr[0..4] != DATA_FRAME_MAGIC
                    || version != DATA_PROTO_VERSION
                    || (flags & FLAG_RESPONSE) == 0
                    || payload_len > MAX_DATA_FRAME_LEN
                {
                    self.desynced = true;
                    return;
                }
                let payload_len = payload_len as usize;
                self.body_rem = payload_len;
                self.cap_len = 0;
                // Match BOTH opcode and stream_id so a pipelined Ping (or OpenSession vs
                // CreateOrOpenObject) reusing the same stream_id can never forge an allowed ID.
                self.capture = if opcode == OP_CREATE_OR_OPEN && pending_creates.remove(&stream_id)
                {
                    (status == STATUS_OK && payload_len >= 8).then_some(CaptureKind::Object)
                } else if opcode == OP_OPEN_SESSION && pending_sessions.remove(&stream_id) {
                    (status == STATUS_OK && payload_len >= 8).then_some(CaptureKind::Session)
                } else {
                    None
                };
            }
        }
    }
}

/// Per-connection framing & isolation filter attached when [`crate::DataFile`] is scoped.
pub(crate) struct ConnFilter {
    scope: Arc<ScopeState>,
    tx: TxState,
    /// Validated header/prefix/create bytes waiting to flush to the upstream socket.
    tx_out: VecDeque<u8>,
    /// Stream IDs of forwarded `CreateOrOpenObject` requests awaiting a reply.
    pending_creates: HashSet<u64>,
    /// Stream IDs of forwarded `OpenSession` requests awaiting a reply.
    pending_sessions: HashSet<u64>,
    /// Locally-synthesized error frames waiting for an upstream response frame boundary.
    local_replies: VecDeque<u8>,
    /// True when `write()` paused solely due to `local_replies` backpressure (not upstream socket
    /// `WouldBlock`), so `read()` must restore `POLLOUT` and wake writers once space frees up.
    local_backpressure: bool,
    rx_tracker: RxTracker,
}

impl ConnFilter {
    pub(crate) fn new(scope: Arc<ScopeState>) -> Self {
        Self {
            scope,
            tx: TxState::Header {
                buf: [0u8; FRAME_HEADER_LEN],
                len: 0,
            },
            tx_out: VecDeque::new(),
            pending_creates: HashSet::new(),
            pending_sessions: HashSet::new(),
            local_replies: VecDeque::new(),
            local_backpressure: false,
            rx_tracker: RxTracker::new(),
        }
    }

    pub(crate) fn has_tx_pending(&self) -> bool {
        !self.tx_out.is_empty()
    }

    pub(crate) fn has_local_replies(&self) -> bool {
        !self.local_replies.is_empty()
    }

    pub(crate) fn has_injectable_local_replies(&self) -> bool {
        !self.local_replies.is_empty() && self.rx_tracker.at_frame_boundary()
    }

    /// Returns `true` if `local_replies` backpressure was active and has now cleared while no
    /// upstream `tx_out` bytes remain pending, meaning `POLLOUT` should be restored and notified.
    pub(crate) fn take_cleared_local_backpressure(&mut self) -> bool {
        if self.local_backpressure
            && self.local_replies.len() < MAX_LOCAL_REPLY_BYTES
            && self.tx_out.is_empty()
        {
            self.local_backpressure = false;
            true
        } else {
            false
        }
    }

    /// Flush queued validated bytes to `stream`. Returns `Ok(true)` if `tx_out` is now empty,
    /// `Ok(false)` on `WouldBlock`, or `Err` on a socket error.
    pub(crate) fn flush_tx(&mut self, stream: &mut UnixStream) -> io::Result<bool> {
        while !self.tx_out.is_empty() {
            let (front, _) = self.tx_out.as_slices();
            match stream.write(front) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "upstream socket closed",
                    ));
                }
                Ok(n) => {
                    self.tx_out.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// Observe bytes freshly read from `stream` into the receive buffer.
    pub(crate) fn observe_rx(&mut self, bytes: &[u8]) {
        self.rx_tracker.observe(
            bytes,
            &self.scope,
            &mut self.pending_creates,
            &mut self.pending_sessions,
        );
    }

    /// Copy queued local error replies into `dst` when `rx_tracker` is at a clean frame boundary.
    /// Returns the number of bytes written into `dst`.
    pub(crate) fn drain_local_replies_into(&mut self, dst: &mut [u8]) -> usize {
        if self.local_replies.is_empty() || !self.rx_tracker.at_frame_boundary() || dst.is_empty() {
            return 0;
        }
        let mut written = 0;
        while written < dst.len() && !self.local_replies.is_empty() {
            let (front, _) = self.local_replies.as_slices();
            let n = front.len().min(dst.len() - written);
            dst[written..written + n].copy_from_slice(&front[..n]);
            self.local_replies.drain(..n);
            written += n;
        }
        written
    }

    /// Process guest `write(2)` bytes through the scope filter, forwarding validated bytes to
    /// `stream`. Returns `(bytes_consumed, produced_local_reply)` or `Err(errno)`.
    pub(crate) fn write(
        &mut self,
        stream: &mut UnixStream,
        data: &[u8],
    ) -> Result<(usize, bool), Errno> {
        if data.is_empty() {
            return Ok((0, false));
        }
        if matches!(self.tx, TxState::Poisoned) {
            return Err(Errno::EPIPE);
        }

        let mut consumed = 0usize;
        let mut produced_reply = false;

        while consumed < data.len() {
            if !self.tx_out.is_empty() {
                match self.flush_tx(stream) {
                    Ok(true) => {}
                    Ok(false) => {
                        return if consumed > 0 {
                            Ok((consumed, produced_reply))
                        } else {
                            Err(Errno::EAGAIN)
                        };
                    }
                    Err(e) => {
                        return if consumed > 0 {
                            Ok((consumed, produced_reply))
                        } else {
                            Err(io_errno(&e))
                        };
                    }
                }
            }
            if self.local_replies.len() >= MAX_LOCAL_REPLY_BYTES {
                self.local_backpressure = true;
                return if consumed > 0 {
                    Ok((consumed, produced_reply))
                } else {
                    Err(Errno::EAGAIN)
                };
            }

            let slice = &data[consumed..];
            match &mut self.tx {
                TxState::Poisoned => {
                    return if consumed > 0 {
                        Ok((consumed, produced_reply))
                    } else {
                        Err(Errno::EPIPE)
                    };
                }
                TxState::Header { buf, len } => {
                    let take = slice.len().min(FRAME_HEADER_LEN - *len);
                    buf[*len..*len + take].copy_from_slice(&slice[..take]);
                    *len += take;
                    consumed += take;
                    if *len == FRAME_HEADER_LEN {
                        let hdr = *buf;
                        if self.handle_header(hdr) {
                            produced_reply = true;
                        }
                    }
                }
                TxState::ReadPrefix {
                    hdr,
                    opcode,
                    stream_id,
                    kind,
                    buf,
                    len,
                    total_payload,
                } => {
                    let take = slice.len().min(8 - *len);
                    buf[*len..*len + take].copy_from_slice(&slice[..take]);
                    *len += take;
                    consumed += take;
                    if *len == 8 {
                        let id = u64::from_le_bytes(*buf);
                        let (hdr, opcode, stream_id, kind, prefix, total_payload) =
                            (*hdr, *opcode, *stream_id, *kind, *buf, *total_payload);
                        let rem = total_payload - 8;
                        let allowed = match kind {
                            PrefixKind::Object => self.scope.is_object_allowed(id),
                            PrefixKind::Session => self.scope.is_session_allowed(id),
                        };
                        if allowed {
                            self.tx_out.extend(hdr);
                            self.tx_out.extend(prefix);
                            self.tx = if rem == 0 {
                                TxState::Header {
                                    buf: [0u8; FRAME_HEADER_LEN],
                                    len: 0,
                                }
                            } else {
                                TxState::StreamBody { remaining: rem }
                            };
                        } else {
                            let msg = match kind {
                                PrefixKind::Object => "object not permitted in sandbox scope",
                                PrefixKind::Session => "session not owned by this sandbox",
                            };
                            let reply =
                                make_error_frame(opcode, stream_id, STATUS_UNAUTHORIZED, msg);
                            if rem == 0 {
                                self.local_replies.extend(reply);
                                produced_reply = true;
                                self.tx = TxState::Header {
                                    buf: [0u8; FRAME_HEADER_LEN],
                                    len: 0,
                                };
                            } else {
                                self.tx = TxState::Discard {
                                    remaining: rem,
                                    reply: Some(reply),
                                };
                            }
                        }
                    }
                }
                TxState::BufferCreate {
                    hdr,
                    stream_id,
                    buf,
                    target,
                } => {
                    let take = slice.len().min(*target - buf.len());
                    buf.extend_from_slice(&slice[..take]);
                    consumed += take;
                    if buf.len() == *target {
                        let hdr = *hdr;
                        let stream_id = *stream_id;
                        let payload = std::mem::take(buf);
                        if self.handle_create_or_open(hdr, stream_id, payload) {
                            produced_reply = true;
                        }
                    }
                }
                TxState::StreamBody { remaining } => {
                    let to_send = slice.len().min(*remaining);
                    match stream.write(&slice[..to_send]) {
                        Ok(0) => {
                            return if consumed > 0 {
                                Ok((consumed, produced_reply))
                            } else {
                                Err(Errno::EPIPE)
                            };
                        }
                        Ok(n) => {
                            consumed += n;
                            *remaining -= n;
                            if *remaining == 0 {
                                self.tx = TxState::Header {
                                    buf: [0u8; FRAME_HEADER_LEN],
                                    len: 0,
                                };
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            return if consumed > 0 {
                                Ok((consumed, produced_reply))
                            } else {
                                Err(Errno::EAGAIN)
                            };
                        }
                        Err(e) => {
                            return if consumed > 0 {
                                Ok((consumed, produced_reply))
                            } else {
                                Err(io_errno(&e))
                            };
                        }
                    }
                }
                TxState::Discard { remaining, reply } => {
                    let take = slice.len().min(*remaining);
                    consumed += take;
                    *remaining -= take;
                    if *remaining == 0 {
                        if let Some(frame) = reply.take() {
                            self.local_replies.extend(frame);
                            produced_reply = true;
                        }
                        self.tx = TxState::Header {
                            buf: [0u8; FRAME_HEADER_LEN],
                            len: 0,
                        };
                    }
                }
            }
        }

        // Flush any validated header/create frame queued during this call so small frames hit the
        // socket without waiting for a second write.
        if !self.tx_out.is_empty() {
            let _ = self.flush_tx(stream);
        }

        Ok((consumed, produced_reply))
    }

    fn handle_header(&mut self, hdr: [u8; FRAME_HEADER_LEN]) -> bool {
        let magic = &hdr[0..4];
        let version = u16::from_le_bytes([hdr[4], hdr[5]]);
        let flags = u16::from_le_bytes([hdr[6], hdr[7]]);
        let opcode = u16::from_le_bytes([hdr[8], hdr[9]]);
        let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
        let payload_len = u32::from_le_bytes(hdr[20..24].try_into().unwrap());

        if magic != DATA_FRAME_MAGIC
            || version != DATA_PROTO_VERSION
            || (flags & !KNOWN_FLAGS_MASK) != 0
            || (flags & FLAG_RESPONSE) != 0
            || payload_len > MAX_DATA_FRAME_LEN
        {
            let sid = if magic == DATA_FRAME_MAGIC {
                stream_id
            } else {
                0
            };
            self.local_replies.extend(make_error_frame(
                opcode,
                sid,
                STATUS_INVALID_FRAME,
                "invalid RVDT request header",
            ));
            self.tx = TxState::Poisoned;
            return true;
        }

        let payload_len = payload_len as usize;
        let class = classify_opcode(opcode);
        if class == OpcodeClass::Forbidden {
            return self.reject_frame(
                opcode,
                stream_id,
                payload_len,
                STATUS_UNAUTHORIZED,
                "opcode not permitted in sandbox scope",
            );
        }

        // A FLAG_CANCEL request on an allowed opcode only cancels a stream on this connection;
        // reject non-empty payloads for defense-in-depth.
        if (flags & FLAG_CANCEL) != 0 && opcode != OP_CANCEL_STREAM {
            if payload_len != 0 {
                return self.reject_frame(
                    opcode,
                    stream_id,
                    payload_len,
                    STATUS_INVALID_FRAME,
                    "FLAG_CANCEL request must have empty payload",
                );
            }
            self.tx_out.extend(hdr);
            self.tx = TxState::Header {
                buf: [0u8; FRAME_HEADER_LEN],
                len: 0,
            };
            return false;
        }

        match class {
            OpcodeClass::Passthrough => {
                self.tx_out.extend(hdr);
                self.tx = if payload_len == 0 {
                    TxState::Header {
                        buf: [0u8; FRAME_HEADER_LEN],
                        len: 0,
                    }
                } else {
                    TxState::StreamBody {
                        remaining: payload_len,
                    }
                };
                false
            }
            OpcodeClass::OpenSession => {
                if self.pending_sessions.contains(&stream_id)
                    || self.pending_sessions.len() >= MAX_PENDING_CAPTURES
                {
                    return self.reject_frame(
                        opcode,
                        stream_id,
                        payload_len,
                        STATUS_INVALID_FRAME,
                        "duplicate or too many in-flight OpenSession stream ids",
                    );
                }
                self.pending_sessions.insert(stream_id);
                self.tx_out.extend(hdr);
                self.tx = if payload_len == 0 {
                    TxState::Header {
                        buf: [0u8; FRAME_HEADER_LEN],
                        len: 0,
                    }
                } else {
                    TxState::StreamBody {
                        remaining: payload_len,
                    }
                };
                false
            }
            OpcodeClass::SessionIdPrefix => {
                if payload_len < 8 {
                    return self.reject_frame(
                        opcode,
                        stream_id,
                        payload_len,
                        STATUS_INVALID_FRAME,
                        "truncated session request payload",
                    );
                }
                self.tx = TxState::ReadPrefix {
                    hdr,
                    opcode,
                    stream_id,
                    kind: PrefixKind::Session,
                    buf: [0u8; 8],
                    len: 0,
                    total_payload: payload_len,
                };
                false
            }
            OpcodeClass::ObjectIdPrefix => {
                if payload_len < 8 {
                    return self.reject_frame(
                        opcode,
                        stream_id,
                        payload_len,
                        STATUS_INVALID_FRAME,
                        "truncated object request payload",
                    );
                }
                self.tx = TxState::ReadPrefix {
                    hdr,
                    opcode,
                    stream_id,
                    kind: PrefixKind::Object,
                    buf: [0u8; 8],
                    len: 0,
                    total_payload: payload_len,
                };
                false
            }
            OpcodeClass::CreateOrOpen => {
                if payload_len < MIN_CREATE_PAYLOAD {
                    return self.reject_frame(
                        opcode,
                        stream_id,
                        payload_len,
                        STATUS_INVALID_FRAME,
                        "truncated CreateOrOpenObject payload",
                    );
                }
                if payload_len > MAX_CREATE_PAYLOAD {
                    return self.reject_frame(
                        opcode,
                        stream_id,
                        payload_len,
                        STATUS_INVALID_ARGUMENT,
                        "CreateOrOpenObject payload exceeds sandbox limit",
                    );
                }
                self.tx = TxState::BufferCreate {
                    hdr,
                    stream_id,
                    buf: Vec::with_capacity(payload_len),
                    target: payload_len,
                };
                false
            }
            OpcodeClass::Forbidden => unreachable!("handled above"),
        }
    }

    fn handle_create_or_open(
        &mut self,
        hdr: [u8; FRAME_HEADER_LEN],
        stream_id: u64,
        payload: Vec<u8>,
    ) -> bool {
        self.tx = TxState::Header {
            buf: [0u8; FRAME_HEADER_LEN],
            len: 0,
        };
        let Some((namespace, session_id)) = parse_create_or_open_scope_fields(&payload) else {
            self.local_replies.extend(make_error_frame(
                OP_CREATE_OR_OPEN,
                stream_id,
                STATUS_INVALID_FRAME,
                "malformed CreateOrOpenObject payload",
            ));
            return true;
        };
        if namespace != self.scope.namespace {
            self.local_replies.extend(make_error_frame(
                OP_CREATE_OR_OPEN,
                stream_id,
                STATUS_UNAUTHORIZED,
                "namespace not permitted in sandbox scope",
            ));
            return true;
        }
        if session_id != 0 && !self.scope.is_session_allowed(session_id) {
            self.local_replies.extend(make_error_frame(
                OP_CREATE_OR_OPEN,
                stream_id,
                STATUS_UNAUTHORIZED,
                "session not owned by this sandbox",
            ));
            return true;
        }
        if self.pending_creates.contains(&stream_id)
            || self.pending_creates.len() >= MAX_PENDING_CAPTURES
        {
            self.local_replies.extend(make_error_frame(
                OP_CREATE_OR_OPEN,
                stream_id,
                STATUS_INVALID_FRAME,
                "duplicate or too many in-flight CreateOrOpenObject stream ids",
            ));
            return true;
        }
        self.pending_creates.insert(stream_id);
        self.tx_out.extend(hdr);
        self.tx_out.extend(payload);
        false
    }

    fn reject_frame(
        &mut self,
        opcode: u16,
        stream_id: u64,
        payload_len: usize,
        status: u16,
        msg: &str,
    ) -> bool {
        let frame = make_error_frame(opcode, stream_id, status, msg);
        if payload_len == 0 {
            self.local_replies.extend(frame);
            self.tx = TxState::Header {
                buf: [0u8; FRAME_HEADER_LEN],
                len: 0,
            };
            true
        } else {
            self.tx = TxState::Discard {
                remaining: payload_len,
                reply: Some(frame),
            };
            false
        }
    }
}

/// Extract `(namespace, session_id)` from a `CreateOrOpenObject` (`0x0006`) payload:
/// `kind: u8, namespace: str, name: str, session_id: u64, ...`
fn parse_create_or_open_scope_fields(payload: &[u8]) -> Option<(&str, u64)> {
    let mut off = 0usize;
    // kind: u8
    if payload.is_empty() {
        return None;
    }
    off += 1;
    // namespace: str (u32 len + utf8)
    let ns_len = read_u32(payload, &mut off)? as usize;
    let ns_bytes = read_slice(payload, &mut off, ns_len)?;
    let namespace = std::str::from_utf8(ns_bytes).ok()?;
    // name: str (u32 len + utf8)
    let name_len = read_u32(payload, &mut off)? as usize;
    let _name_bytes = read_slice(payload, &mut off, name_len)?;
    // session_id: u64
    let sid_bytes = read_slice(payload, &mut off, 8)?;
    let session_id = u64::from_le_bytes(sid_bytes.try_into().ok()?);
    Some((namespace, session_id))
}

fn read_u32(buf: &[u8], off: &mut usize) -> Option<u32> {
    let s = read_slice(buf, off, 4)?;
    Some(u32::from_le_bytes(s.try_into().ok()?))
}

fn read_slice<'a>(buf: &'a [u8], off: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = off.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    let slice = &buf[*off..end];
    *off = end;
    Some(slice)
}

/// Encode a standard `RVDT` v1 error response frame (`msg: str` payload).
fn make_error_frame(opcode: u16, stream_id: u64, status: u16, msg: &str) -> Vec<u8> {
    let msg_bytes = msg.as_bytes();
    let payload_len = 4 + msg_bytes.len();
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload_len);
    out.extend_from_slice(&DATA_FRAME_MAGIC);
    out.extend_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    out.extend_from_slice(&(FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&stream_id.to_le_bytes());
    out.extend_from_slice(&(payload_len as u32).to_le_bytes());
    out.extend_from_slice(&(msg_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(msg_bytes);
    out
}

fn io_errno(e: &io::Error) -> Errno {
    e.raw_os_error().map_or(Errno::EIO, Errno)
}

/// Helper used by `State::fill` to read from `stream` and feed `ConnFilter` in one step.
pub(crate) fn read_and_observe(
    stream: &mut UnixStream,
    dst: &mut [u8],
    filter: Option<&mut ConnFilter>,
) -> io::Result<usize> {
    let n = stream.read(dst)?;
    if n > 0
        && let Some(f) = filter
    {
        f.observe_rx(&dst[..n]);
    }
    Ok(n)
}
