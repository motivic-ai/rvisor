//! Canonical wire constants for the `RVDR` worker-local shared-memory data ring protocol.

pub use crate::magic::WORKER_DATA_MAGIC;

/// Current `RVDR` wire protocol version.
pub const WORKER_DATA_PROTO_VERSION: u16 = 3;
/// Oldest `RVDR` wire protocol version supported.
pub const MIN_WORKER_DATA_PROTO_VERSION: u16 = 3;
/// Fixed byte length of the `RVDR` frame header.
pub const RVDR_HEADER_LEN: usize = 20;
/// Hard upper bound on item count in a single batch frame.
pub const MAX_BATCH_ITEMS: usize = 65_536;
/// Hard upper bound on object/ring/queue name length in bytes.
pub const MAX_NAME_LEN: usize = 4096;

/// Message kind byte for requests.
pub const MSG_KIND_REQUEST: u8 = 1;
/// Message kind byte for responses.
pub const MSG_KIND_RESPONSE: u8 = 2;

// ── Request opcodes ──────────────────────────────────────────────────────────────────────────────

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

// ── Response opcodes ─────────────────────────────────────────────────────────────────────────────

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

// ── Error status codes ───────────────────────────────────────────────────────────────────────────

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
