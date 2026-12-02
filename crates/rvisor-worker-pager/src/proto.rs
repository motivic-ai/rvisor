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

use rvisor_blob::{BlobClass, BlobId, BlobMeta, ExternalPin};
use rvisor_protocol::JobId;

use crate::error::{ErrorCode, PagerError};

/// Magic bytes at the front of every pager IPC frame (`"RVPG"`).
pub const PAGER_PROTO_MAGIC: [u8; 4] = *b"RVPG";

/// Current pager IPC wire protocol version.
pub const PAGER_PROTO_VERSION: u16 = 2;

/// Oldest pager IPC wire protocol version supported for N / N-1 compatibility.
pub const MIN_PAGER_PROTO_VERSION: u16 = 1;

/// Minimum wire protocol version that supports [`PagerRequest::QueryBlobPresence`] and
/// [`PagerResponse::NotPresent`].
pub const QUERY_BLOB_PRESENCE_MIN_VERSION: u16 = 2;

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

// Response discriminants (128..=255)
const RESP_HELLO_ACK: u8 = 128;
const RESP_OK: u8 = 129;
const RESP_RESOLVED: u8 = 130;
const RESP_PUT_COMPLETE: u8 = 131;
const RESP_VOLUME_RELAY_REPLY: u8 = 132;
const RESP_NOT_PRESENT: u8 = 133;
const RESP_ERROR: u8 = 255;

/// Returns `true` if `version` is within the supported N / N-1 window.
pub const fn is_supported_proto_version(version: u16) -> bool {
    version >= MIN_PAGER_PROTO_VERSION && version <= PAGER_PROTO_VERSION
}

/// Negotiate the highest common protocol version between a server's `[server_min, server_max]`
/// window and a peer's `[peer_min, peer_max]` window.
pub fn negotiate_version_range(
    server_min: u16,
    server_max: u16,
    peer_min: u16,
    peer_max: u16,
) -> Result<u16, PagerError> {
    if peer_min > peer_max {
        return Err(PagerError::InvalidRequest(format!(
            "invalid peer version range: min {peer_min} > max {peer_max}"
        )));
    }
    let low = server_min.max(peer_min);
    let high = server_max.min(peer_max);
    if low > high {
        return Err(PagerError::UnsupportedVersion {
            found: peer_max,
            min: server_min,
            max: server_max,
        });
    }
    Ok(high)
}

/// Negotiate a protocol version against this build's supported window.
pub fn negotiate_version(peer_min: u16, peer_max: u16) -> Result<u16, PagerError> {
    negotiate_version_range(
        MIN_PAGER_PROTO_VERSION,
        PAGER_PROTO_VERSION,
        peer_min,
        peer_max,
    )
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
    /// `[offset, offset + len)` without triggering any upstream fetch (protocol version >= 2).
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
    /// Forward a shared-volume RPC payload through the worker-authenticated volume relay (M9 V8).
    VolumeRelay {
        volume_id: u64,
        seq: u64,
        payload: Vec<u8>,
    },
}

impl PagerRequest {
    /// Expected number of `SCM_RIGHTS` file descriptors accompanying this request.
    pub const fn expected_fd_count(&self) -> u8 {
        match self {
            Self::PutMemfd { .. } | Self::PeerServe { .. } | Self::PeerPull { .. } => 1,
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
    /// (protocol version >= 2; 0 accompanying file descriptors).
    NotPresent,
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
            if version < QUERY_BLOB_PRESENCE_MIN_VERSION {
                return Err(PagerError::UnsupportedVersion {
                    found: version,
                    min: QUERY_BLOB_PRESENCE_MIN_VERSION,
                    max: PAGER_PROTO_VERSION,
                });
            }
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
            match pin {
                ExternalPin::VersionId(v) => {
                    buf.push(1);
                    write_str(&mut buf, v, "external.pin.version_id")?;
                }
                ExternalPin::Etag(e) => {
                    buf.push(2);
                    write_str(&mut buf, e, "external.pin.etag")?;
                }
            }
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
    }

    Ok(buf)
}

/// Decode a framed [`PagerRequest`], strictly validating magic, version, fd count, bounds, and
/// absence of trailing bytes.
pub fn decode_request(bytes: &[u8]) -> Result<RequestFrame, PagerError> {
    let (version, msg_type, fd_count, req_id) = read_header(bytes)?;
    let mut cursor = PAGER_FRAME_HEADER_LEN;

    let request = match msg_type {
        REQ_HELLO => {
            let min_version = read_u16(bytes, &mut cursor)?;
            let max_version = read_u16(bytes, &mut cursor)?;
            let job_id = read_job_id(bytes, &mut cursor)?;
            PagerRequest::Hello {
                min_version,
                max_version,
                job_id,
            }
        }
        REQ_RESOLVE_BLOB => {
            let blob_id = read_blob_id(bytes, &mut cursor)?;
            let offset = read_u64(bytes, &mut cursor)?;
            let len = read_u64(bytes, &mut cursor)?;
            PagerRequest::ResolveBlob {
                blob_id,
                offset,
                len,
            }
        }
        REQ_QUERY_BLOB_PRESENCE => {
            if version < QUERY_BLOB_PRESENCE_MIN_VERSION {
                return Err(PagerError::UnsupportedVersion {
                    found: version,
                    min: QUERY_BLOB_PRESENCE_MIN_VERSION,
                    max: PAGER_PROTO_VERSION,
                });
            }
            let blob_id = read_blob_id(bytes, &mut cursor)?;
            let offset = read_u64(bytes, &mut cursor)?;
            let len = read_u64(bytes, &mut cursor)?;
            PagerRequest::QueryBlobPresence {
                blob_id,
                offset,
                len,
            }
        }
        REQ_RESOLVE_EXTERNAL => {
            let grant_id = read_u32(bytes, &mut cursor)?;
            let key = read_str(bytes, &mut cursor, "external.key")?;
            let pin_kind = read_u8(bytes, &mut cursor)?;
            let pin = match pin_kind {
                1 => {
                    ExternalPin::VersionId(read_str(bytes, &mut cursor, "external.pin.version_id")?)
                }
                2 => ExternalPin::Etag(read_str(bytes, &mut cursor, "external.pin.etag")?),
                other => {
                    return Err(PagerError::Protocol(format!(
                        "invalid external pin discriminant: {other}"
                    )));
                }
            };
            let offset = read_u64(bytes, &mut cursor)?;
            let len = read_u64(bytes, &mut cursor)?;
            PagerRequest::ResolveExternal {
                grant_id,
                key,
                pin,
                offset,
                len,
            }
        }
        REQ_UNPIN_BLOB => {
            let blob_id = read_blob_id(bytes, &mut cursor)?;
            PagerRequest::UnpinBlob { blob_id }
        }
        REQ_REDECLARE_PINS => {
            let count = read_u32(bytes, &mut cursor)? as usize;
            if count > MAX_REDECLARE_PINS {
                return Err(PagerError::Protocol(format!(
                    "redeclare_pins blob count {count} exceeds maximum {MAX_REDECLARE_PINS}"
                )));
            }
            let remaining = bytes.len() - cursor;
            if count.saturating_mul(BlobId::WIRE_LEN) > remaining {
                return Err(PagerError::Protocol(
                    "redeclare_pins frame truncated".into(),
                ));
            }
            let mut blobs = Vec::with_capacity(count);
            for _ in 0..count {
                blobs.push(read_blob_id(bytes, &mut cursor)?);
            }
            PagerRequest::RedeclarePins { blobs }
        }
        REQ_PREFETCH => {
            let count = read_u32(bytes, &mut cursor)? as usize;
            if count > MAX_PREFETCH_TARGETS {
                return Err(PagerError::Protocol(format!(
                    "prefetch target count {count} exceeds maximum {MAX_PREFETCH_TARGETS}"
                )));
            }
            let entry_len = BlobId::WIRE_LEN + 16;
            let remaining = bytes.len() - cursor;
            if count.saturating_mul(entry_len) > remaining {
                return Err(PagerError::Protocol("prefetch frame truncated".into()));
            }
            let mut targets = Vec::with_capacity(count);
            for _ in 0..count {
                let blob_id = read_blob_id(bytes, &mut cursor)?;
                let offset = read_u64(bytes, &mut cursor)?;
                let len = read_u64(bytes, &mut cursor)?;
                targets.push(PrefetchRange {
                    blob_id,
                    offset,
                    len,
                });
            }
            PagerRequest::Prefetch { targets }
        }
        REQ_PUT_MEMFD => {
            let class = match read_u8(bytes, &mut cursor)? {
                0 => BlobClass::Data,
                1 => BlobClass::Index,
                other => {
                    return Err(PagerError::Protocol(format!(
                        "invalid BlobClass discriminant in PutMemfd: {other}"
                    )));
                }
            };
            let offset = read_u64(bytes, &mut cursor)?;
            let len = read_u64(bytes, &mut cursor)?;
            PagerRequest::PutMemfd { class, offset, len }
        }
        REQ_PEER_SERVE => {
            let transfer_key = read_str(bytes, &mut cursor, "peer.transfer_key")?;
            let total_len = read_u64(bytes, &mut cursor)?;
            PagerRequest::PeerServe {
                transfer_key,
                total_len,
            }
        }
        REQ_PEER_PULL => {
            let transfer_key = read_str(bytes, &mut cursor, "peer.transfer_key")?;
            let src_offset = read_u64(bytes, &mut cursor)?;
            let dst_offset = read_u64(bytes, &mut cursor)?;
            let len = read_u64(bytes, &mut cursor)?;
            PagerRequest::PeerPull {
                transfer_key,
                src_offset,
                dst_offset,
                len,
            }
        }
        REQ_PEER_RELEASE => {
            let transfer_key = read_str(bytes, &mut cursor, "peer.transfer_key")?;
            PagerRequest::PeerRelease { transfer_key }
        }
        REQ_VOLUME_RELAY => {
            let volume_id = read_u64(bytes, &mut cursor)?;
            let seq = read_u64(bytes, &mut cursor)?;
            let payload_len = read_u32(bytes, &mut cursor)? as usize;
            if payload_len > MAX_VOLUME_RELAY_PAYLOAD {
                return Err(PagerError::Protocol(format!(
                    "volume relay payload length {payload_len} exceeds maximum {MAX_VOLUME_RELAY_PAYLOAD}"
                )));
            }
            let payload = read_bytes(bytes, &mut cursor, payload_len)?.to_vec();
            PagerRequest::VolumeRelay {
                volume_id,
                seq,
                payload,
            }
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
    if cursor != bytes.len() {
        return Err(PagerError::Protocol(format!(
            "request frame has {} trailing bytes",
            bytes.len() - cursor
        )));
    }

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
        PagerResponse::NotPresent => {
            if version < QUERY_BLOB_PRESENCE_MIN_VERSION {
                return Err(PagerError::UnsupportedVersion {
                    found: version,
                    min: QUERY_BLOB_PRESENCE_MIN_VERSION,
                    max: PAGER_PROTO_VERSION,
                });
            }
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
    let (version, msg_type, fd_count, req_id) = read_header(bytes)?;
    let mut cursor = PAGER_FRAME_HEADER_LEN;

    let response = match msg_type {
        RESP_HELLO_ACK => {
            let negotiated_version = read_u16(bytes, &mut cursor)?;
            PagerResponse::HelloAck { negotiated_version }
        }
        RESP_OK => PagerResponse::Ok,
        RESP_RESOLVED => {
            let present_offset = read_u64(bytes, &mut cursor)?;
            let present_len = read_u64(bytes, &mut cursor)?;
            let total_len = read_u64(bytes, &mut cursor)?;
            PagerResponse::Resolved {
                present_offset,
                present_len,
                total_len,
            }
        }
        RESP_PUT_COMPLETE => {
            let blob_id = read_blob_id(bytes, &mut cursor)?;
            let size = read_u64(bytes, &mut cursor)?;
            let last_written_unix_ms = read_u64(bytes, &mut cursor)?;
            let has_vid = read_u8(bytes, &mut cursor)?;
            let version_id = match has_vid {
                0 => None,
                1 => Some(read_str(bytes, &mut cursor, "blob_meta.version_id")?),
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
            let payload_len = read_u32(bytes, &mut cursor)? as usize;
            if payload_len > MAX_VOLUME_RELAY_PAYLOAD {
                return Err(PagerError::Protocol(format!(
                    "volume relay reply length {payload_len} exceeds maximum {MAX_VOLUME_RELAY_PAYLOAD}"
                )));
            }
            let payload = read_bytes(bytes, &mut cursor, payload_len)?.to_vec();
            PagerResponse::VolumeRelayReply { payload }
        }
        RESP_NOT_PRESENT => {
            if version < QUERY_BLOB_PRESENCE_MIN_VERSION {
                return Err(PagerError::UnsupportedVersion {
                    found: version,
                    min: QUERY_BLOB_PRESENCE_MIN_VERSION,
                    max: PAGER_PROTO_VERSION,
                });
            }
            PagerResponse::NotPresent
        }
        RESP_ERROR => {
            let raw_code = read_u16(bytes, &mut cursor)?;
            let code = ErrorCode::from_u16(raw_code).ok_or_else(|| {
                PagerError::Protocol(format!("unknown pager wire error code: {raw_code}"))
            })?;
            let message = read_str(bytes, &mut cursor, "error.message")?;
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
    if cursor != bytes.len() {
        return Err(PagerError::Protocol(format!(
            "response frame has {} trailing bytes",
            bytes.len() - cursor
        )));
    }

    Ok(ResponseFrame {
        version,
        req_id,
        response,
    })
}

fn write_header(buf: &mut Vec<u8>, version: u16, msg_type: u8, fd_count: u8, req_id: u64) {
    buf.extend_from_slice(&PAGER_PROTO_MAGIC);
    buf.extend_from_slice(&version.to_le_bytes());
    buf.push(msg_type);
    buf.push(fd_count);
    buf.extend_from_slice(&req_id.to_le_bytes());
}

fn read_header(bytes: &[u8]) -> Result<(u16, u8, u8, u64), PagerError> {
    if bytes.len() < PAGER_FRAME_HEADER_LEN {
        return Err(PagerError::Protocol(format!(
            "pager frame too short: expected at least {PAGER_FRAME_HEADER_LEN} bytes, got {}",
            bytes.len()
        )));
    }
    if bytes[0..4] != PAGER_PROTO_MAGIC {
        return Err(PagerError::Protocol(format!(
            "invalid pager frame magic: {:?}",
            &bytes[0..4]
        )));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if !is_supported_proto_version(version) {
        return Err(PagerError::UnsupportedVersion {
            found: version,
            min: MIN_PAGER_PROTO_VERSION,
            max: PAGER_PROTO_VERSION,
        });
    }
    let msg_type = bytes[6];
    let fd_count = bytes[7];
    let req_id = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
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

fn read_bytes<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8], PagerError> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| PagerError::Protocol("frame cursor overflow".into()))?;
    if end > bytes.len() {
        return Err(PagerError::Protocol(format!(
            "frame truncated: needed {end} bytes, got {}",
            bytes.len()
        )));
    }
    let slice = &bytes[*cursor..end];
    *cursor = end;
    Ok(slice)
}

fn read_u8(bytes: &[u8], cursor: &mut usize) -> Result<u8, PagerError> {
    Ok(read_bytes(bytes, cursor, 1)?[0])
}

fn read_u16(bytes: &[u8], cursor: &mut usize) -> Result<u16, PagerError> {
    let b = read_bytes(bytes, cursor, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, PagerError> {
    let b = read_bytes(bytes, cursor, 4)?;
    Ok(u32::from_le_bytes(b.try_into().expect("4 bytes")))
}

fn read_u64(bytes: &[u8], cursor: &mut usize) -> Result<u64, PagerError> {
    let b = read_bytes(bytes, cursor, 8)?;
    Ok(u64::from_le_bytes(b.try_into().expect("8 bytes")))
}

fn read_str(bytes: &[u8], cursor: &mut usize, field: &'static str) -> Result<String, PagerError> {
    let len = read_u32(bytes, cursor)? as usize;
    if len > MAX_STRING_LEN {
        return Err(PagerError::Protocol(format!(
            "{field} length {len} exceeds maximum {MAX_STRING_LEN}"
        )));
    }
    let raw = read_bytes(bytes, cursor, len)?;
    let s = std::str::from_utf8(raw)
        .map_err(|_| PagerError::Protocol(format!("invalid UTF-8 in {field}")))?;
    Ok(s.to_owned())
}

fn read_blob_id(bytes: &[u8], cursor: &mut usize) -> Result<BlobId, PagerError> {
    let raw: [u8; BlobId::WIRE_LEN] = read_bytes(bytes, cursor, BlobId::WIRE_LEN)?
        .try_into()
        .expect("BlobId::WIRE_LEN");
    let id = BlobId::from_bytes(raw);
    let _alg = id
        .tag
        .algorithm()
        .map_err(|e| PagerError::Protocol(format!("invalid BlobId tag: {e}")))?;
    Ok(id)
}

fn read_job_id(bytes: &[u8], cursor: &mut usize) -> Result<JobId, PagerError> {
    let raw: [u8; JobId::WIRE_LEN] = read_bytes(bytes, cursor, JobId::WIRE_LEN)?
        .try_into()
        .expect("JobId::WIRE_LEN");
    Ok(JobId::from_le_bytes(raw))
}

#[cfg(test)]
mod tests {
    use rvisor_blob::{hash_data, hash_index};

    use super::*;

    #[test]
    fn roundtrip_all_requests_and_responses() {
        let data_id = hash_data(b"hello pager");
        let idx_id = hash_index(b"index payload");
        let job = JobId::new(7, 42);

        let requests = [
            PagerRequest::Hello {
                min_version: 1,
                max_version: 1,
                job_id: job,
            },
            PagerRequest::ResolveBlob {
                blob_id: data_id,
                offset: 4096,
                len: 65536,
            },
            PagerRequest::QueryBlobPresence {
                blob_id: data_id,
                offset: 8192,
                len: 262_144,
            },
            PagerRequest::ResolveExternal {
                grant_id: 9,
                key: "datasets/train.bin".into(),
                pin: ExternalPin::Etag("abc123".into()),
                offset: 0,
                len: 262_144,
            },
            PagerRequest::ResolveExternal {
                grant_id: 10,
                key: "weights/v2.safetensors".into(),
                pin: ExternalPin::VersionId("v17".into()),
                offset: 1024,
                len: 4096,
            },
            PagerRequest::UnpinBlob { blob_id: data_id },
            PagerRequest::RedeclarePins {
                blobs: vec![data_id, idx_id],
            },
            PagerRequest::Prefetch {
                targets: vec![
                    PrefetchRange {
                        blob_id: data_id,
                        offset: 0,
                        len: 4096,
                    },
                    PrefetchRange {
                        blob_id: idx_id,
                        offset: 4096,
                        len: 8192,
                    },
                ],
            },
            PagerRequest::PutMemfd {
                class: BlobClass::Data,
                offset: 128,
                len: 65_536,
            },
            PagerRequest::PeerServe {
                transfer_key: "mig-1-epoch-2".into(),
                total_len: 1_048_576,
            },
            PagerRequest::PeerPull {
                transfer_key: "mig-1-epoch-2".into(),
                src_offset: 4096,
                dst_offset: 8192,
                len: 4096,
            },
            PagerRequest::PeerRelease {
                transfer_key: "mig-1-epoch-2".into(),
            },
            PagerRequest::VolumeRelay {
                volume_id: 99,
                seq: 1234,
                payload: vec![1, 2, 3, 4, 5],
            },
        ];

        for (i, req) in requests.iter().enumerate() {
            let encoded = encode_request(PAGER_PROTO_VERSION, i as u64 + 1, req).unwrap();
            let decoded = decode_request(&encoded).unwrap();
            assert_eq!(decoded.version, PAGER_PROTO_VERSION);
            assert_eq!(decoded.req_id, i as u64 + 1);
            assert_eq!(&decoded.request, req);
        }

        let responses = [
            PagerResponse::HelloAck {
                negotiated_version: 1,
            },
            PagerResponse::Ok,
            PagerResponse::Resolved {
                present_offset: 0,
                present_len: 262_144,
                total_len: 1_048_576,
            },
            PagerResponse::PutComplete {
                blob_id: data_id,
                meta: BlobMeta {
                    size: 11,
                    last_written_unix_ms: 1_700_000_000_000,
                    version_id: Some("v1".into()),
                },
            },
            PagerResponse::PutComplete {
                blob_id: idx_id,
                meta: BlobMeta {
                    size: 13,
                    last_written_unix_ms: 1_700_000_000_001,
                    version_id: None,
                },
            },
            PagerResponse::VolumeRelayReply {
                payload: vec![9, 8, 7],
            },
            PagerResponse::NotPresent,
            PagerResponse::Error {
                code: ErrorCode::Unauthorized,
                message: "grant denied".into(),
            },
            PagerResponse::Error {
                code: ErrorCode::QuotaExceeded,
                message: "past the job bound".into(),
            },
        ];

        for (i, resp) in responses.iter().enumerate() {
            let encoded = encode_response(PAGER_PROTO_VERSION, i as u64 + 100, resp).unwrap();
            let decoded = decode_response(&encoded).unwrap();
            assert_eq!(decoded.version, PAGER_PROTO_VERSION);
            assert_eq!(decoded.req_id, i as u64 + 100);
            assert_eq!(&decoded.response, resp);
        }
    }

    #[test]
    fn version_negotiation_n_and_n_minus_1() {
        assert_eq!(negotiate_version(1, 1).unwrap(), 1);
        assert_eq!(negotiate_version(1, 2).unwrap(), 2);
        assert_eq!(negotiate_version(2, 3).unwrap(), 2);
        assert!(matches!(
            negotiate_version(3, 4),
            Err(PagerError::UnsupportedVersion {
                found: 4,
                min: 1,
                max: 2
            })
        ));
        assert!(matches!(
            negotiate_version(3, 1),
            Err(PagerError::InvalidRequest(_))
        ));
        // Simulated N=2, N-1=1 server negotiating with N=1 and N=2 clients.
        assert_eq!(negotiate_version_range(1, 2, 1, 1).unwrap(), 1);
        assert_eq!(negotiate_version_range(1, 2, 1, 2).unwrap(), 2);
        assert_eq!(negotiate_version_range(1, 2, 2, 3).unwrap(), 2);
        assert!(matches!(
            negotiate_version_range(1, 2, 3, 4),
            Err(PagerError::UnsupportedVersion { .. })
        ));
    }

    #[test]
    fn query_blob_presence_requires_v2() {
        let req = PagerRequest::QueryBlobPresence {
            blob_id: hash_data(b"v2-only"),
            offset: 0,
            len: 4096,
        };
        assert!(matches!(
            encode_request(1, 1, &req),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));
        let mut v2_req = encode_request(2, 1, &req).unwrap();
        v2_req[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            decode_request(&v2_req),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));

        assert!(matches!(
            encode_response(1, 1, &PagerResponse::NotPresent),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));
        let mut v2_resp = encode_response(2, 1, &PagerResponse::NotPresent).unwrap();
        v2_resp[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            decode_response(&v2_resp),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));
    }

    #[test]
    fn rejects_corrupt_and_trailing_frames() {
        let mut raw = encode_request(
            PAGER_PROTO_VERSION,
            7,
            &PagerRequest::UnpinBlob {
                blob_id: hash_data(b"x"),
            },
        )
        .unwrap();
        // Trailing byte
        raw.push(0xFF);
        assert!(decode_request(&raw).is_err());
        raw.pop();

        // Wrong fd_count in header
        let mut bad_fd = raw.clone();
        bad_fd[7] = 1;
        assert!(decode_request(&bad_fd).is_err());

        // Unsupported version in header
        let mut bad_ver = raw.clone();
        bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
        assert!(matches!(
            decode_request(&bad_ver),
            Err(PagerError::UnsupportedVersion { found: 99, .. })
        ));

        // Bad magic
        let mut bad_magic = raw;
        bad_magic[0] = b'X';
        assert!(decode_request(&bad_magic).is_err());
    }
}
