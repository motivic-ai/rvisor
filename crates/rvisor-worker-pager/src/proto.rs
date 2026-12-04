//! Versioned binary IPC protocol between wardens and `rvisor-worker-pager` over
//! [`rvisor_ring::RingPair`].
//!
//! # Wire Framing
//!
//! Every request and response frame carried over the shared-memory SPSC rings starts with a
//! fixed 16-byte little-endian header:
//!
//! | Offset | Size | Field | Notes |
//! |---|---|---|---|
//! | `0` | 4 | `magic` | `*b"RVPG"` |
//! | `4` | 2 | `version` | Wire protocol version (`MIN_PAGER_PROTO_VERSION..=PAGER_PROTO_VERSION`) |
//! | `6` | 1 | `msg_type` | Request or response message discriminant |
//! | `7` | 1 | `fd_count` | Number of `SCM_RIGHTS` fds accompanying this message (`0` or `1`) |
//! | `8` | 8 | `req_id` | Request correlation identifier (`u64`) |
//! | `16` | var | `body` | Message-specific payload |
//!
//! When `fd_count > 0`, the sender transmits the accompanying descriptor(s) on the companion Unix
//! domain socket via [`rvisor_ring::RingEndpoint::send_all_fds`] with the 8-byte little-endian
//! `req_id` as the ancillary payload BEFORE pushing the ring frame (while holding its send lock).
//! The receiver pops the ring frame, sees `fd_count > 0`, calls `recv_all_fds`, and verifies that
//! the 8-byte ancillary tag matches `req_id`.

use rvisor_blob::{BlobClass, BlobId, BlobMeta, ExternalListEntry, ExternalListPage, ExternalPin};
use rvisor_common::bin::{BinError, BinReader};
use rvisor_protocol::JobId;

use crate::error::{ErrorCode, PagerError};

/// Magic bytes at the front of every pager IPC frame (`"RVPG"`).
pub const PAGER_PROTO_MAGIC: [u8; 4] = *b"RVPG";

/// Current pager IPC wire protocol version.
pub const PAGER_PROTO_VERSION: u16 = 2;

/// Minimum supported pager IPC wire protocol version (currently version 2 only).
pub const MIN_PAGER_PROTO_VERSION: u16 = 2;

/// Fixed byte length of the common pager IPC frame header.
pub const PAGER_FRAME_HEADER_LEN: usize = 16;

/// Default shared-memory ring capacity (256 KiB) for pager sessions.
pub const DEFAULT_PAGER_RING_CAPACITY: u32 = 256 * 1024;

/// Default maximum message length (128 KiB) for pager sessions.
pub const DEFAULT_PAGER_MAX_MSG_LEN: u32 = 128 * 1024;

/// Maximum number of blob IDs permitted in a single `RedeclarePins` request.
pub const MAX_REDECLARE_PINS: usize = 3_500;

/// Maximum number of prefetch targets permitted in a single `Prefetch` request.
pub const MAX_PREFETCH_TARGETS: usize = 2_000;

/// Maximum UTF-8 string length for keys, pins, or error messages in a frame.
pub const MAX_STRING_LEN: usize = 4 * 1024;

/// Maximum volume relay payload length in a single ring message.
pub const MAX_VOLUME_RELAY_PAYLOAD: usize = 120 * 1024;

/// Maximum number of entries or common prefixes permitted in a single `ExternalList` response.
pub const MAX_EXTERNAL_LIST_ITEMS: usize = 1_000;

// Request discriminants (1..=127)
const REQ_HELLO: u8 = 1;
const REQ_RESOLVE_BLOB: u8 = 2;
const REQ_RESOLVE_EXTERNAL: u8 = 3;
const REQ_UNPIN_BLOB: u8 = 4;
const REQ_REDECLARE_PINS: u8 = 5;
const REQ_PREFETCH: u8 = 6;
const REQ_PUT_MEMFD: u8 = 7;
const REQ_PEER_SERVE: u8 = 8;
const REQ_PEER_PULL: u8 = 9;
const REQ_PEER_RELEASE: u8 = 10;
const REQ_VOLUME_RELAY: u8 = 11;
const REQ_QUERY_BLOB_PRESENCE: u8 = 12;
const REQ_HEAD_EXTERNAL: u8 = 13;
const REQ_LIST_EXTERNAL: u8 = 14;
const REQ_PUT_EXTERNAL: u8 = 15;
const REQ_DELETE_EXTERNAL: u8 = 16;

// Response discriminants (128..=255)
const RESP_HELLO_ACK: u8 = 128;
const RESP_OK: u8 = 129;
const RESP_RESOLVED: u8 = 130;
const RESP_PUT_COMPLETE: u8 = 131;
const RESP_VOLUME_RELAY_REPLY: u8 = 132;
const RESP_NOT_PRESENT: u8 = 133;
const RESP_EXTERNAL_HEAD: u8 = 134;
const RESP_EXTERNAL_LIST: u8 = 135;
const RESP_EXTERNAL_PUT_COMPLETE: u8 = 136;
const RESP_ERROR: u8 = 255;

/// Returns `true` if `version` is within the supported protocol version range.
pub const fn is_supported_proto_version(version: u16) -> bool {
    version >= MIN_PAGER_PROTO_VERSION && version <= PAGER_PROTO_VERSION
}

/// Negotiate the highest common protocol version against this build's supported window
/// (`MIN_PAGER_PROTO_VERSION..=PAGER_PROTO_VERSION`, currently `2..=2`).
pub fn negotiate_version(peer_min: u16, peer_max: u16) -> Result<u16, PagerError> {
    if peer_min > peer_max {
        return Err(PagerError::InvalidRequest(format!(
            "invalid peer version range: min {peer_min} > max {peer_max}"
        )));
    }
    let low = MIN_PAGER_PROTO_VERSION.max(peer_min);
    let high = PAGER_PROTO_VERSION.min(peer_max);
    if low > high {
        return Err(PagerError::UnsupportedVersion {
            found: peer_max,
            min: MIN_PAGER_PROTO_VERSION,
            max: PAGER_PROTO_VERSION,
        });
    }
    Ok(high)
}

/// A single byte range within a content-addressed blob to prefetch or record in a working set.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct PrefetchRange {
    pub blob_id: BlobId,
    pub offset: u64,
    pub len: u64,
}

/// Decoded pager IPC request frame (correlation `req_id`, wire `version`, and request body).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestFrame {
    pub version: u16,
    pub req_id: u64,
    pub request: PagerRequest,
}

/// Pager IPC request payload sent from warden to `rvisor-worker-pager`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PagerRequest {
    /// Initial session version negotiation and job-identity claim (checked against worker
    /// registration and `SO_PEERCRED` by the daemon).
    Hello {
        min_version: u16,
        max_version: u16,
        job_id: JobId,
    },
    /// Resolve and pin a byte range of a content-addressed blob.
    /// Reply: [`PagerResponse::Resolved`] + 1 read-only `SCM_RIGHTS` cache file fd.
    ResolveBlob {
        blob_id: BlobId,
        offset: u64,
        len: u64,
    },
    /// Query the first contiguous present fetch-unit span of `blob_id` intersecting
    /// `[offset, offset + len)` without triggering any upstream fetch.
    /// Reply: [`PagerResponse::Resolved`] + 1 read-only `SCM_RIGHTS` cache file fd if present,
    /// or [`PagerResponse::NotPresent`] (0 fds) if no unit in the range is cached.
    QueryBlobPresence {
        blob_id: BlobId,
        offset: u64,
        len: u64,
    },
    /// Resolve a byte range of a worker-authorized external bucket object pinned by version or ETag.
    /// Reply: [`PagerResponse::Resolved`] + 1 read-only `SCM_RIGHTS` tenant-scoped cache file fd.
    ResolveExternal {
        grant_id: u32,
        key: String,
        pin: ExternalPin,
        offset: u64,
        len: u64,
    },
    /// Release this sandbox's pin on `blob_id`.
    UnpinBlob { blob_id: BlobId },
    /// Re-declare all blobs currently mapped/pinned by this sandbox after a pager daemon restart.
    RedeclarePins { blobs: Vec<BlobId> },
    /// Trigger asynchronous background prefetch of the listed blob ranges.
    Prefetch { targets: Vec<PrefetchRange> },
    /// Upload dirty bytes from an attached `SCM_RIGHTS` memfd (`fd_count = 1`).
    /// The daemon copies bytes privately via `pread(2)` before hashing and uploading.
    PutMemfd {
        class: BlobClass,
        offset: u64,
        len: u64,
    },
    /// Register an uncached source memfd (`fd_count = 1`) for live-migration peer pulls.
    PeerServe {
        transfer_key: String,
        total_len: u64,
    },
    /// Pull bytes directly from a registered peer transfer into the attached destination memfd
    /// (`fd_count = 1`). Never cached.
    PeerPull {
        transfer_key: String,
        src_offset: u64,
        dst_offset: u64,
        len: u64,
    },
    /// Release a previously served peer transfer key and close its source memfd.
    PeerRelease { transfer_key: String },
    /// Forward a shared-volume RPC payload through the worker-authenticated volume relay.
    VolumeRelay {
        volume_id: u64,
        seq: u64,
        payload: Vec<u8>,
    },
    /// Issue an authorized `HeadObject` on an external bucket mount to obtain size, pin, and
    /// last-modified timestamp. Reply: [`PagerResponse::ExternalHead`] (0 fds).
    HeadExternal { grant_id: u32, key: String },
    /// Issue an authorized `ListObjectsV2` on an external bucket mount.
    /// Reply: [`PagerResponse::ExternalList`] (0 fds).
    ListExternal {
        grant_id: u32,
        prefix: String,
        delimiter: Option<String>,
        continuation_token: Option<String>,
        max_keys: Option<u32>,
    },
    /// Upload `[offset, offset + len)` from an attached staging file descriptor (`fd_count = 1`)
    /// into a writable external bucket mount. Reply: [`PagerResponse::ExternalPutComplete`] (0 fds).
    PutExternal {
        grant_id: u32,
        key: String,
        offset: u64,
        len: u64,
    },
    /// Delete an object from a writable external bucket mount.
    /// Reply: [`PagerResponse::Ok`] (0 fds).
    DeleteExternal { grant_id: u32, key: String },
}

impl PagerRequest {
    /// Expected number of `SCM_RIGHTS` file descriptors accompanying this request.
    pub const fn expected_fd_count(&self) -> u8 {
        match self {
            Self::PutMemfd { .. }
            | Self::PeerServe { .. }
            | Self::PeerPull { .. }
            | Self::PutExternal { .. } => 1,
            _ => 0,
        }
    }

    const fn msg_type(&self) -> u8 {
        match self {
            Self::Hello { .. } => REQ_HELLO,
            Self::ResolveBlob { .. } => REQ_RESOLVE_BLOB,
            Self::QueryBlobPresence { .. } => REQ_QUERY_BLOB_PRESENCE,
            Self::ResolveExternal { .. } => REQ_RESOLVE_EXTERNAL,
            Self::UnpinBlob { .. } => REQ_UNPIN_BLOB,
            Self::RedeclarePins { .. } => REQ_REDECLARE_PINS,
            Self::Prefetch { .. } => REQ_PREFETCH,
            Self::PutMemfd { .. } => REQ_PUT_MEMFD,
            Self::PeerServe { .. } => REQ_PEER_SERVE,
            Self::PeerPull { .. } => REQ_PEER_PULL,
            Self::PeerRelease { .. } => REQ_PEER_RELEASE,
            Self::VolumeRelay { .. } => REQ_VOLUME_RELAY,
            Self::HeadExternal { .. } => REQ_HEAD_EXTERNAL,
            Self::ListExternal { .. } => REQ_LIST_EXTERNAL,
            Self::PutExternal { .. } => REQ_PUT_EXTERNAL,
            Self::DeleteExternal { .. } => REQ_DELETE_EXTERNAL,
        }
    }
}

/// Decoded pager IPC response frame (correlation `req_id`, wire `version`, and response body).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponseFrame {
    pub version: u16,
    pub req_id: u64,
    pub response: PagerResponse,
}

/// Pager IPC response payload sent from `rvisor-worker-pager` to warden.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PagerResponse {
    /// Successful version negotiation reply.
    HelloAck { negotiated_version: u16 },
    /// Generic success acknowledgement.
    Ok,
    /// Cache resolution reply accompanied by 1 read-only `SCM_RIGHTS` file descriptor.
    Resolved {
        present_offset: u64,
        present_len: u64,
        total_len: u64,
    },
    /// Durable upload completion reply for [`PagerRequest::PutMemfd`].
    PutComplete { blob_id: BlobId, meta: BlobMeta },
    /// Volume relay response payload for [`PagerRequest::VolumeRelay`].
    VolumeRelayReply { payload: Vec<u8> },
    /// Non-fetching presence query reply indicating no unit in the requested range is cached
    /// (0 accompanying file descriptors).
    NotPresent,
    /// Metadata reply for [`PagerRequest::HeadExternal`].
    ExternalHead {
        size: u64,
        pin: ExternalPin,
        last_modified_unix_ms: Option<u64>,
    },
    /// Paginated listing reply for [`PagerRequest::ListExternal`].
    ExternalList { page: ExternalListPage },
    /// Upload completion reply for [`PagerRequest::PutExternal`].
    ExternalPutComplete { pin: ExternalPin },
    /// Structured error response.
    Error { code: ErrorCode, message: String },
}

impl PagerResponse {
    /// Expected number of `SCM_RIGHTS` file descriptors accompanying this response.
    pub const fn expected_fd_count(&self) -> u8 {
        match self {
            Self::Resolved { .. } => 1,
            _ => 0,
        }
    }

    const fn msg_type(&self) -> u8 {
        match self {
            Self::HelloAck { .. } => RESP_HELLO_ACK,
            Self::Ok => RESP_OK,
            Self::Resolved { .. } => RESP_RESOLVED,
            Self::PutComplete { .. } => RESP_PUT_COMPLETE,
            Self::VolumeRelayReply { .. } => RESP_VOLUME_RELAY_REPLY,
            Self::NotPresent => RESP_NOT_PRESENT,
            Self::ExternalHead { .. } => RESP_EXTERNAL_HEAD,
            Self::ExternalList { .. } => RESP_EXTERNAL_LIST,
            Self::ExternalPutComplete { .. } => RESP_EXTERNAL_PUT_COMPLETE,
            Self::Error { .. } => RESP_ERROR,
        }
    }
}

/// Encode a [`PagerRequest`] into a framed wire message at `version`.
pub fn encode_request(
    version: u16,
    req_id: u64,
    req: &PagerRequest,
) -> Result<Vec<u8>, PagerError> {
    if !is_supported_proto_version(version) {
        return Err(PagerError::UnsupportedVersion {
            found: version,
            min: MIN_PAGER_PROTO_VERSION,
            max: PAGER_PROTO_VERSION,
        });
    }

    let mut buf = Vec::with_capacity(64);
    write_header(
        &mut buf,
        version,
        req.msg_type(),
        req.expected_fd_count(),
        req_id,
    );

    match req {
        PagerRequest::Hello {
            min_version,
            max_version,
            job_id,
        } => {
            buf.extend_from_slice(&min_version.to_le_bytes());
            buf.extend_from_slice(&max_version.to_le_bytes());
            buf.extend_from_slice(&job_id.to_le_bytes());
        }
        PagerRequest::ResolveBlob {
            blob_id,
            offset,
            len,
        } => {
            buf.extend_from_slice(&blob_id.to_bytes());
            buf.extend_from_slice(&offset.to_le_bytes());
            buf.extend_from_slice(&len.to_le_bytes());
        }
        PagerRequest::QueryBlobPresence {
            blob_id,
            offset,
            len,
        } => {
            buf.extend_from_slice(&blob_id.to_bytes());
            buf.extend_from_slice(&offset.to_le_bytes());
            buf.extend_from_slice(&len.to_le_bytes());
        }
        PagerRequest::ResolveExternal {
            grant_id,
            key,
            pin,
            offset,
            len,
        } => {
            buf.extend_from_slice(&grant_id.to_le_bytes());
            write_str(&mut buf, key, "external.key")?;
            write_pin(&mut buf, pin)?;
            buf.extend_from_slice(&offset.to_le_bytes());
            buf.extend_from_slice(&len.to_le_bytes());
        }
        PagerRequest::UnpinBlob { blob_id } => {
            buf.extend_from_slice(&blob_id.to_bytes());
        }
        PagerRequest::RedeclarePins { blobs } => {
            if blobs.len() > MAX_REDECLARE_PINS {
                return Err(PagerError::InvalidRequest(format!(
                    "redeclare_pins blob count {} exceeds maximum {MAX_REDECLARE_PINS}",
                    blobs.len()
                )));
            }
            buf.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
            for id in blobs {
                buf.extend_from_slice(&id.to_bytes());
            }
        }
        PagerRequest::Prefetch { targets } => {
            if targets.len() > MAX_PREFETCH_TARGETS {
                return Err(PagerError::InvalidRequest(format!(
                    "prefetch target count {} exceeds maximum {MAX_PREFETCH_TARGETS}",
                    targets.len()
                )));
            }
            buf.extend_from_slice(&(targets.len() as u32).to_le_bytes());
            for t in targets {
                buf.extend_from_slice(&t.blob_id.to_bytes());
                buf.extend_from_slice(&t.offset.to_le_bytes());
                buf.extend_from_slice(&t.len.to_le_bytes());
            }
        }
        PagerRequest::PutMemfd { class, offset, len } => {
            buf.push(*class as u8);
            buf.extend_from_slice(&offset.to_le_bytes());
            buf.extend_from_slice(&len.to_le_bytes());
        }
        PagerRequest::PeerServe {
            transfer_key,
            total_len,
        } => {
            write_str(&mut buf, transfer_key, "peer.transfer_key")?;
            buf.extend_from_slice(&total_len.to_le_bytes());
        }
        PagerRequest::PeerPull {
            transfer_key,
            src_offset,
            dst_offset,
            len,
        } => {
            write_str(&mut buf, transfer_key, "peer.transfer_key")?;
            buf.extend_from_slice(&src_offset.to_le_bytes());
            buf.extend_from_slice(&dst_offset.to_le_bytes());
            buf.extend_from_slice(&len.to_le_bytes());
        }
        PagerRequest::PeerRelease { transfer_key } => {
            write_str(&mut buf, transfer_key, "peer.transfer_key")?;
        }
        PagerRequest::VolumeRelay {
            volume_id,
            seq,
            payload,
        } => {
            if payload.len() > MAX_VOLUME_RELAY_PAYLOAD {
                return Err(PagerError::InvalidRequest(format!(
                    "volume relay payload length {} exceeds maximum {MAX_VOLUME_RELAY_PAYLOAD}",
                    payload.len()
                )));
            }
            buf.extend_from_slice(&volume_id.to_le_bytes());
            buf.extend_from_slice(&seq.to_le_bytes());
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(payload);
        }
        PagerRequest::HeadExternal { grant_id, key } => {
            buf.extend_from_slice(&grant_id.to_le_bytes());
            write_str(&mut buf, key, "external.key")?;
        }
        PagerRequest::ListExternal {
            grant_id,
            prefix,
            delimiter,
            continuation_token,
            max_keys,
        } => {
            buf.extend_from_slice(&grant_id.to_le_bytes());
            write_str(&mut buf, prefix, "external.list.prefix")?;
            write_opt_str(&mut buf, delimiter.as_deref(), "external.list.delimiter")?;
            write_opt_str(
                &mut buf,
                continuation_token.as_deref(),
                "external.list.continuation_token",
            )?;
            write_opt_u32(&mut buf, *max_keys);
        }
        PagerRequest::PutExternal {
            grant_id,
            key,
            offset,
            len,
        } => {
            buf.extend_from_slice(&grant_id.to_le_bytes());
            write_str(&mut buf, key, "external.key")?;
            buf.extend_from_slice(&offset.to_le_bytes());
            buf.extend_from_slice(&len.to_le_bytes());
        }
        PagerRequest::DeleteExternal { grant_id, key } => {
            buf.extend_from_slice(&grant_id.to_le_bytes());
            write_str(&mut buf, key, "external.key")?;
        }
    }

    Ok(buf)
}

/// Decode a framed [`PagerRequest`], strictly validating magic, version, fd count, bounds, and
/// absence of trailing bytes.
pub fn decode_request(bytes: &[u8]) -> Result<RequestFrame, PagerError> {
    let mut r = BinReader::new(bytes);
    let (version, msg_type, fd_count, req_id) = read_header(&mut r)?;

    let request = match msg_type {
        REQ_HELLO => {
            let min_version = r.get_u16().map_err(map_bin_err)?;
            let max_version = r.get_u16().map_err(map_bin_err)?;
            let job_id = read_job_id(&mut r)?;
            PagerRequest::Hello {
                min_version,
                max_version,
                job_id,
            }
        }
        REQ_RESOLVE_BLOB => {
            let blob_id = read_blob_id(&mut r)?;
            let offset = r.get_u64().map_err(map_bin_err)?;
            let len = r.get_u64().map_err(map_bin_err)?;
            PagerRequest::ResolveBlob {
                blob_id,
                offset,
                len,
            }
        }
        REQ_QUERY_BLOB_PRESENCE => {
            let blob_id = read_blob_id(&mut r)?;
            let offset = r.get_u64().map_err(map_bin_err)?;
            let len = r.get_u64().map_err(map_bin_err)?;
            PagerRequest::QueryBlobPresence {
                blob_id,
                offset,
                len,
            }
        }
        REQ_RESOLVE_EXTERNAL => {
            let grant_id = r.get_u32().map_err(map_bin_err)?;
            let key = read_str(&mut r, "external.key")?;
            let pin = read_pin(&mut r)?;
            let offset = r.get_u64().map_err(map_bin_err)?;
            let len = r.get_u64().map_err(map_bin_err)?;
            PagerRequest::ResolveExternal {
                grant_id,
                key,
                pin,
                offset,
                len,
            }
        }
        REQ_UNPIN_BLOB => {
            let blob_id = read_blob_id(&mut r)?;
            PagerRequest::UnpinBlob { blob_id }
        }
        REQ_REDECLARE_PINS => {
            let count = r.get_u32().map_err(map_bin_err)? as usize;
            if count > MAX_REDECLARE_PINS {
                return Err(PagerError::Protocol(format!(
                    "redeclare_pins blob count {count} exceeds maximum {MAX_REDECLARE_PINS}"
                )));
            }
            if count.saturating_mul(BlobId::WIRE_LEN) > r.remaining() {
                return Err(PagerError::Protocol(
                    "redeclare_pins frame truncated".into(),
                ));
            }
            let mut blobs = Vec::with_capacity(count);
            for _ in 0..count {
                blobs.push(read_blob_id(&mut r)?);
            }
            PagerRequest::RedeclarePins { blobs }
        }
        REQ_PREFETCH => {
            let count = r.get_u32().map_err(map_bin_err)? as usize;
            if count > MAX_PREFETCH_TARGETS {
                return Err(PagerError::Protocol(format!(
                    "prefetch target count {count} exceeds maximum {MAX_PREFETCH_TARGETS}"
                )));
            }
            let entry_len = BlobId::WIRE_LEN + 16;
            if count.saturating_mul(entry_len) > r.remaining() {
                return Err(PagerError::Protocol("prefetch frame truncated".into()));
            }
            let mut targets = Vec::with_capacity(count);
            for _ in 0..count {
                let blob_id = read_blob_id(&mut r)?;
                let offset = r.get_u64().map_err(map_bin_err)?;
                let len = r.get_u64().map_err(map_bin_err)?;
                targets.push(PrefetchRange {
                    blob_id,
                    offset,
                    len,
                });
            }
            PagerRequest::Prefetch { targets }
        }
        REQ_PUT_MEMFD => {
            let class = match r.get_u8().map_err(map_bin_err)? {
                0 => BlobClass::Data,
                1 => BlobClass::Index,
                other => {
                    return Err(PagerError::Protocol(format!(
                        "invalid BlobClass discriminant in PutMemfd: {other}"
                    )));
                }
            };
            let offset = r.get_u64().map_err(map_bin_err)?;
            let len = r.get_u64().map_err(map_bin_err)?;
            PagerRequest::PutMemfd { class, offset, len }
        }
        REQ_PEER_SERVE => {
            let transfer_key = read_str(&mut r, "peer.transfer_key")?;
            let total_len = r.get_u64().map_err(map_bin_err)?;
            PagerRequest::PeerServe {
                transfer_key,
                total_len,
            }
        }
        REQ_PEER_PULL => {
            let transfer_key = read_str(&mut r, "peer.transfer_key")?;
            let src_offset = r.get_u64().map_err(map_bin_err)?;
            let dst_offset = r.get_u64().map_err(map_bin_err)?;
            let len = r.get_u64().map_err(map_bin_err)?;
            PagerRequest::PeerPull {
                transfer_key,
                src_offset,
                dst_offset,
                len,
            }
        }
        REQ_PEER_RELEASE => {
            let transfer_key = read_str(&mut r, "peer.transfer_key")?;
            PagerRequest::PeerRelease { transfer_key }
        }
        REQ_VOLUME_RELAY => {
            let volume_id = r.get_u64().map_err(map_bin_err)?;
            let seq = r.get_u64().map_err(map_bin_err)?;
            let payload = r
                .get_len_prefixed_u32(MAX_VOLUME_RELAY_PAYLOAD)
                .map_err(map_bin_err)?
                .to_vec();
            PagerRequest::VolumeRelay {
                volume_id,
                seq,
                payload,
            }
        }
        REQ_HEAD_EXTERNAL => {
            let grant_id = r.get_u32().map_err(map_bin_err)?;
            let key = read_str(&mut r, "external.key")?;
            PagerRequest::HeadExternal { grant_id, key }
        }
        REQ_LIST_EXTERNAL => {
            let grant_id = r.get_u32().map_err(map_bin_err)?;
            let prefix = read_str(&mut r, "external.list.prefix")?;
            let delimiter = read_opt_str(&mut r, "external.list.delimiter")?;
            let continuation_token = read_opt_str(&mut r, "external.list.continuation_token")?;
            let max_keys = read_opt_u32(&mut r)?;
            PagerRequest::ListExternal {
                grant_id,
                prefix,
                delimiter,
                continuation_token,
                max_keys,
            }
        }
        REQ_PUT_EXTERNAL => {
            let grant_id = r.get_u32().map_err(map_bin_err)?;
            let key = read_str(&mut r, "external.key")?;
            let offset = r.get_u64().map_err(map_bin_err)?;
            let len = r.get_u64().map_err(map_bin_err)?;
            PagerRequest::PutExternal {
                grant_id,
                key,
                offset,
                len,
            }
        }
        REQ_DELETE_EXTERNAL => {
            let grant_id = r.get_u32().map_err(map_bin_err)?;
            let key = read_str(&mut r, "external.key")?;
            PagerRequest::DeleteExternal { grant_id, key }
        }
        other => {
            return Err(PagerError::Protocol(format!(
                "unknown pager request msg_type: {other}"
            )));
        }
    };

    if fd_count != request.expected_fd_count() {
        return Err(PagerError::Protocol(format!(
            "request fd_count mismatch: header declared {fd_count}, expected {}",
            request.expected_fd_count()
        )));
    }
    r.finish_exact().map_err(map_bin_err)?;

    Ok(RequestFrame {
        version,
        req_id,
        request,
    })
}

/// Encode a [`PagerResponse`] into a framed wire message at `version`.
pub fn encode_response(
    version: u16,
    req_id: u64,
    resp: &PagerResponse,
) -> Result<Vec<u8>, PagerError> {
    if !is_supported_proto_version(version) {
        return Err(PagerError::UnsupportedVersion {
            found: version,
            min: MIN_PAGER_PROTO_VERSION,
            max: PAGER_PROTO_VERSION,
        });
    }

    let mut buf = Vec::with_capacity(64);
    write_header(
        &mut buf,
        version,
        resp.msg_type(),
        resp.expected_fd_count(),
        req_id,
    );

    match resp {
        PagerResponse::HelloAck { negotiated_version } => {
            buf.extend_from_slice(&negotiated_version.to_le_bytes());
        }
        PagerResponse::Ok => {}
        PagerResponse::Resolved {
            present_offset,
            present_len,
            total_len,
        } => {
            buf.extend_from_slice(&present_offset.to_le_bytes());
            buf.extend_from_slice(&present_len.to_le_bytes());
            buf.extend_from_slice(&total_len.to_le_bytes());
        }
        PagerResponse::PutComplete { blob_id, meta } => {
            buf.extend_from_slice(&blob_id.to_bytes());
            buf.extend_from_slice(&meta.size.to_le_bytes());
            buf.extend_from_slice(&meta.last_written_unix_ms.to_le_bytes());
            match &meta.version_id {
                Some(vid) => {
                    buf.push(1);
                    write_str(&mut buf, vid, "blob_meta.version_id")?;
                }
                None => buf.push(0),
            }
        }
        PagerResponse::VolumeRelayReply { payload } => {
            if payload.len() > MAX_VOLUME_RELAY_PAYLOAD {
                return Err(PagerError::InvalidRequest(format!(
                    "volume relay reply length {} exceeds maximum {MAX_VOLUME_RELAY_PAYLOAD}",
                    payload.len()
                )));
            }
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(payload);
        }
        PagerResponse::NotPresent => {}
        PagerResponse::ExternalHead {
            size,
            pin,
            last_modified_unix_ms,
        } => {
            buf.extend_from_slice(&size.to_le_bytes());
            write_pin(&mut buf, pin)?;
            write_opt_u64(&mut buf, *last_modified_unix_ms);
        }
        PagerResponse::ExternalList { page } => {
            if page.entries.len() > MAX_EXTERNAL_LIST_ITEMS {
                return Err(PagerError::InvalidRequest(format!(
                    "external list entry count {} exceeds maximum {MAX_EXTERNAL_LIST_ITEMS}",
                    page.entries.len()
                )));
            }
            if page.common_prefixes.len() > MAX_EXTERNAL_LIST_ITEMS {
                return Err(PagerError::InvalidRequest(format!(
                    "external list common_prefixes count {} exceeds maximum {MAX_EXTERNAL_LIST_ITEMS}",
                    page.common_prefixes.len()
                )));
            }
            buf.push(u8::from(page.is_truncated));
            write_opt_str(
                &mut buf,
                page.next_continuation_token.as_deref(),
                "external.list.next_continuation_token",
            )?;
            buf.extend_from_slice(&(page.entries.len() as u32).to_le_bytes());
            for entry in &page.entries {
                write_str(&mut buf, &entry.key, "external.list.entry.key")?;
                buf.extend_from_slice(&entry.size.to_le_bytes());
                write_opt_str(&mut buf, entry.etag.as_deref(), "external.list.entry.etag")?;
                write_opt_u64(&mut buf, entry.last_modified_unix_ms);
            }
            buf.extend_from_slice(&(page.common_prefixes.len() as u32).to_le_bytes());
            for cp in &page.common_prefixes {
                write_str(&mut buf, cp, "external.list.common_prefix")?;
            }
            if buf.len() > DEFAULT_PAGER_MAX_MSG_LEN as usize {
                return Err(PagerError::InvalidRequest(format!(
                    "encoded ExternalList response ({} bytes) exceeds max frame size {DEFAULT_PAGER_MAX_MSG_LEN}; pass a smaller max_keys",
                    buf.len()
                )));
            }
        }
        PagerResponse::ExternalPutComplete { pin } => {
            write_pin(&mut buf, pin)?;
        }
        PagerResponse::Error { code, message } => {
            buf.extend_from_slice(&(*code as u16).to_le_bytes());
            let truncated = if message.len() > MAX_STRING_LEN {
                let mut end = MAX_STRING_LEN;
                while end > 0 && !message.is_char_boundary(end) {
                    end -= 1;
                }
                &message[..end]
            } else {
                message.as_str()
            };
            write_str(&mut buf, truncated, "error.message")?;
        }
    }

    Ok(buf)
}

/// Decode a framed [`PagerResponse`], strictly validating magic, version, fd count, bounds, and
/// absence of trailing bytes.
pub fn decode_response(bytes: &[u8]) -> Result<ResponseFrame, PagerError> {
    let mut r = BinReader::new(bytes);
    let (version, msg_type, fd_count, req_id) = read_header(&mut r)?;

    let response = match msg_type {
        RESP_HELLO_ACK => {
            let negotiated_version = r.get_u16().map_err(map_bin_err)?;
            PagerResponse::HelloAck { negotiated_version }
        }
        RESP_OK => PagerResponse::Ok,
        RESP_RESOLVED => {
            let present_offset = r.get_u64().map_err(map_bin_err)?;
            let present_len = r.get_u64().map_err(map_bin_err)?;
            let total_len = r.get_u64().map_err(map_bin_err)?;
            PagerResponse::Resolved {
                present_offset,
                present_len,
                total_len,
            }
        }
        RESP_PUT_COMPLETE => {
            let blob_id = read_blob_id(&mut r)?;
            let size = r.get_u64().map_err(map_bin_err)?;
            let last_written_unix_ms = r.get_u64().map_err(map_bin_err)?;
            let has_vid = r.get_u8().map_err(map_bin_err)?;
            let version_id = match has_vid {
                0 => None,
                1 => Some(read_str(&mut r, "blob_meta.version_id")?),
                other => {
                    return Err(PagerError::Protocol(format!(
                        "invalid version_id presence flag: {other}"
                    )));
                }
            };
            PagerResponse::PutComplete {
                blob_id,
                meta: BlobMeta {
                    size,
                    last_written_unix_ms,
                    version_id,
                },
            }
        }
        RESP_VOLUME_RELAY_REPLY => {
            let payload = r
                .get_len_prefixed_u32(MAX_VOLUME_RELAY_PAYLOAD)
                .map_err(map_bin_err)?
                .to_vec();
            PagerResponse::VolumeRelayReply { payload }
        }
        RESP_NOT_PRESENT => PagerResponse::NotPresent,
        RESP_EXTERNAL_HEAD => {
            let size = r.get_u64().map_err(map_bin_err)?;
            let pin = read_pin(&mut r)?;
            let last_modified_unix_ms = read_opt_u64(&mut r)?;
            PagerResponse::ExternalHead {
                size,
                pin,
                last_modified_unix_ms,
            }
        }
        RESP_EXTERNAL_LIST => {
            let is_truncated = match r.get_u8().map_err(map_bin_err)? {
                0 => false,
                1 => true,
                other => {
                    return Err(PagerError::Protocol(format!(
                        "invalid ExternalList is_truncated flag: {other}"
                    )));
                }
            };
            let next_continuation_token =
                read_opt_str(&mut r, "external.list.next_continuation_token")?;
            let entry_count = r.get_u32().map_err(map_bin_err)? as usize;
            if entry_count > MAX_EXTERNAL_LIST_ITEMS {
                return Err(PagerError::Protocol(format!(
                    "external list entry count {entry_count} exceeds maximum {MAX_EXTERNAL_LIST_ITEMS}"
                )));
            }
            let mut entries = Vec::with_capacity(entry_count.min(256));
            for _ in 0..entry_count {
                let key = read_str(&mut r, "external.list.entry.key")?;
                let size = r.get_u64().map_err(map_bin_err)?;
                let etag = read_opt_str(&mut r, "external.list.entry.etag")?;
                let last_modified_unix_ms = read_opt_u64(&mut r)?;
                entries.push(ExternalListEntry {
                    key,
                    size,
                    etag,
                    last_modified_unix_ms,
                });
            }
            let cp_count = r.get_u32().map_err(map_bin_err)? as usize;
            if cp_count > MAX_EXTERNAL_LIST_ITEMS {
                return Err(PagerError::Protocol(format!(
                    "external list common_prefixes count {cp_count} exceeds maximum {MAX_EXTERNAL_LIST_ITEMS}"
                )));
            }
            let mut common_prefixes = Vec::with_capacity(cp_count.min(256));
            for _ in 0..cp_count {
                common_prefixes.push(read_str(&mut r, "external.list.common_prefix")?);
            }
            PagerResponse::ExternalList {
                page: ExternalListPage {
                    entries,
                    common_prefixes,
                    next_continuation_token,
                    is_truncated,
                },
            }
        }
        RESP_EXTERNAL_PUT_COMPLETE => {
            let pin = read_pin(&mut r)?;
            PagerResponse::ExternalPutComplete { pin }
        }
        RESP_ERROR => {
            let raw_code = r.get_u16().map_err(map_bin_err)?;
            let code = ErrorCode::from_u16(raw_code).ok_or_else(|| {
                PagerError::Protocol(format!("unknown pager wire error code: {raw_code}"))
            })?;
            let message = read_str(&mut r, "error.message")?;
            PagerResponse::Error { code, message }
        }
        other => {
            return Err(PagerError::Protocol(format!(
                "unknown pager response msg_type: {other}"
            )));
        }
    };

    if fd_count != response.expected_fd_count() {
        return Err(PagerError::Protocol(format!(
            "response fd_count mismatch: header declared {fd_count}, expected {}",
            response.expected_fd_count()
        )));
    }
    r.finish_exact().map_err(map_bin_err)?;

    Ok(ResponseFrame {
        version,
        req_id,
        response,
    })
}

fn map_bin_err(err: BinError) -> PagerError {
    PagerError::Protocol(err.to_string())
}

fn write_header(buf: &mut Vec<u8>, version: u16, msg_type: u8, fd_count: u8, req_id: u64) {
    buf.extend_from_slice(&PAGER_PROTO_MAGIC);
    buf.extend_from_slice(&version.to_le_bytes());
    buf.push(msg_type);
    buf.push(fd_count);
    buf.extend_from_slice(&req_id.to_le_bytes());
}

fn read_header(r: &mut BinReader<'_>) -> Result<(u16, u8, u8, u64), PagerError> {
    if r.remaining() < PAGER_FRAME_HEADER_LEN {
        return Err(PagerError::Protocol(format!(
            "pager frame too short: expected at least {PAGER_FRAME_HEADER_LEN} bytes, got {}",
            r.remaining()
        )));
    }
    let magic = r.get_exact::<4>().map_err(map_bin_err)?;
    if magic != PAGER_PROTO_MAGIC {
        return Err(PagerError::Protocol(format!(
            "invalid pager frame magic: {magic:?}"
        )));
    }
    let version = r.get_u16().map_err(map_bin_err)?;
    if !is_supported_proto_version(version) {
        return Err(PagerError::UnsupportedVersion {
            found: version,
            min: MIN_PAGER_PROTO_VERSION,
            max: PAGER_PROTO_VERSION,
        });
    }
    let msg_type = r.get_u8().map_err(map_bin_err)?;
    let fd_count = r.get_u8().map_err(map_bin_err)?;
    let req_id = r.get_u64().map_err(map_bin_err)?;
    Ok((version, msg_type, fd_count, req_id))
}

fn write_str(buf: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), PagerError> {
    if s.len() > MAX_STRING_LEN {
        return Err(PagerError::InvalidRequest(format!(
            "{field} length {} exceeds maximum {MAX_STRING_LEN}",
            s.len()
        )));
    }
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

fn read_str(r: &mut BinReader<'_>, field: &'static str) -> Result<String, PagerError> {
    r.get_str_u32(MAX_STRING_LEN)
        .map(str::to_owned)
        .map_err(|err| PagerError::Protocol(format!("{field}: {err}")))
}

fn write_opt_str(
    buf: &mut Vec<u8>,
    opt: Option<&str>,
    field: &'static str,
) -> Result<(), PagerError> {
    match opt {
        Some(s) => {
            buf.push(1);
            write_str(buf, s, field)
        }
        None => {
            buf.push(0);
            Ok(())
        }
    }
}

fn read_opt_str(r: &mut BinReader<'_>, field: &'static str) -> Result<Option<String>, PagerError> {
    match r.get_u8().map_err(map_bin_err)? {
        0 => Ok(None),
        1 => Ok(Some(read_str(r, field)?)),
        other => Err(PagerError::Protocol(format!(
            "invalid {field} presence flag: {other}"
        ))),
    }
}

fn write_opt_u64(buf: &mut Vec<u8>, opt: Option<u64>) {
    match opt {
        Some(v) => {
            buf.push(1);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn read_opt_u64(r: &mut BinReader<'_>) -> Result<Option<u64>, PagerError> {
    match r.get_u8().map_err(map_bin_err)? {
        0 => Ok(None),
        1 => Ok(Some(r.get_u64().map_err(map_bin_err)?)),
        other => Err(PagerError::Protocol(format!(
            "invalid optional u64 presence flag: {other}"
        ))),
    }
}

fn write_opt_u32(buf: &mut Vec<u8>, opt: Option<u32>) {
    match opt {
        Some(v) => {
            buf.push(1);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn read_opt_u32(r: &mut BinReader<'_>) -> Result<Option<u32>, PagerError> {
    match r.get_u8().map_err(map_bin_err)? {
        0 => Ok(None),
        1 => Ok(Some(r.get_u32().map_err(map_bin_err)?)),
        other => Err(PagerError::Protocol(format!(
            "invalid optional u32 presence flag: {other}"
        ))),
    }
}

fn write_pin(buf: &mut Vec<u8>, pin: &ExternalPin) -> Result<(), PagerError> {
    match pin {
        ExternalPin::VersionId(v) => {
            buf.push(1);
            write_str(buf, v, "external.pin.version_id")
        }
        ExternalPin::Etag(e) => {
            buf.push(2);
            write_str(buf, e, "external.pin.etag")
        }
    }
}

fn read_pin(r: &mut BinReader<'_>) -> Result<ExternalPin, PagerError> {
    match r.get_u8().map_err(map_bin_err)? {
        1 => Ok(ExternalPin::VersionId(read_str(
            r,
            "external.pin.version_id",
        )?)),
        2 => Ok(ExternalPin::Etag(read_str(r, "external.pin.etag")?)),
        other => Err(PagerError::Protocol(format!(
            "invalid external pin discriminant: {other}"
        ))),
    }
}

fn read_blob_id(r: &mut BinReader<'_>) -> Result<BlobId, PagerError> {
    let raw = r.get_exact::<{ BlobId::WIRE_LEN }>().map_err(map_bin_err)?;
    let id = BlobId::from_bytes(raw);
    let _alg = id
        .tag
        .algorithm()
        .map_err(|e| PagerError::Protocol(format!("invalid BlobId tag: {e}")))?;
    Ok(id)
}

fn read_job_id(r: &mut BinReader<'_>) -> Result<JobId, PagerError> {
    let raw = r.get_exact::<{ JobId::WIRE_LEN }>().map_err(map_bin_err)?;
    Ok(JobId::from_le_bytes(raw))
}

#[cfg(test)]
#[path = "proto_test.rs"]
mod tests;
