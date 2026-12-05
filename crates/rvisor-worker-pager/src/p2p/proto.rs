//! Canonical `"RVPS"` v1 binary wire protocol for P2P chunk serving and AZ peer tracking.
//!
//! Frame layout:
//! ```text
//! [0..4]   magic = b"RVPS"
//! [4..6]   version = 1u16 (LE)
//! [6]      msg_type (u8)
//! [7]      flags (u8, must be 0)
//! [8..]    message body encoded via `rvisor_common::bin`
//! ```

use rvisor_blob::BlobId;
use rvisor_common::bin::{BinReader, BinWriter};

use super::{ChunkKey, ChunkPeerPlan, P2pError, PeerEndpoint};

/// Magic bytes prefixing every RVisor P2P Seeding (`"RVPS"`) frame.
pub const P2P_PROTO_MAGIC: [u8; 4] = *b"RVPS";

/// Current `"RVPS"` wire protocol version.
pub const P2P_PROTO_VERSION: u16 = 1;

/// Fixed 8-byte header size (`magic[4] || version[2] || msg_type[1] || flags[1]`).
pub const P2P_HEADER_LEN: usize = 8;

/// Maximum encoded frame size in bytes (16 MiB).
pub const MAX_P2P_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of chunks in a single `Announce` or `Withdraw` request.
pub const MAX_ANNOUNCE_CHUNKS: usize = 4096;

/// Maximum number of chunks in a single `Lookup` request or response.
pub const MAX_LOOKUP_CHUNKS: usize = 4096;

/// Maximum number of candidate peers returned per chunk in `LookupResult`.
pub const MAX_PEERS_PER_CHUNK: usize = 64;

/// Maximum byte length of string identifiers (`az`, `peer_id`, `addr`).
pub const MAX_ID_BYTES: usize = 128;

/// Maximum byte length of error strings in wire responses.
pub const MAX_ERROR_MSG_BYTES: usize = 1024;

// Chunk server request / response message types.
const MSG_CHUNK_REQ_GET_BLOB: u8 = 1;
const MSG_CHUNK_REQ_GET_CHUNK: u8 = 2;

const MSG_CHUNK_RESP_DATA: u8 = 10;
const MSG_CHUNK_RESP_NOT_FOUND: u8 = 11;
const MSG_CHUNK_RESP_ERROR: u8 = 12;

// AZ tracker request / response message types.
const MSG_TRACKER_REQ_ANNOUNCE: u8 = 20;
const MSG_TRACKER_REQ_WITHDRAW: u8 = 21;
const MSG_TRACKER_REQ_HEARTBEAT: u8 = 22;
const MSG_TRACKER_REQ_LOOKUP: u8 = 23;

const MSG_TRACKER_RESP_ACK: u8 = 30;
const MSG_TRACKER_RESP_LOOKUP_RESULT: u8 = 31;
const MSG_TRACKER_RESP_ERROR: u8 = 32;

/// Request sent to a worker's [`crate::p2p::ChunkSeederServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChunkRequest {
    /// Fetch the entire content-addressed blob.
    GetBlob { blob_id: BlobId },
    /// Fetch a byte range of a specific fetch unit.
    GetChunk {
        blob_id: BlobId,
        unit_idx: u32,
        offset: u64,
        len: u32,
    },
}

/// Response returned by a worker's [`crate::p2p::ChunkSeederServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChunkResponse {
    /// Verified cached payload bytes along with total blob length.
    Data { bytes: Vec<u8>, total_len: u64 },
    /// Chunk or blob is not currently present in the peer's local cache.
    NotFound,
    /// Structured server-side error.
    Error(String),
}

/// Request sent to an [`crate::p2p::AzTrackerServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrackerRequest {
    /// Register/refresh a peer and announce newly held chunks in `az`.
    Announce {
        az: String,
        peer: PeerEndpoint,
        chunks: Vec<ChunkKey>,
        ttl_ms: u64,
    },
    /// Withdraw evicted or dropped chunks for `peer_id` in `az`.
    Withdraw {
        az: String,
        peer_id: String,
        chunks: Vec<ChunkKey>,
    },
    /// Refresh liveness TTL for `peer_id` in `az`.
    Heartbeat {
        az: String,
        peer_id: String,
        ttl_ms: u64,
    },
    /// Look up active peers in `az` holding `chunks`, ordered rarest-first.
    Lookup {
        az: String,
        chunks: Vec<ChunkKey>,
        exclude_peer: Option<String>,
        max_peers_per_chunk: u16,
    },
}

/// Response returned by an [`crate::p2p::AzTrackerServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrackerResponse {
    /// Mutation succeeded.
    Ack,
    /// Rarest-first chunk-to-peer plan for the requested batch.
    LookupResult { plan: Vec<ChunkPeerPlan> },
    /// Structured tracker error.
    Error(String),
}

fn write_header(w: &mut BinWriter, msg_type: u8) {
    w.put_bytes(&P2P_PROTO_MAGIC);
    w.put_u16(P2P_PROTO_VERSION);
    w.put_u8(msg_type);
    w.put_u8(0); // reserved flags
}

fn read_header(r: &mut BinReader<'_>) -> Result<u8, P2pError> {
    let magic = r.get_exact::<4>()?;
    if magic != P2P_PROTO_MAGIC {
        return Err(P2pError::Protocol(format!(
            "invalid RVPS magic: expected {P2P_PROTO_MAGIC:?}, got {magic:?}"
        )));
    }
    let version = r.get_u16()?;
    if version != P2P_PROTO_VERSION {
        return Err(P2pError::UnsupportedVersion {
            found: version,
            expected: P2P_PROTO_VERSION,
        });
    }
    let msg_type = r.get_u8()?;
    let flags = r.get_u8()?;
    if flags != 0 {
        return Err(P2pError::Protocol(format!(
            "non-zero RVPS flags byte: {flags:#x}"
        )));
    }
    Ok(msg_type)
}

fn check_frame_len(len: usize) -> Result<(), P2pError> {
    if len > MAX_P2P_FRAME_BYTES {
        return Err(P2pError::Protocol(format!(
            "RVPS frame length {len} exceeds maximum {MAX_P2P_FRAME_BYTES}"
        )));
    }
    Ok(())
}

fn validate_id(field: &str, value: &str) -> Result<(), P2pError> {
    if value.is_empty() {
        return Err(P2pError::Protocol(format!("{field} must not be empty")));
    }
    if value.len() > MAX_ID_BYTES {
        return Err(P2pError::Protocol(format!(
            "{field} length {} exceeds maximum {MAX_ID_BYTES}",
            value.len()
        )));
    }
    Ok(())
}

fn write_blob_id(w: &mut BinWriter, id: &BlobId) {
    w.put_bytes(&id.to_bytes());
}

fn read_blob_id(r: &mut BinReader<'_>) -> Result<BlobId, P2pError> {
    let raw = r.get_exact::<{ BlobId::WIRE_LEN }>()?;
    Ok(BlobId::from_bytes(raw))
}

fn write_chunk_key(w: &mut BinWriter, key: &ChunkKey) {
    write_blob_id(w, &key.blob_id);
    w.put_u32(key.unit_idx);
}

fn read_chunk_key(r: &mut BinReader<'_>) -> Result<ChunkKey, P2pError> {
    let blob_id = read_blob_id(r)?;
    let unit_idx = r.get_u32()?;
    Ok(ChunkKey { blob_id, unit_idx })
}

fn write_peer_endpoint(w: &mut BinWriter, peer: &PeerEndpoint) -> Result<(), P2pError> {
    validate_id("peer_id", &peer.peer_id)?;
    validate_id("addr", &peer.addr)?;
    w.put_str_u16(&peer.peer_id)?;
    w.put_str_u16(&peer.addr)?;
    Ok(())
}

fn read_peer_endpoint(r: &mut BinReader<'_>) -> Result<PeerEndpoint, P2pError> {
    let peer_id = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
    let addr = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
    validate_id("peer_id", &peer_id)?;
    validate_id("addr", &addr)?;
    Ok(PeerEndpoint { peer_id, addr })
}

fn write_error_msg(w: &mut BinWriter, msg: &str) -> Result<(), P2pError> {
    let truncated = if msg.len() > MAX_ERROR_MSG_BYTES {
        let mut end = MAX_ERROR_MSG_BYTES;
        while !msg.is_char_boundary(end) {
            end -= 1;
        }
        &msg[..end]
    } else {
        msg
    };
    w.put_str_u16(truncated)?;
    Ok(())
}

/// Encode a [`ChunkRequest`] into an `"RVPS"` v1 binary frame.
pub fn encode_chunk_request(req: &ChunkRequest) -> Result<Vec<u8>, P2pError> {
    let mut w = BinWriter::with_capacity(64);
    match req {
        ChunkRequest::GetBlob { blob_id } => {
            write_header(&mut w, MSG_CHUNK_REQ_GET_BLOB);
            write_blob_id(&mut w, blob_id);
        }
        ChunkRequest::GetChunk {
            blob_id,
            unit_idx,
            offset,
            len,
        } => {
            write_header(&mut w, MSG_CHUNK_REQ_GET_CHUNK);
            write_blob_id(&mut w, blob_id);
            w.put_u32(*unit_idx);
            w.put_u64(*offset);
            w.put_u32(*len);
        }
    }
    let out = w.into_vec();
    check_frame_len(out.len())?;
    Ok(out)
}

/// Decode an `"RVPS"` v1 binary frame into a [`ChunkRequest`].
pub fn decode_chunk_request(bytes: &[u8]) -> Result<ChunkRequest, P2pError> {
    check_frame_len(bytes.len())?;
    let mut r = BinReader::new(bytes);
    let msg_type = read_header(&mut r)?;
    let req = match msg_type {
        MSG_CHUNK_REQ_GET_BLOB => {
            let blob_id = read_blob_id(&mut r)?;
            ChunkRequest::GetBlob { blob_id }
        }
        MSG_CHUNK_REQ_GET_CHUNK => {
            let blob_id = read_blob_id(&mut r)?;
            let unit_idx = r.get_u32()?;
            let offset = r.get_u64()?;
            let len = r.get_u32()?;
            ChunkRequest::GetChunk {
                blob_id,
                unit_idx,
                offset,
                len,
            }
        }
        other => {
            return Err(P2pError::Protocol(format!(
                "unexpected ChunkRequest msg_type {other}"
            )));
        }
    };
    r.finish_exact()?;
    Ok(req)
}

/// Encode a [`ChunkResponse`] into an `"RVPS"` v1 binary frame.
pub fn encode_chunk_response(resp: &ChunkResponse) -> Result<Vec<u8>, P2pError> {
    let cap = match resp {
        ChunkResponse::Data { bytes, .. } => P2P_HEADER_LEN + 12 + bytes.len(),
        ChunkResponse::NotFound => P2P_HEADER_LEN,
        ChunkResponse::Error(msg) => P2P_HEADER_LEN + 2 + msg.len().min(MAX_ERROR_MSG_BYTES),
    };
    check_frame_len(cap)?;
    let mut w = BinWriter::with_capacity(cap);
    match resp {
        ChunkResponse::Data { bytes, total_len } => {
            write_header(&mut w, MSG_CHUNK_RESP_DATA);
            w.put_u64(*total_len);
            w.put_len_prefixed_u32(bytes)?;
        }
        ChunkResponse::NotFound => {
            write_header(&mut w, MSG_CHUNK_RESP_NOT_FOUND);
        }
        ChunkResponse::Error(msg) => {
            write_header(&mut w, MSG_CHUNK_RESP_ERROR);
            write_error_msg(&mut w, msg)?;
        }
    }
    let out = w.into_vec();
    check_frame_len(out.len())?;
    Ok(out)
}

/// Decode an `"RVPS"` v1 binary frame into a [`ChunkResponse`].
pub fn decode_chunk_response(bytes: &[u8]) -> Result<ChunkResponse, P2pError> {
    check_frame_len(bytes.len())?;
    let mut r = BinReader::new(bytes);
    let msg_type = read_header(&mut r)?;
    let resp = match msg_type {
        MSG_CHUNK_RESP_DATA => {
            let total_len = r.get_u64()?;
            let max_payload = MAX_P2P_FRAME_BYTES - P2P_HEADER_LEN - 12;
            let payload = r.get_len_prefixed_u32(max_payload)?.to_vec();
            ChunkResponse::Data {
                bytes: payload,
                total_len,
            }
        }
        MSG_CHUNK_RESP_NOT_FOUND => ChunkResponse::NotFound,
        MSG_CHUNK_RESP_ERROR => {
            let msg = r.get_str_u16(MAX_ERROR_MSG_BYTES)?.to_owned();
            ChunkResponse::Error(msg)
        }
        other => {
            return Err(P2pError::Protocol(format!(
                "unexpected ChunkResponse msg_type {other}"
            )));
        }
    };
    r.finish_exact()?;
    Ok(resp)
}

/// Encode a [`TrackerRequest`] into an `"RVPS"` v1 binary frame.
pub fn encode_tracker_request(req: &TrackerRequest) -> Result<Vec<u8>, P2pError> {
    let mut w = BinWriter::with_capacity(128);
    match req {
        TrackerRequest::Announce {
            az,
            peer,
            chunks,
            ttl_ms,
        } => {
            validate_id("az", az)?;
            if chunks.len() > MAX_ANNOUNCE_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "announce chunks count {} exceeds maximum {MAX_ANNOUNCE_CHUNKS}",
                    chunks.len()
                )));
            }
            write_header(&mut w, MSG_TRACKER_REQ_ANNOUNCE);
            w.put_str_u16(az)?;
            write_peer_endpoint(&mut w, peer)?;
            w.put_u64(*ttl_ms);
            w.put_u32(chunks.len() as u32);
            for key in chunks {
                write_chunk_key(&mut w, key);
            }
        }
        TrackerRequest::Withdraw {
            az,
            peer_id,
            chunks,
        } => {
            validate_id("az", az)?;
            validate_id("peer_id", peer_id)?;
            if chunks.len() > MAX_ANNOUNCE_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "withdraw chunks count {} exceeds maximum {MAX_ANNOUNCE_CHUNKS}",
                    chunks.len()
                )));
            }
            write_header(&mut w, MSG_TRACKER_REQ_WITHDRAW);
            w.put_str_u16(az)?;
            w.put_str_u16(peer_id)?;
            w.put_u32(chunks.len() as u32);
            for key in chunks {
                write_chunk_key(&mut w, key);
            }
        }
        TrackerRequest::Heartbeat {
            az,
            peer_id,
            ttl_ms,
        } => {
            validate_id("az", az)?;
            validate_id("peer_id", peer_id)?;
            write_header(&mut w, MSG_TRACKER_REQ_HEARTBEAT);
            w.put_str_u16(az)?;
            w.put_str_u16(peer_id)?;
            w.put_u64(*ttl_ms);
        }
        TrackerRequest::Lookup {
            az,
            chunks,
            exclude_peer,
            max_peers_per_chunk,
        } => {
            validate_id("az", az)?;
            if let Some(excl) = exclude_peer {
                validate_id("exclude_peer", excl)?;
            }
            if chunks.len() > MAX_LOOKUP_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "lookup chunks count {} exceeds maximum {MAX_LOOKUP_CHUNKS}",
                    chunks.len()
                )));
            }
            if usize::from(*max_peers_per_chunk) > MAX_PEERS_PER_CHUNK {
                return Err(P2pError::Protocol(format!(
                    "max_peers_per_chunk {max_peers_per_chunk} exceeds maximum {MAX_PEERS_PER_CHUNK}"
                )));
            }
            write_header(&mut w, MSG_TRACKER_REQ_LOOKUP);
            w.put_str_u16(az)?;
            match exclude_peer {
                Some(excl) => {
                    w.put_bool(true);
                    w.put_str_u16(excl)?;
                }
                None => w.put_bool(false),
            }
            w.put_u16(*max_peers_per_chunk);
            w.put_u32(chunks.len() as u32);
            for key in chunks {
                write_chunk_key(&mut w, key);
            }
        }
    }
    let out = w.into_vec();
    check_frame_len(out.len())?;
    Ok(out)
}

/// Decode an `"RVPS"` v1 binary frame into a [`TrackerRequest`].
pub fn decode_tracker_request(bytes: &[u8]) -> Result<TrackerRequest, P2pError> {
    check_frame_len(bytes.len())?;
    let mut r = BinReader::new(bytes);
    let msg_type = read_header(&mut r)?;
    let req = match msg_type {
        MSG_TRACKER_REQ_ANNOUNCE => {
            let az = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
            validate_id("az", &az)?;
            let peer = read_peer_endpoint(&mut r)?;
            let ttl_ms = r.get_u64()?;
            let count = r.get_u32()? as usize;
            if count > MAX_ANNOUNCE_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "announce chunks count {count} exceeds maximum {MAX_ANNOUNCE_CHUNKS}"
                )));
            }
            let mut chunks = Vec::with_capacity(count);
            for _ in 0..count {
                chunks.push(read_chunk_key(&mut r)?);
            }
            TrackerRequest::Announce {
                az,
                peer,
                chunks,
                ttl_ms,
            }
        }
        MSG_TRACKER_REQ_WITHDRAW => {
            let az = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
            validate_id("az", &az)?;
            let peer_id = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
            validate_id("peer_id", &peer_id)?;
            let count = r.get_u32()? as usize;
            if count > MAX_ANNOUNCE_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "withdraw chunks count {count} exceeds maximum {MAX_ANNOUNCE_CHUNKS}"
                )));
            }
            let mut chunks = Vec::with_capacity(count);
            for _ in 0..count {
                chunks.push(read_chunk_key(&mut r)?);
            }
            TrackerRequest::Withdraw {
                az,
                peer_id,
                chunks,
            }
        }
        MSG_TRACKER_REQ_HEARTBEAT => {
            let az = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
            validate_id("az", &az)?;
            let peer_id = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
            validate_id("peer_id", &peer_id)?;
            let ttl_ms = r.get_u64()?;
            TrackerRequest::Heartbeat {
                az,
                peer_id,
                ttl_ms,
            }
        }
        MSG_TRACKER_REQ_LOOKUP => {
            let az = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
            validate_id("az", &az)?;
            let exclude_peer = if r.get_bool()? {
                let s = r.get_str_u16(MAX_ID_BYTES)?.to_owned();
                validate_id("exclude_peer", &s)?;
                Some(s)
            } else {
                None
            };
            let max_peers_per_chunk = r.get_u16()?;
            if usize::from(max_peers_per_chunk) > MAX_PEERS_PER_CHUNK {
                return Err(P2pError::Protocol(format!(
                    "max_peers_per_chunk {max_peers_per_chunk} exceeds maximum {MAX_PEERS_PER_CHUNK}"
                )));
            }
            let count = r.get_u32()? as usize;
            if count > MAX_LOOKUP_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "lookup chunks count {count} exceeds maximum {MAX_LOOKUP_CHUNKS}"
                )));
            }
            let mut chunks = Vec::with_capacity(count);
            for _ in 0..count {
                chunks.push(read_chunk_key(&mut r)?);
            }
            TrackerRequest::Lookup {
                az,
                chunks,
                exclude_peer,
                max_peers_per_chunk,
            }
        }
        other => {
            return Err(P2pError::Protocol(format!(
                "unexpected TrackerRequest msg_type {other}"
            )));
        }
    };
    r.finish_exact()?;
    Ok(req)
}

/// Encode a [`TrackerResponse`] into an `"RVPS"` v1 binary frame.
pub fn encode_tracker_response(resp: &TrackerResponse) -> Result<Vec<u8>, P2pError> {
    let mut w = BinWriter::with_capacity(128);
    match resp {
        TrackerResponse::Ack => {
            write_header(&mut w, MSG_TRACKER_RESP_ACK);
        }
        TrackerResponse::LookupResult { plan } => {
            if plan.len() > MAX_LOOKUP_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "lookup plan length {} exceeds maximum {MAX_LOOKUP_CHUNKS}",
                    plan.len()
                )));
            }
            write_header(&mut w, MSG_TRACKER_RESP_LOOKUP_RESULT);
            w.put_u32(plan.len() as u32);
            for item in plan {
                if item.peers.len() > MAX_PEERS_PER_CHUNK {
                    return Err(P2pError::Protocol(format!(
                        "chunk peers length {} exceeds maximum {MAX_PEERS_PER_CHUNK}",
                        item.peers.len()
                    )));
                }
                write_chunk_key(&mut w, &item.chunk);
                w.put_u32(item.seeder_count);
                w.put_u16(item.peers.len() as u16);
                for peer in &item.peers {
                    write_peer_endpoint(&mut w, peer)?;
                }
            }
        }
        TrackerResponse::Error(msg) => {
            write_header(&mut w, MSG_TRACKER_RESP_ERROR);
            write_error_msg(&mut w, msg)?;
        }
    }
    let out = w.into_vec();
    check_frame_len(out.len())?;
    Ok(out)
}

/// Decode an `"RVPS"` v1 binary frame into a [`TrackerResponse`].
pub fn decode_tracker_response(bytes: &[u8]) -> Result<TrackerResponse, P2pError> {
    check_frame_len(bytes.len())?;
    let mut r = BinReader::new(bytes);
    let msg_type = read_header(&mut r)?;
    let resp = match msg_type {
        MSG_TRACKER_RESP_ACK => TrackerResponse::Ack,
        MSG_TRACKER_RESP_LOOKUP_RESULT => {
            let count = r.get_u32()? as usize;
            if count > MAX_LOOKUP_CHUNKS {
                return Err(P2pError::Protocol(format!(
                    "lookup plan length {count} exceeds maximum {MAX_LOOKUP_CHUNKS}"
                )));
            }
            let mut plan = Vec::with_capacity(count);
            for _ in 0..count {
                let chunk = read_chunk_key(&mut r)?;
                let seeder_count = r.get_u32()?;
                let peer_count = r.get_u16()? as usize;
                if peer_count > MAX_PEERS_PER_CHUNK {
                    return Err(P2pError::Protocol(format!(
                        "chunk peers length {peer_count} exceeds maximum {MAX_PEERS_PER_CHUNK}"
                    )));
                }
                let mut peers = Vec::with_capacity(peer_count);
                for _ in 0..peer_count {
                    peers.push(read_peer_endpoint(&mut r)?);
                }
                plan.push(ChunkPeerPlan {
                    chunk,
                    seeder_count,
                    peers,
                });
            }
            TrackerResponse::LookupResult { plan }
        }
        MSG_TRACKER_RESP_ERROR => {
            let msg = r.get_str_u16(MAX_ERROR_MSG_BYTES)?.to_owned();
            TrackerResponse::Error(msg)
        }
        other => {
            return Err(P2pError::Protocol(format!(
                "unexpected TrackerResponse msg_type {other}"
            )));
        }
    };
    r.finish_exact()?;
    Ok(resp)
}

#[cfg(test)]
#[path = "proto_test.rs"]
mod tests;
