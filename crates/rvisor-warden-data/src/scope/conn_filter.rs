//! Per-connection streaming `RVDT` framing and isolation filter for [`super::super::DataFile`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Instant;

use mio::net::UnixStream;
use rvisor_kernel_abi::errno::Errno;
use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_CANCEL, FLAG_GRANT, FLAG_RESPONSE, FRAME_HEADER_LEN,
    KNOWN_FLAGS_MASK, MAX_DATA_FRAME_LEN, OP_CANCEL_STREAM, OP_CREATE_OR_OPEN, OP_LOCK_ACQUIRE,
    OP_LOCK_RELEASE, OP_LOCK_RENEW, OP_OPEN_OBJECT, STATUS_INVALID_ARGUMENT, STATUS_INVALID_FRAME,
    STATUS_OK, STATUS_UNAUTHORIZED,
};

use super::rx::{PendingLockOp, RxTracker};
use super::{
    MAX_CREATE_PAYLOAD, MAX_LOCAL_REPLY_BYTES, MAX_LOCK_PAYLOAD, MAX_PENDING_CAPTURES,
    MIN_CREATE_PAYLOAD, MIN_LOCK_ACQUIRE_PAYLOAD, MIN_LOCK_RELEASE_PAYLOAD, MIN_LOCK_RENEW_PAYLOAD,
    MIN_OPEN_PAYLOAD, OpcodeClass, ScopeState, classify_opcode, make_error_frame,
    parse_create_or_open_scope_fields, parse_lock_request_fields, parse_open_object_scope_fields,
    unix_now_ms,
};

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
    BufferOpen {
        hdr: [u8; FRAME_HEADER_LEN],
        stream_id: u64,
        buf: Vec<u8>,
        target: usize,
    },
    BufferLock {
        hdr: [u8; FRAME_HEADER_LEN],
        opcode: u16,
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

/// Per-connection framing & isolation filter attached when [`super::super::DataFile`] is scoped.
pub(crate) struct ConnFilter {
    scope: Arc<ScopeState>,
    tx: TxState,
    /// Validated header/prefix/create bytes waiting to flush to the upstream socket.
    tx_out: VecDeque<u8>,
    /// Stream IDs of forwarded `CreateOrOpenObject` / `OpenObject` requests awaiting a reply,
    /// mapped to `(expected_opcode, kind)`.
    pending_creates: HashMap<u64, (u16, u8)>,
    /// Stream IDs of forwarded `OpenSession` requests awaiting a reply.
    pending_sessions: HashSet<u64>,
    /// Stream IDs of forwarded `LockAcquire` / `LockRenew` / `LockRelease` requests awaiting a
    /// reply (populated only when `scope.guardian` is `Some`).
    pending_locks: HashMap<u64, PendingLockOp>,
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
            pending_creates: HashMap::new(),
            pending_sessions: HashSet::new(),
            pending_locks: HashMap::new(),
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
        if self.scope.is_guardian_frozen() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "lease guardian frozen",
            ));
        }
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
            &mut self.pending_locks,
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
        if self.scope.is_guardian_frozen() {
            return Err(Errno::EPIPE);
        }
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
                TxState::BufferOpen {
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
                        if self.handle_open_object(hdr, stream_id, payload) {
                            produced_reply = true;
                        }
                    }
                }
                TxState::BufferLock {
                    hdr,
                    opcode,
                    stream_id,
                    buf,
                    target,
                } => {
                    let take = slice.len().min(*target - buf.len());
                    buf.extend_from_slice(&slice[..take]);
                    consumed += take;
                    if buf.len() == *target {
                        let hdr = *hdr;
                        let opcode = *opcode;
                        let stream_id = *stream_id;
                        let payload = std::mem::take(buf);
                        if self.handle_lock_request(hdr, opcode, stream_id, payload) {
                            produced_reply = true;
                        }
                    }
                }
                TxState::StreamBody { remaining } => {
                    if self.scope.is_guardian_frozen() {
                        return if consumed > 0 {
                            Ok((consumed, produced_reply))
                        } else {
                            Err(Errno::EPIPE)
                        };
                    }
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
        let status = u16::from_le_bytes([hdr[10], hdr[11]]);
        let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
        let payload_len = u32::from_le_bytes(hdr[20..24].try_into().unwrap());

        if magic != DATA_FRAME_MAGIC
            || version != DATA_PROTO_VERSION
            || (flags & !KNOWN_FLAGS_MASK) != 0
            || (flags & (FLAG_RESPONSE | FLAG_GRANT)) != 0
            || status != STATUS_OK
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
                if self.scope.has_guardian()
                    && matches!(opcode, OP_LOCK_ACQUIRE | OP_LOCK_RELEASE | OP_LOCK_RENEW)
                {
                    let min_len = match opcode {
                        OP_LOCK_ACQUIRE => MIN_LOCK_ACQUIRE_PAYLOAD,
                        OP_LOCK_RELEASE => MIN_LOCK_RELEASE_PAYLOAD,
                        OP_LOCK_RENEW => MIN_LOCK_RENEW_PAYLOAD,
                        _ => unreachable!(),
                    };
                    if payload_len < min_len {
                        return self.reject_frame(
                            opcode,
                            stream_id,
                            payload_len,
                            STATUS_INVALID_FRAME,
                            "truncated lock request payload",
                        );
                    }
                    if payload_len > MAX_LOCK_PAYLOAD {
                        return self.reject_frame(
                            opcode,
                            stream_id,
                            payload_len,
                            STATUS_INVALID_ARGUMENT,
                            "lock request payload exceeds sandbox limit",
                        );
                    }
                    self.tx = TxState::BufferLock {
                        hdr,
                        opcode,
                        stream_id,
                        buf: Vec::with_capacity(payload_len),
                        target: payload_len,
                    };
                    return false;
                }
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
            OpcodeClass::OpenObject => {
                if payload_len < MIN_OPEN_PAYLOAD {
                    return self.reject_frame(
                        opcode,
                        stream_id,
                        payload_len,
                        STATUS_INVALID_FRAME,
                        "truncated OpenObject payload",
                    );
                }
                if payload_len > MAX_CREATE_PAYLOAD {
                    return self.reject_frame(
                        opcode,
                        stream_id,
                        payload_len,
                        STATUS_INVALID_ARGUMENT,
                        "OpenObject payload exceeds sandbox limit",
                    );
                }
                self.tx = TxState::BufferOpen {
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
        let Some((kind_raw, namespace, session_id)) = parse_create_or_open_scope_fields(&payload)
        else {
            self.local_replies.extend(make_error_frame(
                OP_CREATE_OR_OPEN,
                stream_id,
                STATUS_INVALID_FRAME,
                "malformed CreateOrOpenObject payload",
            ));
            return true;
        };
        if namespace != self.scope.namespace() {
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
        if self.pending_creates.contains_key(&stream_id)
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
        self.pending_creates
            .insert(stream_id, (OP_CREATE_OR_OPEN, kind_raw));
        self.tx_out.extend(hdr);
        self.tx_out.extend(payload);
        false
    }

    fn handle_open_object(
        &mut self,
        hdr: [u8; FRAME_HEADER_LEN],
        stream_id: u64,
        payload: Vec<u8>,
    ) -> bool {
        self.tx = TxState::Header {
            buf: [0u8; FRAME_HEADER_LEN],
            len: 0,
        };
        let Some((namespace, kind_raw)) = parse_open_object_scope_fields(&payload) else {
            self.local_replies.extend(make_error_frame(
                OP_OPEN_OBJECT,
                stream_id,
                STATUS_INVALID_FRAME,
                "malformed OpenObject payload",
            ));
            return true;
        };
        if namespace != self.scope.namespace() {
            self.local_replies.extend(make_error_frame(
                OP_OPEN_OBJECT,
                stream_id,
                STATUS_UNAUTHORIZED,
                "namespace not permitted in sandbox scope",
            ));
            return true;
        }
        if self.pending_creates.contains_key(&stream_id)
            || self.pending_creates.len() >= MAX_PENDING_CAPTURES
        {
            self.local_replies.extend(make_error_frame(
                OP_OPEN_OBJECT,
                stream_id,
                STATUS_INVALID_FRAME,
                "duplicate or too many in-flight OpenObject stream ids",
            ));
            return true;
        }
        self.pending_creates
            .insert(stream_id, (OP_OPEN_OBJECT, kind_raw));
        self.tx_out.extend(hdr);
        self.tx_out.extend(payload);
        false
    }

    fn handle_lock_request(
        &mut self,
        hdr: [u8; FRAME_HEADER_LEN],
        opcode: u16,
        stream_id: u64,
        payload: Vec<u8>,
    ) -> bool {
        self.tx = TxState::Header {
            buf: [0u8; FRAME_HEADER_LEN],
            len: 0,
        };
        if payload.len() < 8 {
            self.local_replies.extend(make_error_frame(
                opcode,
                stream_id,
                STATUS_INVALID_FRAME,
                "truncated lock request payload",
            ));
            return true;
        }
        let object_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
        if !self.scope.is_object_allowed(object_id) {
            self.local_replies.extend(make_error_frame(
                opcode,
                stream_id,
                STATUS_UNAUTHORIZED,
                "object not permitted in sandbox scope",
            ));
            return true;
        }
        let Some(parsed) = parse_lock_request_fields(opcode, &payload) else {
            self.local_replies.extend(make_error_frame(
                opcode,
                stream_id,
                STATUS_INVALID_FRAME,
                "malformed lock request payload",
            ));
            return true;
        };
        if self.pending_locks.contains_key(&stream_id)
            || self.pending_locks.len() >= MAX_PENDING_CAPTURES
        {
            self.local_replies.extend(make_error_frame(
                opcode,
                stream_id,
                STATUS_INVALID_FRAME,
                "duplicate or too many in-flight lock stream ids",
            ));
            return true;
        }
        // CRITICAL SOUNDNESS INVARIANT: capture `send_instant` strictly BEFORE forwarding the
        // request to the host socket so local lease deadlines are anchored conservatively at
        // request-send time, never after an arbitrary network or scheduling delay.
        let send_instant = Instant::now();
        let send_wall_ms = if parsed.ttl_ms == 0 && opcode != OP_LOCK_RELEASE {
            unix_now_ms()
        } else {
            0
        };
        self.pending_locks.insert(
            stream_id,
            PendingLockOp {
                opcode,
                object_id,
                holder_id: parsed.holder_id.to_owned(),
                mode: parsed.mode,
                ttl_ms: parsed.ttl_ms,
                fencing_token: parsed.fencing_token,
                send_instant,
                send_wall_ms,
            },
        );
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
