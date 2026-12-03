//! Client-side `RVDR` binary codec for communicating with `rvisor-worker-data` over
//! `rvisor_ring::RingPair`.
//!
//! All encoders write directly into a reusable caller-owned `Vec<u8>` buffer (`tx_buf`) and all
//! response decoders read directly from a reusable `rx_buf`, eliminating per-RPC buffer
//! allocations on the shared-memory hot path.

use std::time::Duration;

use rvisor_protocol::JobId;

use super::error::WardenDataError;

/// Binary IPC magic for worker-local data rings (`"RVDR"`).
pub const WORKER_DATA_MAGIC: [u8; 4] = *b"RVDR";

/// Current `RVDR` wire protocol version.
pub const WORKER_DATA_PROTO_VERSION: u16 = 3;

/// Oldest `RVDR` wire protocol version supported.
pub const MIN_WORKER_DATA_PROTO_VERSION: u16 = 3;

/// Fixed byte length of the `RVDR` frame header.
pub const RVDR_HEADER_LEN: usize = 20;

/// Default adaptive busy-spin count on warden-side attached rings (legacy count fallback;
/// Unix-connected clients apply [`DEFAULT_WARDEN_SPIN_BUDGET`]).
pub const DEFAULT_WARDEN_SPIN_ITERS: u32 = 1024;

/// Default time-bounded pre-sleep spin budget on warden-side attached rings (20 µs, matching the
/// worker relay and pager client, portable across x86_64/ARM64 `PAUSE`/`YIELD` speeds).
pub const DEFAULT_WARDEN_SPIN_BUDGET: Duration = Duration::from_micros(20);

/// Hard cap on item count in a single decoded batch (guards against malicious peers).
pub const MAX_BATCH_ITEMS: usize = 65_536;

/// Hard cap on object name length in bytes.
pub const MAX_NAME_LEN: usize = 4096;

pub const MSG_KIND_REQUEST: u8 = 1;
pub const MSG_KIND_RESPONSE: u8 = 2;

// Wire `StatusCode` values (must stay identical with `rvisor-worker-data::error::StatusCode`).
pub const STATUS_INVALID_REQUEST: u16 = 1;
pub const STATUS_NOT_FOUND: u16 = 2;
pub const STATUS_QUEUE_FULL: u16 = 3;
pub const STATUS_DELIVERY_NOT_FOUND: u16 = 4;
pub const STATUS_UNSUPPORTED_VERSION: u16 = 5;
pub const STATUS_PROTOCOL: u16 = 6;
pub const STATUS_UNAUTHORIZED: u16 = 7;
pub const STATUS_UPSTREAM_UNAVAILABLE: u16 = 8;
pub const STATUS_MESSAGE_TOO_LARGE: u16 = 9;
pub const STATUS_INTERNAL: u16 = 10;
pub const STATUS_OUTCOME_UNKNOWN: u16 = 11;

/// Convert a [`Duration`] to milliseconds, rounding any non-zero sub-millisecond remainder UP so
/// non-zero durations (`> 0`) never silently truncate to `0 ms`.
#[inline]
pub(crate) fn duration_to_ms_ceil(d: Duration) -> u64 {
    if d.is_zero() {
        return 0;
    }
    let ms = d.as_millis();
    let ceil_ms = if !d.subsec_nanos().is_multiple_of(1_000_000) {
        ms.saturating_add(1)
    } else {
        ms
    };
    u64::try_from(ceil_ms).unwrap_or(u64::MAX).max(1)
}

// Request opcodes (must stay byte-for-byte identical with `rvisor-worker-data::proto`).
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

/// Target position for a Ring `seek` call.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SeekTarget {
    /// Seek to an exact sequence number (returns `RingLagged` if behind `earliest_seq`).
    Exact(u64),
    /// Seek to `earliest_seq`.
    Earliest,
    /// Seek to `tail_seq`.
    Tail,
}

/// One entry returned from a bounded Ring.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingEntry {
    pub seq: u64,
    pub payload: Vec<u8>,
}

/// One claimed delivery returned from a Queue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueDelivery {
    pub delivery_id: u64,
    pub seq: u64,
    pub attempts: u32,
    pub payload: Vec<u8>,
}

/// Decoded 20-byte `RVDR` frame header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u16,
    pub msg_kind: u8,
    pub op_code: u8,
    pub req_id: u64,
    pub payload_len: u32,
}

/// Zero-copy validated iterator over length-prefixed byte slices (`[len: u32 LE][bytes...]`).
#[derive(Clone, Copy, Debug)]
pub struct BatchSliceIter<'a> {
    bytes: &'a [u8],
    offset: usize,
    remaining: usize,
}

impl<'a> BatchSliceIter<'a> {
    /// Validate that `count` length-prefixed items exactly span `bytes` without truncation or
    /// trailing garbage, returning a zero-copy iterator.
    pub fn parse_exact(bytes: &'a [u8], count: usize) -> Result<Self, WardenDataError> {
        if count > MAX_BATCH_ITEMS {
            return Err(WardenDataError::Protocol(format!(
                "batch count {count} exceeds maximum {MAX_BATCH_ITEMS}"
            )));
        }
        let mut off = 0usize;
        for _ in 0..count {
            let end_len = off
                .checked_add(4)
                .ok_or_else(|| WardenDataError::Protocol("batch length offset overflow".into()))?;
            if end_len > bytes.len() {
                return Err(WardenDataError::Protocol(
                    "truncated batch item length".into(),
                ));
            }
            let item_len =
                u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
                    as usize;
            let next = end_len
                .checked_add(item_len)
                .ok_or_else(|| WardenDataError::Protocol("batch item offset overflow".into()))?;
            if next > bytes.len() {
                return Err(WardenDataError::Protocol(
                    "truncated batch item payload".into(),
                ));
            }
            off = next;
        }
        if off != bytes.len() {
            return Err(WardenDataError::Protocol(
                "trailing bytes after batch items".into(),
            ));
        }
        Ok(Self {
            bytes,
            offset: 0,
            remaining: count,
        })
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

/// Bounds-checked little-endian binary reader.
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
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], WardenDataError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| WardenDataError::Protocol("wire offset overflow".into()))?;
        if end > self.buf.len() {
            return Err(WardenDataError::Protocol(format!(
                "truncated RVDR frame: need {n} bytes, only {} remaining",
                self.remaining()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    pub fn get_u8(&mut self) -> Result<u8, WardenDataError> {
        Ok(self.take(1)?[0])
    }

    #[inline]
    pub fn get_u16(&mut self) -> Result<u16, WardenDataError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    pub fn get_u32(&mut self) -> Result<u32, WardenDataError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    pub fn get_u64(&mut self) -> Result<u64, WardenDataError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    pub fn get_job_id(&mut self) -> Result<JobId, WardenDataError> {
        let b = self.take(JobId::WIRE_LEN)?;
        Ok(JobId::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9],
        ]))
    }

    #[inline]
    pub fn get_str(&mut self, max_len: usize) -> Result<&'a str, WardenDataError> {
        let len = self.get_u32()? as usize;
        if len > max_len {
            return Err(WardenDataError::Protocol(format!(
                "string length {len} exceeds maximum {max_len}"
            )));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map_err(|_| WardenDataError::Protocol("invalid UTF-8 in RVDR string".into()))
    }

    #[inline]
    pub fn get_bytes(&mut self) -> Result<&'a [u8], WardenDataError> {
        let len = self.get_u32()? as usize;
        self.take(len)
    }

    #[inline]
    pub fn expect_eof(&self) -> Result<(), WardenDataError> {
        if self.pos != self.buf.len() {
            return Err(WardenDataError::Protocol(format!(
                "unexpected {} trailing bytes in RVDR frame",
                self.remaining()
            )));
        }
        Ok(())
    }
}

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

#[inline]
pub fn finish_frame(out: &mut [u8]) -> Result<(), WardenDataError> {
    if out.len() < RVDR_HEADER_LEN {
        return Err(WardenDataError::Protocol(
            "RVDR frame shorter than header".into(),
        ));
    }
    let body_len = out.len() - RVDR_HEADER_LEN;
    let body_len_u32 = u32::try_from(body_len)
        .map_err(|_| WardenDataError::Protocol("RVDR payload length exceeds u32::MAX".into()))?;
    out[16..20].copy_from_slice(&body_len_u32.to_le_bytes());
    Ok(())
}

/// Decode and validate the 20-byte `RVDR` header and return `(header, body)`.
pub fn decode_frame_header(frame: &[u8]) -> Result<(FrameHeader, &[u8]), WardenDataError> {
    if frame.len() < RVDR_HEADER_LEN {
        return Err(WardenDataError::Protocol(format!(
            "RVDR frame too short: {} < {RVDR_HEADER_LEN}",
            frame.len()
        )));
    }
    if frame[0..4] != WORKER_DATA_MAGIC {
        return Err(WardenDataError::Protocol("invalid RVDR frame magic".into()));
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
        .ok_or_else(|| WardenDataError::Protocol("RVDR payload length overflow".into()))?;
    if frame.len() != expected_total {
        return Err(WardenDataError::Protocol(format!(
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

// ---------------------------------------------------------------------------
// Zero-allocation request encoders into reusable `tx_buf`
// ---------------------------------------------------------------------------

pub fn encode_hello_into(
    out: &mut Vec<u8>,
    req_id: u64,
    min_version: u16,
    max_version: u16,
    job_id: JobId,
) -> Result<(), WardenDataError> {
    if job_id.is_zero() {
        return Err(WardenDataError::InvalidRequest(
            "Hello job_id must not be zero".into(),
        ));
    }
    begin_frame(
        out,
        WORKER_DATA_PROTO_VERSION,
        MSG_KIND_REQUEST,
        OP_HELLO,
        req_id,
    );
    out.extend_from_slice(&min_version.to_le_bytes());
    out.extend_from_slice(&max_version.to_le_bytes());
    out.extend_from_slice(&job_id.to_le_bytes());
    finish_frame(out)
}

pub fn encode_ping_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
) -> Result<(), WardenDataError> {
    begin_frame(out, version, MSG_KIND_REQUEST, OP_PING, req_id);
    finish_frame(out)
}

pub fn encode_ring_create_or_open_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    name: &str,
    capacity: u32,
) -> Result<(), WardenDataError> {
    if name.len() > MAX_NAME_LEN {
        return Err(WardenDataError::Protocol(format!(
            "ring name length {} exceeds maximum {MAX_NAME_LEN}",
            name.len()
        )));
    }
    begin_frame(
        out,
        version,
        MSG_KIND_REQUEST,
        OP_RING_CREATE_OR_OPEN,
        req_id,
    );
    out.extend_from_slice(&capacity.to_le_bytes());
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    finish_frame(out)
}

pub fn encode_ring_append_batch_into<B: AsRef<[u8]>>(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    ring_id: u64,
    items: &[B],
) -> Result<(), WardenDataError> {
    if items.len() > MAX_BATCH_ITEMS {
        return Err(WardenDataError::Protocol(format!(
            "append batch count {} exceeds maximum {MAX_BATCH_ITEMS}",
            items.len()
        )));
    }
    begin_frame(out, version, MSG_KIND_REQUEST, OP_RING_APPEND_BATCH, req_id);
    out.extend_from_slice(&ring_id.to_le_bytes());
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for item in items {
        let bytes = item.as_ref();
        let len = u32::try_from(bytes.len())
            .map_err(|_| WardenDataError::Protocol("ring item length exceeds u32::MAX".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
    }
    finish_frame(out)
}

#[allow(clippy::too_many_arguments)]
pub fn encode_ring_fetch_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    ring_id: u64,
    reader_id: u64,
    from_seq: u64,
    max_items: u32,
    max_bytes: u32,
) -> Result<(), WardenDataError> {
    begin_frame(out, version, MSG_KIND_REQUEST, OP_RING_FETCH, req_id);
    out.extend_from_slice(&ring_id.to_le_bytes());
    out.extend_from_slice(&reader_id.to_le_bytes());
    out.extend_from_slice(&from_seq.to_le_bytes());
    out.extend_from_slice(&max_items.to_le_bytes());
    out.extend_from_slice(&max_bytes.to_le_bytes());
    finish_frame(out)
}

pub fn encode_ring_seek_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    ring_id: u64,
    reader_id: u64,
    target: SeekTarget,
) -> Result<(), WardenDataError> {
    begin_frame(out, version, MSG_KIND_REQUEST, OP_RING_SEEK, req_id);
    out.extend_from_slice(&ring_id.to_le_bytes());
    out.extend_from_slice(&reader_id.to_le_bytes());
    match target {
        SeekTarget::Exact(seq) => {
            out.push(0);
            out.extend_from_slice(&seq.to_le_bytes());
        }
        SeekTarget::Earliest => out.push(1),
        SeekTarget::Tail => out.push(2),
    }
    finish_frame(out)
}

pub fn encode_queue_create_or_open_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    name: &str,
    capacity: u32,
    default_visibility_ms: u64,
) -> Result<(), WardenDataError> {
    if name.len() > MAX_NAME_LEN {
        return Err(WardenDataError::Protocol(format!(
            "queue name length {} exceeds maximum {MAX_NAME_LEN}",
            name.len()
        )));
    }
    begin_frame(
        out,
        version,
        MSG_KIND_REQUEST,
        OP_QUEUE_CREATE_OR_OPEN,
        req_id,
    );
    out.extend_from_slice(&capacity.to_le_bytes());
    out.extend_from_slice(&default_visibility_ms.to_le_bytes());
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    finish_frame(out)
}

pub fn encode_queue_put_batch_into<B: AsRef<[u8]>>(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    queue_id: u64,
    items: &[B],
) -> Result<(), WardenDataError> {
    if items.len() > MAX_BATCH_ITEMS {
        return Err(WardenDataError::Protocol(format!(
            "queue put batch count {} exceeds maximum {MAX_BATCH_ITEMS}",
            items.len()
        )));
    }
    begin_frame(out, version, MSG_KIND_REQUEST, OP_QUEUE_PUT_BATCH, req_id);
    out.extend_from_slice(&queue_id.to_le_bytes());
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for item in items {
        let bytes = item.as_ref();
        let len = u32::try_from(bytes.len())
            .map_err(|_| WardenDataError::Protocol("queue item length exceeds u32::MAX".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
    }
    finish_frame(out)
}

pub fn encode_queue_get_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    queue_id: u64,
    consumer_id: u64,
    max_items: u32,
    visibility_timeout_ms: u64,
) -> Result<(), WardenDataError> {
    begin_frame(out, version, MSG_KIND_REQUEST, OP_QUEUE_GET, req_id);
    out.extend_from_slice(&queue_id.to_le_bytes());
    out.extend_from_slice(&consumer_id.to_le_bytes());
    out.extend_from_slice(&max_items.to_le_bytes());
    out.extend_from_slice(&visibility_timeout_ms.to_le_bytes());
    finish_frame(out)
}

pub fn encode_queue_ack_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    queue_id: u64,
    delivery_ids: &[u64],
) -> Result<(), WardenDataError> {
    encode_delivery_id_list(out, version, req_id, OP_QUEUE_ACK, queue_id, delivery_ids)
}

pub fn encode_queue_nack_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    queue_id: u64,
    delivery_ids: &[u64],
) -> Result<(), WardenDataError> {
    encode_delivery_id_list(out, version, req_id, OP_QUEUE_NACK, queue_id, delivery_ids)
}

fn encode_delivery_id_list(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    op_code: u8,
    queue_id: u64,
    delivery_ids: &[u64],
) -> Result<(), WardenDataError> {
    if delivery_ids.len() > MAX_BATCH_ITEMS {
        return Err(WardenDataError::Protocol(format!(
            "delivery_id count {} exceeds maximum {MAX_BATCH_ITEMS}",
            delivery_ids.len()
        )));
    }
    begin_frame(out, version, MSG_KIND_REQUEST, op_code, req_id);
    out.extend_from_slice(&queue_id.to_le_bytes());
    out.extend_from_slice(&(delivery_ids.len() as u32).to_le_bytes());
    for &id in delivery_ids {
        out.extend_from_slice(&id.to_le_bytes());
    }
    finish_frame(out)
}

pub fn encode_upstream_relay_into(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    object_id: u64,
    payload: &[u8],
) -> Result<(), WardenDataError> {
    begin_frame(out, version, MSG_KIND_REQUEST, OP_UPSTREAM_RELAY, req_id);
    out.extend_from_slice(&object_id.to_le_bytes());
    let len = u32::try_from(payload.len()).map_err(|_| {
        WardenDataError::Protocol("upstream payload length exceeds u32::MAX".into())
    })?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    finish_frame(out)
}

/// Helper for decoding an `OP_ERROR` response body into [`WardenDataError`].
pub fn decode_error_body(body: &[u8]) -> Result<WardenDataError, WardenDataError> {
    let mut r = WireReader::new(body);
    let code = r.get_u16()?;
    let message = r.get_str(MAX_NAME_LEN)?.to_owned();
    r.expect_eof()?;
    match WardenDataError::from_remote(code, message) {
        WardenDataError::RemoteError { .. } => Err(WardenDataError::Protocol(format!(
            "undefined RVDR error code {code}"
        ))),
        error => Ok(error),
    }
}

/// Helper for decoding an `OP_RING_LAGGED` response body into [`WardenDataError::RingLagged`].
pub fn decode_ring_lagged_body(body: &[u8]) -> Result<WardenDataError, WardenDataError> {
    let mut r = WireReader::new(body);
    let requested_seq = r.get_u64()?;
    let earliest_seq = r.get_u64()?;
    let tail_seq = r.get_u64()?;
    r.expect_eof()?;
    Ok(WardenDataError::RingLagged {
        requested_seq,
        earliest_seq,
        tail_seq,
    })
}
