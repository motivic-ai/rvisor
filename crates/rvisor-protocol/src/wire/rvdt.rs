//! Canonical wire constants for the `RVDT` data service protocol.

pub use crate::magic::DATA_FRAME_MAGIC;

/// Current `RVDT` wire protocol version.
pub const DATA_PROTO_VERSION: u16 = 2;
/// Oldest `RVDT` wire protocol version supported.
pub const MIN_DATA_PROTO_VERSION: u16 = 2;
/// Fixed 24-byte `RVDT` frame header length.
pub const FRAME_HEADER_LEN: usize = 24;
/// Maximum permitted `RVDT` frame payload length (16 MiB).
pub const MAX_DATA_FRAME_LEN: u32 = 16 * 1024 * 1024;
/// Byte length of the grant handle appended to [`FLAG_GRANT`] requests.
pub const GRANT_HANDLE_LEN: usize = 4;

// ── Header flags ─────────────────────────────────────────────────────────────────────────────────

/// Header flag: `0` = request, `1` = response.
pub const FLAG_RESPONSE: u16 = 0x0001;
/// Header flag: `1` = wait for WAL/quorum before ack.
pub const FLAG_DURABLE: u16 = 0x0002;
/// Header flag: `1` = allow local possibly-stale read on a global object.
pub const FLAG_STALE_OK: u16 = 0x0004;
/// Header flag: `1` = final frame for this `stream_id`.
pub const FLAG_STREAM_END: u16 = 0x0008;
/// Header flag: `1` = cancel in-flight `stream_id`.
pub const FLAG_CANCEL: u16 = 0x0010;
/// Header flag: `1` = request runs under a job's grant (`grant_handle: u32` trailer).
pub const FLAG_GRANT: u16 = 0x0020;
/// Bitmask of all defined `RVDT` v2 header flags.
pub const KNOWN_FLAGS_MASK: u16 =
    FLAG_RESPONSE | FLAG_DURABLE | FLAG_STALE_OK | FLAG_STREAM_END | FLAG_CANCEL | FLAG_GRANT;

// ── Reserved data object-ID high-bit allocations ─────────────────────────────────────────────────

/// High bit (`1 << 63`) reserved for remote-alias data object IDs.
pub const DATA_OBJECT_ID_REMOTE_ALIAS_BIT: u64 = 1u64 << 63;
/// High bit (`1 << 62`) reserved for worker-local shared-memory data object IDs.
pub const DATA_OBJECT_ID_LOCAL_BIT: u64 = 1u64 << 62;
/// Mask of all reserved high bits in data object IDs.
pub const DATA_OBJECT_ID_RESERVED_MASK: u64 =
    DATA_OBJECT_ID_REMOTE_ALIAS_BIT | DATA_OBJECT_ID_LOCAL_BIT;

// ── Opcodes ──────────────────────────────────────────────────────────────────────────────────────

pub const OP_HELLO: u16 = 0x0001;
pub const OP_PING: u16 = 0x0002;
pub const OP_OPEN_SESSION: u16 = 0x0003;
pub const OP_HEARTBEAT_SESSION: u16 = 0x0004;
pub const OP_CLOSE_SESSION: u16 = 0x0005;
pub const OP_CREATE_OR_OPEN: u16 = 0x0006;
pub const OP_DELETE_OBJECT: u16 = 0x0007;
pub const OP_LIST_OBJECTS: u16 = 0x0008;
pub const OP_CANCEL_STREAM: u16 = 0x0009;
pub const OP_BLOB_ROOTS: u16 = 0x000A;
pub const OP_SESSION_OPEN_FENCED: u16 = 0x000B;
pub const OP_OPEN_OBJECT: u16 = 0x000C;
pub const OP_OBJECT_SCAN: u16 = 0x000D;
pub const OP_GRANT_PRESENT: u16 = 0x000E;

pub const OP_RING_APPEND: u16 = 0x0101;
pub const OP_RING_FETCH: u16 = 0x0102;
pub const OP_RING_SEEK: u16 = 0x0103;
pub const OP_RING_STATS: u16 = 0x0104;

pub const OP_QUEUE_PUT: u16 = 0x0201;
pub const OP_QUEUE_GET: u16 = 0x0202;
pub const OP_QUEUE_ACK: u16 = 0x0203;
pub const OP_QUEUE_NACK: u16 = 0x0204;
pub const OP_QUEUE_STATS: u16 = 0x0206;
pub const OP_QUEUE_PEEK: u16 = 0x0207;

pub const OP_DICT_GET: u16 = 0x0301;
pub const OP_DICT_PUT: u16 = 0x0302;
pub const OP_DICT_DELETE: u16 = 0x0303;
pub const OP_DICT_CAS: u16 = 0x0304;
pub const OP_DICT_KEYS: u16 = 0x0305;
pub const OP_DICT_TX: u16 = 0x0306;
pub const OP_DICT_LEN: u16 = 0x0307;
pub const OP_DICT_CLEAR: u16 = 0x0308;
pub const OP_DICT_SCAN: u16 = 0x0309;

pub const OP_COUNTER_ADD: u16 = 0x0401;
pub const OP_COUNTER_GET: u16 = 0x0402;
pub const OP_COUNTER_SET: u16 = 0x0403;
pub const OP_COUNTER_CAS: u16 = 0x0404;

pub const OP_LOCK_ACQUIRE: u16 = 0x0501;
pub const OP_LOCK_RELEASE: u16 = 0x0502;
pub const OP_LOCK_RENEW: u16 = 0x0503;
pub const OP_LOCK_CHECK: u16 = 0x0504;

pub const OP_FUTURE_RESOLVE: u16 = 0x0601;
pub const OP_FUTURE_AWAIT: u16 = 0x0602;
pub const OP_FUTURE_SUBSCRIBE: u16 = 0x0603;
pub const OP_FUTURE_ACK_NOTIFICATION: u16 = 0x0604;

pub const OP_SYNC_DICT_DELTA: u16 = 0x0701;
pub const OP_SYNC_COUNTER_DELTA: u16 = 0x0702;

// ── Status codes ─────────────────────────────────────────────────────────────────────────────────

pub const STATUS_OK: u16 = 0;
pub const STATUS_INVALID_FRAME: u16 = 1;
pub const STATUS_INVALID_ARGUMENT: u16 = 2;
pub const STATUS_NOT_FOUND: u16 = 3;
pub const STATUS_KIND_MISMATCH: u16 = 4;
pub const STATUS_ALREADY_EXISTS: u16 = 5;
pub const STATUS_RING_LAGGED: u16 = 6;
pub const STATUS_LOCK_CONTENDED: u16 = 7;
pub const STATUS_LOCK_EXPIRED: u16 = 8;
pub const STATUS_LOCK_TAKEN: u16 = 9;
pub const STATUS_LOCK_NOT_HELD: u16 = 10;
pub const STATUS_FUTURE_ALREADY_RESOLVED: u16 = 11;
pub const STATUS_UNAUTHORIZED: u16 = 12;
pub const STATUS_CAS_MISMATCH: u16 = 13;
pub const STATUS_BOUND_VIOLATED: u16 = 14;
pub const STATUS_TX_CONFLICT: u16 = 15;
pub const STATUS_TIMEOUT: u16 = 16;
pub const STATUS_CANCELLED: u16 = 17;
pub const STATUS_NOT_LEADER: u16 = 18;
pub const STATUS_INTERNAL_ERROR: u16 = 19;
pub const STATUS_DRAINING: u16 = 20;
pub const STATUS_FENCING_TOKEN_STALE: u16 = 21;
