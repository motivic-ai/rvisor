//! Compact `RVDR` binary framing for worker-local shared-memory data IPC over `rvisor-ring`.
//!
//! Frame layout (little-endian, 20-byte fixed header):
//!
//! | Offset | Size | Field | Notes |
//! |---|---|---|---|
//! | `0` | 4 | `magic` | `*b"RVDR"` |
//! | `4` | 2 | `version` | `MIN_WORKER_DATA_PROTO_VERSION..=WORKER_DATA_PROTO_VERSION` |
//! | `6` | 1 | `msg_kind` | `1` = Request, `2` = Response |
//! | `7` | 1 | `op_code` | Operation identifier |
//! | `8` | 8 | `req_id` | Caller correlation ID |
//! | `16` | 4 | `payload_len` | Byte length of the body immediately following the header |
//! | `20` | `payload_len` | `body` | Op-specific binary payload |
//!
//! Both encoders (`encode_*_into`) and borrowed request decoders (`decode_request_view`) operate
//! directly on caller-owned reusable `Vec<u8>` scratch buffers so steady-state RPCs perform zero
//! per-frame heap allocations on the transport path.

use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_ring::{RingConfig, RingPairConfig};

use crate::error::{StatusCode, WorkerDataError};

/// Binary IPC magic for worker-local data rings (`"RVDR"`).
pub const WORKER_DATA_MAGIC: [u8; 4] = *b"RVDR";

/// Current `RVDR` wire protocol version.
pub const WORKER_DATA_PROTO_VERSION: u16 = 3;

/// Oldest `RVDR` wire protocol version supported.
pub const MIN_WORKER_DATA_PROTO_VERSION: u16 = 3;

/// Fixed byte length of the `RVDR` frame header.
pub const RVDR_HEADER_LEN: usize = 20;

/// Default shared-memory ring data-region capacity for data sessions (1 MiB).
pub const DEFAULT_DATA_RING_CAPACITY: u32 = 1024 * 1024;

/// Default maximum message length per `rvisor-ring` frame (512 KiB).
pub const DEFAULT_DATA_MAX_MSG_LEN: u32 = 512 * 1024;

/// Default adaptive busy-spin iterations on worker-data rings (used as `RingConfig` fallback;
/// accepted sessions apply [`DEFAULT_DATA_SPIN_BUDGET`]).
pub const DEFAULT_DATA_SPIN_ITERS: u32 = 1024;

/// Default time-bounded pre-sleep spin budget on worker-data rings (20 µs, matching the pager
/// client's budget and portable across x86_64/ARM64 `PAUSE`/`YIELD` speeds).
pub const DEFAULT_DATA_SPIN_BUDGET: Duration = Duration::from_micros(20);

/// Hard upper bound on item count in a single batch frame (defends against untrusted peers).
pub const MAX_BATCH_ITEMS: usize = 65_536;

/// Hard upper bound on object/ring/queue name length in bytes.
pub const MAX_NAME_LEN: usize = 4096;

/// Message kind byte for requests.
pub const MSG_KIND_REQUEST: u8 = 1;

/// Message kind byte for responses.
pub const MSG_KIND_RESPONSE: u8 = 2;

// Request opcodes.
pub const OP_HELLO: u8 = 0x01;
pub const OP_PING: u8 = 0x02;
pub const OP_RING_CREATE_OR_OPEN: u8 = 0x10;
pub const OP_RING_APPEND_BATCH: u8 = 0x11;
pub const OP_RING_FETCH: u8 = 0x12;
pub const OP_RING_SEEK: u8 = 0x13;
pub const OP_QUEUE_CREATE_OR_OPEN: u8 = 0x20;
pub const OP_QUEUE_PUT_BATCH: u8 = 0x21;
pub const OP_QUEUE_GET: u8 = 0x22;
pub const OP_QUEUE_ACK: u8 = 0x23;
pub const OP_QUEUE_NACK: u8 = 0x24;
pub const OP_UPSTREAM_RELAY: u8 = 0x30;

// Response opcodes.
pub const OP_HELLO_ACK: u8 = 0x81;
pub const OP_PONG: u8 = 0x82;
pub const OP_RING_OPENED: u8 = 0x83;
pub const OP_RING_APPENDED: u8 = 0x84;
pub const OP_RING_FETCHED: u8 = 0x85;
pub const OP_RING_LAGGED: u8 = 0x86;
pub const OP_RING_SEEKED: u8 = 0x87;
pub const OP_QUEUE_OPENED: u8 = 0x88;
pub const OP_QUEUE_PUT_ACK: u8 = 0x89;
pub const OP_QUEUE_DELIVERIES: u8 = 0x8A;
pub const OP_QUEUE_ACKED: u8 = 0x8B;
pub const OP_QUEUE_NACKED: u8 = 0x8C;
pub const OP_UPSTREAM_RELAY_REPLY: u8 = 0x8D;
pub const OP_ERROR: u8 = 0xFF;

/// Returns `true` if `version` is within the supported `RVDR` window.
pub const fn is_supported_proto_version(version: u16) -> bool {
    version >= MIN_WORKER_DATA_PROTO_VERSION && version <= WORKER_DATA_PROTO_VERSION
}

/// Negotiate the highest mutually supported `RVDR` protocol version.
pub fn negotiate_version(min_version: u16, max_version: u16) -> Result<u16, WorkerDataError> {
    if min_version > max_version {
        return Err(WorkerDataError::Protocol(format!(
            "invalid version range {min_version}..={max_version}"
        )));
    }
    let lo = min_version.max(MIN_WORKER_DATA_PROTO_VERSION);
    let hi = max_version.min(WORKER_DATA_PROTO_VERSION);
    if lo > hi {
        return Err(WorkerDataError::UnsupportedVersion {
            found: max_version,
            min: MIN_WORKER_DATA_PROTO_VERSION,
            max: WORKER_DATA_PROTO_VERSION,
        });
    }
    Ok(hi)
}

/// Default symmetric [`RingPairConfig`] sized for high-throughput batched worker-data IPC.
pub fn default_data_ring_pair_config() -> RingPairConfig {
    let cfg = RingConfig::new(DEFAULT_DATA_RING_CAPACITY, DEFAULT_DATA_MAX_MSG_LEN)
        .expect("default data ring constants are valid")
        .with_spin_iters(DEFAULT_DATA_SPIN_ITERS);
    RingPairConfig::symmetric(cfg)
}

/// Target position for a [`RingSeek`](DataRequest::RingSeek) operation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SeekTarget {
    /// Seek to an exact sequence number (returns `RingLagged` if behind `earliest_seq`).
    Exact(u64),
    /// Seek to the oldest retained sequence number (`earliest_seq`).
    Earliest,
    /// Seek to the current tail (`tail_seq`, reading only future appends).
    Tail,
}

/// One entry read from a bounded local ring.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingEntry {
    pub seq: u64,
    pub payload: Vec<u8>,
}

/// One claimed delivery returned from a competing multi-reader queue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueDelivery {
    pub delivery_id: u64,
    pub seq: u64,
    pub attempts: u32,
    pub payload: Vec<u8>,
}

/// Parsed 20-byte `RVDR` frame header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u16,
    pub msg_kind: u8,
    pub op_code: u8,
    pub req_id: u64,
    pub payload_len: u32,
}

/// Zero-copy iterator over length-prefixed byte slices (`[len: u32 LE][bytes...]`) inside a frame.
#[derive(Clone, Copy, Debug)]
pub struct BatchSliceIter<'a> {
    bytes: &'a [u8],
    offset: usize,
    remaining: usize,
}

impl<'a> BatchSliceIter<'a> {
    /// Validate that `count` length-prefixed items exactly span `bytes` without truncation or
    /// trailing garbage, returning a zero-copy iterator.
    pub fn parse_exact(bytes: &'a [u8], count: usize) -> Result<Self, WorkerDataError> {
        if count > MAX_BATCH_ITEMS {
            return Err(WorkerDataError::Protocol(format!(
                "batch count {count} exceeds maximum {MAX_BATCH_ITEMS}"
            )));
        }
        let mut off = 0usize;
        for _ in 0..count {
            let end_len = off
                .checked_add(4)
                .ok_or_else(|| WorkerDataError::Protocol("batch length offset overflow".into()))?;
            if end_len > bytes.len() {
                return Err(WorkerDataError::Protocol(
                    "truncated batch item length".into(),
                ));
            }
            let item_len =
                u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
                    as usize;
            let next = end_len
                .checked_add(item_len)
                .ok_or_else(|| WorkerDataError::Protocol("batch item offset overflow".into()))?;
            if next > bytes.len() {
                return Err(WorkerDataError::Protocol(
                    "truncated batch item payload".into(),
                ));
            }
            off = next;
        }
        if off != bytes.len() {
            return Err(WorkerDataError::Protocol(
                "trailing bytes after batch items".into(),
            ));
        }
        Ok(Self {
            bytes,
            offset: 0,
            remaining: count,
        })
    }

    /// Number of items remaining in this batch.
    pub const fn len(&self) -> usize {
        self.remaining
    }

    /// Returns `true` when zero items remain.
    pub const fn is_empty(&self) -> bool {
        self.remaining == 0
    }
}

impl<'a> Iterator for BatchSliceIter<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let item_len = u32::from_le_bytes([
            self.bytes[self.offset],
            self.bytes[self.offset + 1],
            self.bytes[self.offset + 2],
            self.bytes[self.offset + 3],
        ]) as usize;
        let start = self.offset + 4;
        let end = start + item_len;
        self.offset = end;
        self.remaining -= 1;
        Some(&self.bytes[start..end])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for BatchSliceIter<'_> {}

/// Zero-copy borrowed view of an incoming `RVDR` request decoded directly out of `rx_buf`.
#[derive(Debug)]
pub enum RequestView<'a> {
    Hello {
        min_version: u16,
        max_version: u16,
        job_id: JobId,
    },
    Ping,
    RingCreateOrOpen {
        name: &'a str,
        capacity: u32,
    },
    RingAppendBatch {
        ring_id: u64,
        items: BatchSliceIter<'a>,
    },
    RingFetch {
        ring_id: u64,
        reader_id: u64,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
    },
    RingSeek {
        ring_id: u64,
        reader_id: u64,
        target: SeekTarget,
    },
    QueueCreateOrOpen {
        name: &'a str,
        capacity: u32,
        default_visibility_ms: u64,
    },
    QueuePutBatch {
        queue_id: u64,
        items: BatchSliceIter<'a>,
    },
    QueueGet {
        queue_id: u64,
        consumer_id: u64,
        max_items: u32,
        visibility_timeout_ms: u64,
    },
    QueueAck {
        queue_id: u64,
        delivery_ids_raw: &'a [u8],
        count: usize,
    },
    QueueNack {
        queue_id: u64,
        delivery_ids_raw: &'a [u8],
        count: usize,
    },
    UpstreamRelay {
        object_id: u64,
        payload: &'a [u8],
    },
}

/// Decoded borrowed request frame (`header` + `request`).
#[derive(Debug)]
pub struct RequestFrameView<'a> {
    pub header: FrameHeader,
    pub request: RequestView<'a>,
}

/// Owned `RVDR` response enum (for ergonomic inspection and tests).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DataResponse {
    HelloAck {
        negotiated_version: u16,
        worker_max_msg_len: u32,
    },
    Pong,
    RingOpened {
        ring_id: u64,
        earliest_seq: u64,
        tail_seq: u64,
        capacity: u32,
    },
    RingAppended {
        first_seq: u64,
        last_seq: u64,
        tail_seq: u64,
    },
    RingFetched {
        start_seq: u64,
        next_seq: u64,
        tail_seq: u64,
        items: Vec<RingEntry>,
    },
    RingLagged {
        requested_seq: u64,
        earliest_seq: u64,
        tail_seq: u64,
    },
    RingSeeked {
        cursor: u64,
        earliest_seq: u64,
        tail_seq: u64,
    },
    QueueOpened {
        queue_id: u64,
        depth: u32,
    },
    QueuePutAck {
        first_seq: u64,
        count: u32,
        depth: u32,
    },
    QueueDeliveries {
        items: Vec<QueueDelivery>,
    },
    QueueAcked {
        count: u32,
    },
    QueueNacked {
        count: u32,
    },
    UpstreamRelayReply {
        payload: Vec<u8>,
    },
    Error {
        code: u16,
        message: String,
    },
}

/// Bounds-checked binary cursor over a byte slice.
pub struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    #[inline]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    #[inline]
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    #[inline]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], WorkerDataError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| WorkerDataError::Protocol("wire offset overflow".into()))?;
        if end > self.buf.len() {
            return Err(WorkerDataError::Protocol(format!(
                "truncated RVDR frame: need {n} bytes, only {} remaining",
                self.remaining()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    pub fn get_u8(&mut self) -> Result<u8, WorkerDataError> {
        Ok(self.take(1)?[0])
    }

    #[inline]
    pub fn get_u16(&mut self) -> Result<u16, WorkerDataError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    pub fn get_u32(&mut self) -> Result<u32, WorkerDataError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    pub fn get_u64(&mut self) -> Result<u64, WorkerDataError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    pub fn get_job_id(&mut self) -> Result<JobId, WorkerDataError> {
        let b = self.take(JobId::WIRE_LEN)?;
        Ok(JobId::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9],
        ]))
    }

    #[inline]
    pub fn get_str(&mut self, max_len: usize) -> Result<&'a str, WorkerDataError> {
        let len = self.get_u32()? as usize;
        if len > max_len {
            return Err(WorkerDataError::Protocol(format!(
                "string length {len} exceeds maximum {max_len}"
            )));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map_err(|_| WorkerDataError::Protocol("invalid UTF-8 in RVDR string".into()))
    }

    #[inline]
    pub fn get_bytes(&mut self) -> Result<&'a [u8], WorkerDataError> {
        let len = self.get_u32()? as usize;
        self.take(len)
    }

    #[inline]
    pub fn expect_eof(&self) -> Result<(), WorkerDataError> {
        if self.pos != self.buf.len() {
            return Err(WorkerDataError::Protocol(format!(
                "unexpected {} trailing bytes in RVDR frame",
                self.remaining()
            )));
        }
        Ok(())
    }
}

/// Begin encoding an `RVDR` frame directly into a reusable `out` buffer, clearing `out` first.
#[inline]
pub fn begin_frame(out: &mut Vec<u8>, version: u16, msg_kind: u8, op_code: u8, req_id: u64) {
    out.clear();
    out.extend_from_slice(&WORKER_DATA_MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.push(msg_kind);
    out.push(op_code);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
}

/// Finalize the `payload_len` field of an `RVDR` frame started with [`begin_frame`].
#[inline]
pub fn finish_frame(out: &mut [u8]) -> Result<(), WorkerDataError> {
    if out.len() < RVDR_HEADER_LEN {
        return Err(WorkerDataError::Protocol(
            "cannot finish RVDR frame shorter than header".into(),
        ));
    }
    let body_len = out.len() - RVDR_HEADER_LEN;
    let body_len_u32 = u32::try_from(body_len)
        .map_err(|_| WorkerDataError::Protocol("RVDR frame payload exceeds u32::MAX".into()))?;
    out[16..20].copy_from_slice(&body_len_u32.to_le_bytes());
    Ok(())
}

/// Decode and validate the 20-byte `RVDR` frame header and return `(header, body_slice)`.
pub fn decode_frame_header(frame: &[u8]) -> Result<(FrameHeader, &[u8]), WorkerDataError> {
    if frame.len() < RVDR_HEADER_LEN {
        return Err(WorkerDataError::Protocol(format!(
            "RVDR frame too short: {} < {RVDR_HEADER_LEN}",
            frame.len()
        )));
    }
    if frame[0..4] != WORKER_DATA_MAGIC {
        return Err(WorkerDataError::Protocol("invalid RVDR frame magic".into()));
    }
    let version = u16::from_le_bytes([frame[4], frame[5]]);
    let msg_kind = frame[6];
    let op_code = frame[7];
    let req_id = u64::from_le_bytes([
        frame[8], frame[9], frame[10], frame[11], frame[12], frame[13], frame[14], frame[15],
    ]);
    let payload_len = u32::from_le_bytes([frame[16], frame[17], frame[18], frame[19]]);
    let expected_total = RVDR_HEADER_LEN
        .checked_add(payload_len as usize)
        .ok_or_else(|| WorkerDataError::Protocol("RVDR payload length overflow".into()))?;
    if frame.len() != expected_total {
        return Err(WorkerDataError::Protocol(format!(
            "RVDR frame length mismatch: got {}, header declares {expected_total}",
            frame.len()
        )));
    }
    Ok((
        FrameHeader {
            version,
            msg_kind,
            op_code,
            req_id,
            payload_len,
        },
        &frame[RVDR_HEADER_LEN..],
    ))
}

/// Decode an incoming `RVDR` request frame into a zero-copy [`RequestFrameView`].
pub fn decode_request_view(frame: &[u8]) -> Result<RequestFrameView<'_>, WorkerDataError> {
    let (header, body) = decode_frame_header(frame)?;
    if header.msg_kind != MSG_KIND_REQUEST {
        return Err(WorkerDataError::Protocol(format!(
            "expected RVDR request kind ({MSG_KIND_REQUEST}), got {}",
            header.msg_kind
        )));
    }
    if header.op_code != OP_HELLO && !is_supported_proto_version(header.version) {
        return Err(WorkerDataError::UnsupportedVersion {
            found: header.version,
            min: MIN_WORKER_DATA_PROTO_VERSION,
            max: WORKER_DATA_PROTO_VERSION,
        });
    }

    let mut r = WireReader::new(body);
    let request = match header.op_code {
        OP_HELLO => {
            let min_version = r.get_u16()?;
            let max_version = r.get_u16()?;
            // Reject unsupported version ranges before decoding the v2 10-byte JobId so an older
            // v1 peer (12-byte Hello body) gets UnsupportedVersion rather than a truncation error.
            let _ = negotiate_version(min_version, max_version)?;
            let job_id = r.get_job_id()?;
            r.expect_eof()?;
            if job_id.is_zero() {
                return Err(WorkerDataError::InvalidRequest(
                    "Hello job_id must not be zero".into(),
                ));
            }
            RequestView::Hello {
                min_version,
                max_version,
                job_id,
            }
        }
        OP_PING => {
            r.expect_eof()?;
            RequestView::Ping
        }
        OP_RING_CREATE_OR_OPEN => {
            let capacity = r.get_u32()?;
            let name = r.get_str(MAX_NAME_LEN)?;
            r.expect_eof()?;
            RequestView::RingCreateOrOpen { name, capacity }
        }
        OP_RING_APPEND_BATCH => {
            let ring_id = r.get_u64()?;
            let count = r.get_u32()? as usize;
            let items = BatchSliceIter::parse_exact(r.rest(), count)?;
            RequestView::RingAppendBatch { ring_id, items }
        }
        OP_RING_FETCH => {
            let ring_id = r.get_u64()?;
            let reader_id = r.get_u64()?;
            let from_seq = r.get_u64()?;
            let max_items = r.get_u32()?;
            let max_bytes = r.get_u32()?;
            r.expect_eof()?;
            RequestView::RingFetch {
                ring_id,
                reader_id,
                from_seq,
                max_items,
                max_bytes,
            }
        }
        OP_RING_SEEK => {
            let ring_id = r.get_u64()?;
            let reader_id = r.get_u64()?;
            let mode = r.get_u8()?;
            let target = match mode {
                0 => SeekTarget::Exact(r.get_u64()?),
                1 => SeekTarget::Earliest,
                2 => SeekTarget::Tail,
                other => {
                    return Err(WorkerDataError::Protocol(format!(
                        "unknown RingSeek mode {other}"
                    )));
                }
            };
            r.expect_eof()?;
            RequestView::RingSeek {
                ring_id,
                reader_id,
                target,
            }
        }
        OP_QUEUE_CREATE_OR_OPEN => {
            let capacity = r.get_u32()?;
            let default_visibility_ms = r.get_u64()?;
            let name = r.get_str(MAX_NAME_LEN)?;
            r.expect_eof()?;
            RequestView::QueueCreateOrOpen {
                name,
                capacity,
                default_visibility_ms,
            }
        }
        OP_QUEUE_PUT_BATCH => {
            let queue_id = r.get_u64()?;
            let count = r.get_u32()? as usize;
            let items = BatchSliceIter::parse_exact(r.rest(), count)?;
            RequestView::QueuePutBatch { queue_id, items }
        }
        OP_QUEUE_GET => {
            let queue_id = r.get_u64()?;
            let consumer_id = r.get_u64()?;
            let max_items = r.get_u32()?;
            let visibility_timeout_ms = r.get_u64()?;
            r.expect_eof()?;
            RequestView::QueueGet {
                queue_id,
                consumer_id,
                max_items,
                visibility_timeout_ms,
            }
        }
        OP_QUEUE_ACK => {
            let queue_id = r.get_u64()?;
            let count = r.get_u32()? as usize;
            if count > MAX_BATCH_ITEMS {
                return Err(WorkerDataError::Protocol(format!(
                    "QueueAck count {count} exceeds maximum {MAX_BATCH_ITEMS}"
                )));
            }
            let needed = count
                .checked_mul(8)
                .ok_or_else(|| WorkerDataError::Protocol("QueueAck byte length overflow".into()))?;
            let delivery_ids_raw = r.take(needed)?;
            r.expect_eof()?;
            RequestView::QueueAck {
                queue_id,
                delivery_ids_raw,
                count,
            }
        }
        OP_QUEUE_NACK => {
            let queue_id = r.get_u64()?;
            let count = r.get_u32()? as usize;
            if count > MAX_BATCH_ITEMS {
                return Err(WorkerDataError::Protocol(format!(
                    "QueueNack count {count} exceeds maximum {MAX_BATCH_ITEMS}"
                )));
            }
            let needed = count.checked_mul(8).ok_or_else(|| {
                WorkerDataError::Protocol("QueueNack byte length overflow".into())
            })?;
            let delivery_ids_raw = r.take(needed)?;
            r.expect_eof()?;
            RequestView::QueueNack {
                queue_id,
                delivery_ids_raw,
                count,
            }
        }
        OP_UPSTREAM_RELAY => {
            let object_id = r.get_u64()?;
            let payload = r.get_bytes()?;
            r.expect_eof()?;
            RequestView::UpstreamRelay { object_id, payload }
        }
        other => {
            return Err(WorkerDataError::Protocol(format!(
                "unknown RVDR request opcode 0x{other:02x}"
            )));
        }
    };

    Ok(RequestFrameView { header, request })
}

/// Encode `HelloAck` into `out`.
pub fn encode_hello_ack_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    negotiated_version: u16,
    worker_max_msg_len: u32,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_HELLO_ACK, req_id);
    out.extend_from_slice(&negotiated_version.to_le_bytes());
    out.extend_from_slice(&worker_max_msg_len.to_le_bytes());
    finish_frame(out)
}

/// Encode `Pong` into `out`.
pub fn encode_pong_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_PONG, req_id);
    finish_frame(out)
}

/// Encode `RingOpened` into `out`.
pub fn encode_ring_opened_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    ring_id: u64,
    earliest_seq: u64,
    tail_seq: u64,
    capacity: u32,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_RING_OPENED, req_id);
    out.extend_from_slice(&ring_id.to_le_bytes());
    out.extend_from_slice(&earliest_seq.to_le_bytes());
    out.extend_from_slice(&tail_seq.to_le_bytes());
    out.extend_from_slice(&capacity.to_le_bytes());
    finish_frame(out)
}

/// Encode `RingAppended` into `out`.
pub fn encode_ring_appended_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    first_seq: u64,
    last_seq: u64,
    tail_seq: u64,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_RING_APPENDED, req_id);
    out.extend_from_slice(&first_seq.to_le_bytes());
    out.extend_from_slice(&last_seq.to_le_bytes());
    out.extend_from_slice(&tail_seq.to_le_bytes());
    finish_frame(out)
}

/// Encode `RingLagged` into `out`.
pub fn encode_ring_lagged_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    requested_seq: u64,
    earliest_seq: u64,
    tail_seq: u64,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_RING_LAGGED, req_id);
    out.extend_from_slice(&requested_seq.to_le_bytes());
    out.extend_from_slice(&earliest_seq.to_le_bytes());
    out.extend_from_slice(&tail_seq.to_le_bytes());
    finish_frame(out)
}

/// Encode `RingSeeked` into `out`.
pub fn encode_ring_seeked_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    cursor: u64,
    earliest_seq: u64,
    tail_seq: u64,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_RING_SEEKED, req_id);
    out.extend_from_slice(&cursor.to_le_bytes());
    out.extend_from_slice(&earliest_seq.to_le_bytes());
    out.extend_from_slice(&tail_seq.to_le_bytes());
    finish_frame(out)
}

/// Encode `QueueOpened` into `out`.
pub fn encode_queue_opened_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    queue_id: u64,
    depth: u32,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_QUEUE_OPENED, req_id);
    out.extend_from_slice(&queue_id.to_le_bytes());
    out.extend_from_slice(&depth.to_le_bytes());
    finish_frame(out)
}

/// Encode `QueuePutAck` into `out`.
pub fn encode_queue_put_ack_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    first_seq: u64,
    count: u32,
    depth: u32,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_QUEUE_PUT_ACK, req_id);
    out.extend_from_slice(&first_seq.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&depth.to_le_bytes());
    finish_frame(out)
}

/// Encode `QueueDeliveries` into `out`.
pub fn encode_queue_deliveries_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    items: &[QueueDelivery],
) -> Result<(), WorkerDataError> {
    if items.len() > MAX_BATCH_ITEMS {
        return Err(WorkerDataError::Protocol(format!(
            "QueueDeliveries count {} exceeds maximum {MAX_BATCH_ITEMS}",
            items.len()
        )));
    }
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_QUEUE_DELIVERIES, req_id);
    let count = u32::try_from(items.len())
        .map_err(|_| WorkerDataError::Protocol("delivery count overflow".into()))?;
    out.extend_from_slice(&count.to_le_bytes());
    for item in items {
        out.extend_from_slice(&item.delivery_id.to_le_bytes());
        out.extend_from_slice(&item.seq.to_le_bytes());
        out.extend_from_slice(&item.attempts.to_le_bytes());
        let len = u32::try_from(item.payload.len())
            .map_err(|_| WorkerDataError::Protocol("delivery payload overflow".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&item.payload);
    }
    finish_frame(out)
}

/// Encode `QueueAcked` into `out`.
pub fn encode_queue_acked_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    count: u32,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_QUEUE_ACKED, req_id);
    out.extend_from_slice(&count.to_le_bytes());
    finish_frame(out)
}

/// Encode `QueueNacked` into `out`.
pub fn encode_queue_nacked_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    count: u32,
) -> Result<(), WorkerDataError> {
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_QUEUE_NACKED, req_id);
    out.extend_from_slice(&count.to_le_bytes());
    finish_frame(out)
}

/// Encode `UpstreamRelayReply` into `out`.
pub fn encode_upstream_reply_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    payload: &[u8],
) -> Result<(), WorkerDataError> {
    begin_frame(
        out,
        version,
        MSG_KIND_RESPONSE,
        OP_UPSTREAM_RELAY_REPLY,
        req_id,
    );
    let len = u32::try_from(payload.len())
        .map_err(|_| WorkerDataError::Protocol("upstream reply length overflow".into()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    finish_frame(out)
}

/// Truncate `s` to at most `max_bytes` while staying on a valid UTF-8 character boundary.
#[inline]
pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Encode `Error` into `out`, truncating `message` to [`MAX_NAME_LEN`] on a valid UTF-8 boundary
/// so error replies always decode within wire string bounds.
pub fn encode_error_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    code: StatusCode,
    message: &str,
) -> Result<(), WorkerDataError> {
    let capped = truncate_utf8(message, MAX_NAME_LEN);
    begin_frame(out, version, MSG_KIND_RESPONSE, OP_ERROR, req_id);
    out.extend_from_slice(&(code as u16).to_le_bytes());
    let len = u32::try_from(capped.len())
        .map_err(|_| WorkerDataError::Protocol("error message length overflow".into()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(capped.as_bytes());
    finish_frame(out)
}

/// Decode an `RVDR` response frame into an owned [`DataResponse`].
pub fn decode_response(frame: &[u8]) -> Result<(FrameHeader, DataResponse), WorkerDataError> {
    let (header, body) = decode_frame_header(frame)?;
    if header.msg_kind != MSG_KIND_RESPONSE {
        return Err(WorkerDataError::Protocol(format!(
            "expected RVDR response kind ({MSG_KIND_RESPONSE}), got {}",
            header.msg_kind
        )));
    }
    if !is_supported_proto_version(header.version) {
        return Err(WorkerDataError::UnsupportedVersion {
            found: header.version,
            min: MIN_WORKER_DATA_PROTO_VERSION,
            max: WORKER_DATA_PROTO_VERSION,
        });
    }
    let mut r = WireReader::new(body);
    let resp = match header.op_code {
        OP_HELLO_ACK => {
            let negotiated_version = r.get_u16()?;
            let worker_max_msg_len = r.get_u32()?;
            r.expect_eof()?;
            DataResponse::HelloAck {
                negotiated_version,
                worker_max_msg_len,
            }
        }
        OP_PONG => {
            r.expect_eof()?;
            DataResponse::Pong
        }
        OP_RING_OPENED => {
            let ring_id = r.get_u64()?;
            let earliest_seq = r.get_u64()?;
            let tail_seq = r.get_u64()?;
            let capacity = r.get_u32()?;
            r.expect_eof()?;
            DataResponse::RingOpened {
                ring_id,
                earliest_seq,
                tail_seq,
                capacity,
            }
        }
        OP_RING_APPENDED => {
            let first_seq = r.get_u64()?;
            let last_seq = r.get_u64()?;
            let tail_seq = r.get_u64()?;
            r.expect_eof()?;
            DataResponse::RingAppended {
                first_seq,
                last_seq,
                tail_seq,
            }
        }
        OP_RING_FETCHED => {
            let start_seq = r.get_u64()?;
            let next_seq = r.get_u64()?;
            let tail_seq = r.get_u64()?;
            let count = r.get_u32()? as usize;
            let iter = BatchSliceIter::parse_exact(r.rest(), count)?;
            let mut items = Vec::with_capacity(count);
            for (idx, payload) in iter.enumerate() {
                items.push(RingEntry {
                    seq: start_seq.saturating_add(idx as u64),
                    payload: payload.to_vec(),
                });
            }
            DataResponse::RingFetched {
                start_seq,
                next_seq,
                tail_seq,
                items,
            }
        }
        OP_RING_LAGGED => {
            let requested_seq = r.get_u64()?;
            let earliest_seq = r.get_u64()?;
            let tail_seq = r.get_u64()?;
            r.expect_eof()?;
            DataResponse::RingLagged {
                requested_seq,
                earliest_seq,
                tail_seq,
            }
        }
        OP_RING_SEEKED => {
            let cursor = r.get_u64()?;
            let earliest_seq = r.get_u64()?;
            let tail_seq = r.get_u64()?;
            r.expect_eof()?;
            DataResponse::RingSeeked {
                cursor,
                earliest_seq,
                tail_seq,
            }
        }
        OP_QUEUE_OPENED => {
            let queue_id = r.get_u64()?;
            let depth = r.get_u32()?;
            r.expect_eof()?;
            DataResponse::QueueOpened { queue_id, depth }
        }
        OP_QUEUE_PUT_ACK => {
            let first_seq = r.get_u64()?;
            let count = r.get_u32()?;
            let depth = r.get_u32()?;
            r.expect_eof()?;
            DataResponse::QueuePutAck {
                first_seq,
                count,
                depth,
            }
        }
        OP_QUEUE_DELIVERIES => {
            let count = r.get_u32()? as usize;
            if count > MAX_BATCH_ITEMS {
                return Err(WorkerDataError::Protocol(format!(
                    "QueueDeliveries count {count} exceeds maximum {MAX_BATCH_ITEMS}"
                )));
            }
            let min_bytes = count.checked_mul(24).ok_or_else(|| {
                WorkerDataError::Protocol("QueueDeliveries byte length overflow".into())
            })?;
            if r.remaining() < min_bytes {
                return Err(WorkerDataError::Protocol(format!(
                    "truncated QueueDeliveries frame: count={count} requires at least {min_bytes} bytes, only {} remaining",
                    r.remaining()
                )));
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                let delivery_id = r.get_u64()?;
                let seq = r.get_u64()?;
                let attempts = r.get_u32()?;
                let payload = r.get_bytes()?.to_vec();
                items.push(QueueDelivery {
                    delivery_id,
                    seq,
                    attempts,
                    payload,
                });
            }
            r.expect_eof()?;
            DataResponse::QueueDeliveries { items }
        }
        OP_QUEUE_ACKED => {
            let count = r.get_u32()?;
            r.expect_eof()?;
            DataResponse::QueueAcked { count }
        }
        OP_QUEUE_NACKED => {
            let count = r.get_u32()?;
            r.expect_eof()?;
            DataResponse::QueueNacked { count }
        }
        OP_UPSTREAM_RELAY_REPLY => {
            let payload = r.get_bytes()?.to_vec();
            r.expect_eof()?;
            DataResponse::UpstreamRelayReply { payload }
        }
        OP_ERROR => {
            let code = r.get_u16()?;
            let message = r.get_str(MAX_NAME_LEN)?.to_owned();
            r.expect_eof()?;
            DataResponse::Error { code, message }
        }
        other => {
            return Err(WorkerDataError::Protocol(format!(
                "unknown RVDR response opcode 0x{other:02x}"
            )));
        }
    };
    Ok((header, resp))
}
