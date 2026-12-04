//! `RVDT` v2 binary wire protocol framing, codecs, and reusable zero-allocation helpers.
//!
//! Strictly implements `WIRE_PROTOCOL.md` (24-byte little-endian header, opcodes `0x0001..=0x0702`,
//! status codes `0..=21`, payload cap `16 MiB`, unknown-flag rejection, trailing-byte rejection).

mod codec;
mod frame;
mod messages;

pub use codec::{BinReader, BinWriter, decode_error_payload, encode_error_payload};
pub use frame::{
    FrameHeader, RawFrameHeader, read_raw_frame, write_all_retry, write_frame,
    write_raw_error_frame,
};
pub use messages::{
    CounterCasResp, CounterDeltaSlot, CreateOrOpenReq, CreateOrOpenResp, DictCasResp,
    DictDeltaEntry, DictGetItem, DictKeysResp, DictScanEntry, DictScanResp, DictTxWrite,
    FutureAwaitResp, FutureSubscribeResp, HelloReq, HelloResp, LockAcquireResp, LockCheckResp,
    LockRenewResp, ObjectScanEntry, ObjectScanResp, ObjectSummary, QueueDelivery, QueuePeekEntry,
    QueuePeekResp, QueuePeekState, QueuePutResp, QueueStatsResp, RingAppendResp, RingFetchItem,
    RingFetchResp, RingSeekResp, RingStatsResp,
};

/// Binary wire protocol magic bytes (`"RVDT"`).
pub const DATA_FRAME_MAGIC: [u8; 4] = *b"RVDT";

/// Current wire protocol version.
pub const DATA_PROTO_VERSION: u16 = 2;

/// Oldest wire protocol version supported.
pub const MIN_DATA_PROTO_VERSION: u16 = 2;

/// Fixed 24-byte `RVDT` frame header size.
pub const FRAME_HEADER_LEN: usize = 24;

/// Maximum permitted wire frame payload length (16 MiB), enforced before payload allocation.
pub const MAX_DATA_FRAME_LEN: u32 = 16 * 1024 * 1024;

/// Maximum permitted single-item payload length accepted by `RingAppend`, `QueuePut`, etc.
/// Leaves enough headroom for response framing headers so every accepted item is guaranteed to
/// fit inside a single `MAX_DATA_FRAME_LEN` response frame.
pub const MAX_SINGLE_ITEM_PAYLOAD_LEN: usize = (MAX_DATA_FRAME_LEN as usize) - 64;

/// Most blob ids one `BlobRoots` response carries (33 bytes each, about 2 MiB).
pub const MAX_BLOB_ROOTS_PAGE: usize = 65_536;

/// Default cap on the ids one [`crate::DataClient::blob_roots`] walk accepts (about 550 MiB of ids).
pub const DEFAULT_MAX_BLOB_ROOTS_TOTAL: usize = 1 << 24;

/// Maximum entries returned by a single `DictScan` response (`limit == 0` uses this value; larger
/// values are clamped to it).
pub const MAX_DICT_SCAN_LIMIT: u32 = 200;

/// Maximum value preview bytes returned per entry by `DictScan` (larger values are clamped to it).
pub const MAX_DICT_SCAN_PREVIEW_BYTES: u32 = 4096;

/// Maximum number of objects returned by one `ObjectScan` page (`limit == 0` uses this value;
/// larger limits are clamped to it).
pub const MAX_OBJECT_SCAN_LIMIT: u32 = 200;

/// Maximum number of names examined during one hold of the `ObjectScan` catalog lock.
pub const MAX_OBJECT_SCAN_EXAMINED: usize = 4096;

/// Maximum messages returned by a single `QueuePeek` response (`limit == 0` uses this value; larger
/// values are clamped to it).
pub const MAX_QUEUE_PEEK_LIMIT: u32 = 200;

/// Maximum body preview bytes returned per message by `QueuePeek` (larger values are clamped to it).
pub const MAX_QUEUE_PEEK_PREVIEW_BYTES: u32 = 4096;

/// Header flag: `0` = request, `1` = response.
pub const FLAG_RESPONSE: u16 = 0x0001;
/// Header flag: `1` = wait for WAL/quorum before ack.
pub const FLAG_DURABLE: u16 = 0x0002;
/// Header flag: `1` = allow local possibly-stale read on `global` object.
pub const FLAG_STALE_OK: u16 = 0x0004;
/// Header flag: `1` = final frame for this `stream_id` (always set on unary responses).
pub const FLAG_STREAM_END: u16 = 0x0008;
/// Header flag: `1` = cancel in-flight `stream_id`.
pub const FLAG_CANCEL: u16 = 0x0010;
/// Header flag: `1` = the request runs under a job's grant; its payload ends with the
/// `grant_handle: u32` that `GrantPresent` answered on this connection.
pub const FLAG_GRANT: u16 = 0x0020;
/// Bitmask of all defined `RVDT` v2 header flags.
pub const KNOWN_FLAGS_MASK: u16 =
    FLAG_RESPONSE | FLAG_DURABLE | FLAG_STALE_OK | FLAG_STREAM_END | FLAG_CANCEL | FLAG_GRANT;
/// Byte length of the grant handle that ends the payload of a [`FLAG_GRANT`] request.
pub const GRANT_HANDLE_LEN: usize = 4;

/// `CreateOrOpenObject::obj_flags` bit 0: single-reader fast path for Queue.
pub const OBJ_FLAG_SINGLE_READER: u32 = 0x0000_0001;

/// Returns `true` if `version` is within `[MIN_DATA_PROTO_VERSION, DATA_PROTO_VERSION]`.
pub const fn is_supported_data_version(version: u16) -> bool {
    version >= MIN_DATA_PROTO_VERSION && version <= DATA_PROTO_VERSION
}

/// Negotiate the highest wire protocol version mutually supported with `[peer_min, peer_max]`.
pub const fn negotiate_data_version(peer_min: u16, peer_max: u16) -> Option<u16> {
    if peer_min > peer_max {
        return None;
    }
    let low = if peer_min > MIN_DATA_PROTO_VERSION {
        peer_min
    } else {
        MIN_DATA_PROTO_VERSION
    };
    let high = if peer_max < DATA_PROTO_VERSION {
        peer_max
    } else {
        DATA_PROTO_VERSION
    };
    if low <= high { Some(high) } else { None }
}

/// Shared object kind discriminant (`u8`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ObjectKind {
    Ring = 1,
    Queue = 2,
    Dict = 3,
    Counter = 4,
    Lock = 5,
    RLock = 6,
    RWLock = 7,
    Future = 8,
}

impl ObjectKind {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Ring),
            2 => Some(Self::Queue),
            3 => Some(Self::Dict),
            4 => Some(Self::Counter),
            5 => Some(Self::Lock),
            6 => Some(Self::RLock),
            7 => Some(Self::RWLock),
            8 => Some(Self::Future),
            _ => None,
        }
    }

    pub const fn is_lock(self) -> bool {
        matches!(self, Self::Lock | Self::RLock | Self::RWLock)
    }

    pub const fn always_durable(self) -> bool {
        matches!(self, Self::Lock | Self::RLock | Self::RWLock | Self::Future)
    }
}

/// Cross-region consistency mode (`u8`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum Consistency {
    #[default]
    Regional = 0,
    Global = 1,
}

impl Consistency {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Regional),
            1 => Some(Self::Global),
            _ => None,
        }
    }
}

/// Lock acquisition mode (`u8`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum LockMode {
    Exclusive = 1,
    Reentrant = 2,
    Shared = 3,
}

impl LockMode {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Exclusive),
            2 => Some(Self::Reentrant),
            3 => Some(Self::Shared),
            _ => None,
        }
    }
}

/// `RVDT` v2 wire operation codes (`u16`).
#[repr(u16)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Opcode {
    // Control / Session / Catalog (0x00xx)
    Hello = 0x0001,
    Ping = 0x0002,
    OpenSession = 0x0003,
    HeartbeatSession = 0x0004,
    CloseSession = 0x0005,
    CreateOrOpenObject = 0x0006,
    DeleteObject = 0x0007,
    ListObjects = 0x0008,
    CancelStream = 0x0009,
    BlobRoots = 0x000A,
    SessionOpenFenced = 0x000B,
    OpenObject = 0x000C,
    ObjectScan = 0x000D,
    GrantPresent = 0x000E,

    // Ring (0x01xx)
    RingAppend = 0x0101,
    RingFetch = 0x0102,
    RingSeek = 0x0103,
    RingStats = 0x0104,

    // Queue (0x02xx)
    QueuePut = 0x0201,
    QueueGet = 0x0202,
    QueueAck = 0x0203,
    QueueNack = 0x0204,
    QueueStats = 0x0206,
    QueuePeek = 0x0207,

    // Dict (0x03xx)
    DictGet = 0x0301,
    DictPut = 0x0302,
    DictDelete = 0x0303,
    DictCas = 0x0304,
    DictKeys = 0x0305,
    DictTx = 0x0306,
    DictLen = 0x0307,
    DictClear = 0x0308,
    DictScan = 0x0309,

    // Counter (0x04xx)
    CounterAdd = 0x0401,
    CounterGet = 0x0402,
    CounterSet = 0x0403,
    CounterCas = 0x0404,

    // Lock / RLock / RWLock (0x05xx)
    LockAcquire = 0x0501,
    LockRelease = 0x0502,
    LockRenew = 0x0503,
    LockCheck = 0x0504,

    // Future (0x06xx)
    FutureResolve = 0x0601,
    FutureAwait = 0x0602,
    FutureSubscribe = 0x0603,
    FutureAckNotification = 0x0604,

    // Replication & Cross-Region Sync (0x07xx)
    SyncDictDelta = 0x0701,
    SyncCounterDelta = 0x0702,
}

impl Opcode {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            0x0001 => Some(Self::Hello),
            0x0002 => Some(Self::Ping),
            0x0003 => Some(Self::OpenSession),
            0x0004 => Some(Self::HeartbeatSession),
            0x0005 => Some(Self::CloseSession),
            0x0006 => Some(Self::CreateOrOpenObject),
            0x0007 => Some(Self::DeleteObject),
            0x0008 => Some(Self::ListObjects),
            0x0009 => Some(Self::CancelStream),
            0x000A => Some(Self::BlobRoots),
            0x000B => Some(Self::SessionOpenFenced),
            0x000C => Some(Self::OpenObject),
            0x000D => Some(Self::ObjectScan),
            0x000E => Some(Self::GrantPresent),

            0x0101 => Some(Self::RingAppend),
            0x0102 => Some(Self::RingFetch),
            0x0103 => Some(Self::RingSeek),
            0x0104 => Some(Self::RingStats),

            0x0201 => Some(Self::QueuePut),
            0x0202 => Some(Self::QueueGet),
            0x0203 => Some(Self::QueueAck),
            0x0204 => Some(Self::QueueNack),
            0x0206 => Some(Self::QueueStats),
            0x0207 => Some(Self::QueuePeek),

            0x0301 => Some(Self::DictGet),
            0x0302 => Some(Self::DictPut),
            0x0303 => Some(Self::DictDelete),
            0x0304 => Some(Self::DictCas),
            0x0305 => Some(Self::DictKeys),
            0x0306 => Some(Self::DictTx),
            0x0307 => Some(Self::DictLen),
            0x0308 => Some(Self::DictClear),
            0x0309 => Some(Self::DictScan),

            0x0401 => Some(Self::CounterAdd),
            0x0402 => Some(Self::CounterGet),
            0x0403 => Some(Self::CounterSet),
            0x0404 => Some(Self::CounterCas),

            0x0501 => Some(Self::LockAcquire),
            0x0502 => Some(Self::LockRelease),
            0x0503 => Some(Self::LockRenew),
            0x0504 => Some(Self::LockCheck),

            0x0601 => Some(Self::FutureResolve),
            0x0602 => Some(Self::FutureAwait),
            0x0603 => Some(Self::FutureSubscribe),
            0x0604 => Some(Self::FutureAckNotification),

            0x0701 => Some(Self::SyncDictDelta),
            0x0702 => Some(Self::SyncCounterDelta),

            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use rvisor_protocol::{
        DATA_GRANT_EPHEMERAL_KINDS_MASK, DATA_GRANT_KIND_RANGE, is_valid_data_object_kind,
    };

    use super::ObjectKind;

    #[test]
    fn data_grant_kind_range_matches_object_kind() {
        let all_kinds = [
            ObjectKind::Ring,
            ObjectKind::Queue,
            ObjectKind::Dict,
            ObjectKind::Counter,
            ObjectKind::Lock,
            ObjectKind::RLock,
            ObjectKind::RWLock,
            ObjectKind::Future,
        ];
        for kind in all_kinds {
            let wire = match kind {
                ObjectKind::Ring => 1,
                ObjectKind::Queue => 2,
                ObjectKind::Dict => 3,
                ObjectKind::Counter => 4,
                ObjectKind::Lock => 5,
                ObjectKind::RLock => 6,
                ObjectKind::RWLock => 7,
                ObjectKind::Future => 8,
            };
            assert_eq!(kind as u8, wire);
            assert!(DATA_GRANT_KIND_RANGE.contains(&wire));
        }

        for raw in 0u8..=u8::MAX {
            let in_proto = ObjectKind::from_u8(raw).is_some();
            assert_eq!(
                DATA_GRANT_KIND_RANGE.contains(&raw),
                in_proto,
                "DATA_GRANT_KIND_RANGE out of sync with ObjectKind for wire value {raw}"
            );
            assert_eq!(
                is_valid_data_object_kind(raw),
                in_proto,
                "is_valid_data_object_kind out of sync with ObjectKind for wire value {raw}"
            );
            if raw < 16 {
                let in_mask = (DATA_GRANT_EPHEMERAL_KINDS_MASK & (1u16 << raw)) != 0;
                assert_eq!(
                    in_mask, in_proto,
                    "DATA_GRANT_EPHEMERAL_KINDS_MASK out of sync with ObjectKind for wire value {raw}"
                );
            }
        }
    }
}
