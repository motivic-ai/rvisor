//! Frame header, top-level message framing, binary reader/writer adapters, and shared domain codecs.

use std::io::{Read, Write};

use rvisor_blob::BlobSlice;
use rvisor_protocol::wire::rvvm::{
    MSG_HELLO, MSG_HELLO_ACK, MSG_REQUEST, MSG_RESPONSE, VOLUME_FRAME_HEADER_LEN,
};
use rvisor_protocol::{BlobId, JobId, WireError};

use super::codec_req::{decode_request_envelope, encode_request_envelope};
use super::codec_resp::{decode_response, encode_response};
use super::{
    ByteRangeLock, CompactSwap, DirBatchOp, Extent, ExtentBacking, ExtentDelta, ExternalExtentRef,
    ExternalPin, FileKind, HeldLease, ImportedBucketObject, InodeAttr, LeaseMode, LockKind,
    MAX_VOLUME_FRAME_LEN, MAX_WIRE_STRING_LEN, MAX_WIRE_VEC_LEN, OwnershipMap, RecallNotice,
    RecallReason, VOLUME_FRAME_MAGIC, VOLUME_PROTO_VERSION, VolumeConfig, VolumeRequestEnvelope,
    VolumeResponse, WireVolumeError, is_supported_volume_version, valid_symlink_target,
};
use crate::error::VolumeError;

/// Fixed 20-byte binary frame header preceding every [`VolumeMessage`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VolumeFrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl VolumeFrameHeader {
    pub const WIRE_LEN: usize = VOLUME_FRAME_HEADER_LEN;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&VOLUME_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().expect("4 bytes");
        if magic != VOLUME_FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if !is_supported_volume_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let payload_len = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
        if payload_len > MAX_VOLUME_FRAME_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_VOLUME_FRAME_LEN,
            });
        }
        Ok(Self {
            version,
            msg_type: u16::from_le_bytes([bytes[6], bytes[7]]),
            payload_len,
            correlation_id: u64::from_le_bytes(bytes[12..20].try_into().expect("8 bytes")),
        })
    }
}

const MSG_RECALL: u16 = 5;

/// Top-level framed wire protocol message exchanged between clients/relays and `rvisor-infra-volume`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeMessage {
    Hello { min_version: u16, max_version: u16 },
    HelloAck { negotiated_version: u16 },
    Request(VolumeRequestEnvelope),
    Response(Result<VolumeResponse, WireVolumeError>),
    Recall(RecallNotice),
}

impl VolumeMessage {
    /// Encode this message as a complete framed wire packet at [`VOLUME_PROTO_VERSION`].
    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        self.encode_frame_version(VOLUME_PROTO_VERSION, correlation_id)
    }

    /// Encode this message as a framed wire packet using an explicit negotiated protocol version.
    pub fn encode_frame_version(
        &self,
        version: u16,
        correlation_id: u64,
    ) -> Result<Vec<u8>, WireError> {
        if !is_supported_volume_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut w = BinWriter::new();
        let msg_type = match self {
            Self::Hello {
                min_version,
                max_version,
            } => {
                w.put_u16(*min_version);
                w.put_u16(*max_version);
                MSG_HELLO
            }
            Self::HelloAck { negotiated_version } => {
                w.put_u16(*negotiated_version);
                MSG_HELLO_ACK
            }
            Self::Request(env) => {
                encode_request_envelope(&mut w, env)?;
                MSG_REQUEST
            }
            Self::Response(res) => {
                match res {
                    Ok(resp) => {
                        w.put_u8(0);
                        encode_response(&mut w, resp)?;
                    }
                    Err(err) => {
                        w.put_u8(1);
                        w.put_u16(err.code);
                        w.put_str(&err.message)?;
                    }
                }
                MSG_RESPONSE
            }
            Self::Recall(notice) => {
                encode_recall_notice(&mut w, notice);
                MSG_RECALL
            }
        };

        let payload = w.into_vec();
        let payload_len = u32::try_from(payload.len()).map_err(|_| WireError::FrameTooLarge {
            len: u32::MAX,
            max: MAX_VOLUME_FRAME_LEN,
        })?;
        if payload_len > MAX_VOLUME_FRAME_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_VOLUME_FRAME_LEN,
            });
        }
        let header = VolumeFrameHeader {
            version,
            msg_type,
            payload_len,
            correlation_id,
        };
        let mut out = Vec::with_capacity(VolumeFrameHeader::WIRE_LEN + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// Decode a complete framed wire packet, returning `(header, message)`.
    pub fn decode_frame(bytes: &[u8]) -> Result<(VolumeFrameHeader, Self), WireError> {
        let header = VolumeFrameHeader::decode(bytes)?;
        let expected_total = VolumeFrameHeader::WIRE_LEN + header.payload_len as usize;
        if bytes.len() < expected_total {
            return Err(WireError::BufferTooShort {
                expected: expected_total,
                actual: bytes.len(),
            });
        }
        if bytes.len() > expected_total {
            return Err(WireError::TrailingBytes(bytes.len() - expected_total));
        }
        let msg =
            Self::decode_payload(header, &bytes[VolumeFrameHeader::WIRE_LEN..expected_total])?;
        Ok((header, msg))
    }

    /// Decode a payload slice given its already-parsed [`VolumeFrameHeader`].
    pub fn decode_payload(header: VolumeFrameHeader, payload: &[u8]) -> Result<Self, WireError> {
        let mut r = BinReader::new(payload);
        let msg = match header.msg_type {
            MSG_HELLO => {
                let min_version = r.get_u16()?;
                let max_version = r.get_u16()?;
                Self::Hello {
                    min_version,
                    max_version,
                }
            }
            MSG_HELLO_ACK => {
                let negotiated_version = r.get_u16()?;
                Self::HelloAck { negotiated_version }
            }
            MSG_REQUEST => Self::Request(decode_request_envelope(&mut r)?),
            MSG_RESPONSE => {
                let status = r.get_u8()?;
                match status {
                    0 => Self::Response(Ok(decode_response(&mut r)?)),
                    1 => {
                        let code = r.get_u16()?;
                        let message = r.get_string()?;
                        Self::Response(Err(WireVolumeError { code, message }))
                    }
                    other => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "response_status",
                            value: u64::from(other),
                        });
                    }
                }
            }
            MSG_RECALL => Self::Recall(decode_recall_notice(&mut r)?),
            other => {
                return Err(WireError::InvalidDiscriminant {
                    field: "volume_frame.msg_type",
                    value: u64::from(other),
                });
            }
        };
        r.finish()?;
        Ok(msg)
    }

    /// Write a framed [`VolumeMessage`] to a stream.
    pub fn write_to<W: Write>(
        &self,
        stream: &mut W,
        correlation_id: u64,
    ) -> Result<(), VolumeError> {
        let frame = self.encode_frame(correlation_id)?;
        stream.write_all(&frame)?;
        stream.flush()?;
        Ok(())
    }

    /// Read a framed [`VolumeMessage`] from a stream, returning `Ok(None)` on clean EOF at a frame boundary.
    pub fn read_from<R: Read>(
        stream: &mut R,
    ) -> Result<Option<(VolumeFrameHeader, Self)>, VolumeError> {
        let mut hdr_buf = [0u8; VolumeFrameHeader::WIRE_LEN];
        let mut read = 0usize;
        while read < hdr_buf.len() {
            match stream.read(&mut hdr_buf[read..]) {
                Ok(0) => {
                    if read == 0 {
                        return Ok(None);
                    }
                    return Err(VolumeError::Wire(WireError::BufferTooShort {
                        expected: hdr_buf.len(),
                        actual: read,
                    }));
                }
                Ok(n) => read += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(VolumeError::Io(e)),
            }
        }
        let header = VolumeFrameHeader::decode(&hdr_buf)?;
        let mut payload = vec![0u8; header.payload_len as usize];
        if !payload.is_empty() {
            stream.read_exact(&mut payload)?;
        }
        let msg = Self::decode_payload(header, &payload)?;
        Ok(Some((header, msg)))
    }
}

// ---------------------------------------------------------------------------
// Shared bounded binary writer / reader helpers backed by `rvisor_common::bin`
// ---------------------------------------------------------------------------

fn map_bin_err(err: rvisor_common::bin::BinError, pos: usize, total: usize) -> WireError {
    match err {
        rvisor_common::bin::BinError::UnexpectedEof { needed, .. } => WireError::BufferTooShort {
            expected: pos.saturating_add(needed),
            actual: total,
        },
        rvisor_common::bin::BinError::LengthExceeded { .. } => {
            WireError::InvalidField("string exceeds wire max length")
        }
        rvisor_common::bin::BinError::InvalidBool(v) => WireError::InvalidDiscriminant {
            field: "bool",
            value: u64::from(v),
        },
        rvisor_common::bin::BinError::InvalidUtf8 => {
            WireError::InvalidField("invalid UTF-8 string")
        }
        rvisor_common::bin::BinError::TrailingBytes(n) => WireError::TrailingBytes(n),
    }
}

pub(crate) struct BinWriter(rvisor_common::bin::BinWriter);

impl BinWriter {
    pub(crate) fn new() -> Self {
        Self(rvisor_common::bin::BinWriter::new())
    }

    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.0.into_vec()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn put_raw_bytes(&mut self, bytes: &[u8]) {
        self.0.put_bytes(bytes);
    }

    pub(crate) fn put_u8(&mut self, v: u8) {
        self.0.put_u8(v);
    }

    pub(crate) fn put_bool(&mut self, v: bool) {
        self.0.put_bool(v);
    }

    pub(crate) fn put_u16(&mut self, v: u16) {
        self.0.put_u16(v);
    }

    pub(crate) fn put_u32(&mut self, v: u32) {
        self.0.put_u32(v);
    }

    pub(crate) fn put_u64(&mut self, v: u64) {
        self.0.put_u64(v);
    }

    pub(crate) fn put_opt_u32(&mut self, v: Option<u32>) {
        match v {
            None => self.put_u8(0),
            Some(x) => {
                self.put_u8(1);
                self.put_u32(x);
            }
        }
    }

    pub(crate) fn put_opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.put_u8(0),
            Some(x) => {
                self.put_u8(1);
                self.put_u64(x);
            }
        }
    }

    pub(crate) fn put_str(&mut self, s: &str) -> Result<(), WireError> {
        if s.len() > MAX_WIRE_STRING_LEN {
            return Err(WireError::InvalidField("string exceeds wire max length"));
        }
        self.0
            .put_str_u32(s)
            .map_err(|_| WireError::InvalidField("string exceeds wire max length"))
    }

    pub(crate) fn put_len(&mut self, len: usize) -> Result<(), WireError> {
        if len > MAX_WIRE_VEC_LEN {
            return Err(WireError::InvalidField("vector length exceeds wire limit"));
        }
        self.put_u32(len as u32);
        Ok(())
    }

    pub(crate) fn put_blob_id(&mut self, id: &BlobId) {
        self.0.put_bytes(&id.to_bytes());
    }

    pub(crate) fn put_job_id(&mut self, id: JobId) {
        self.0.put_bytes(&id.to_le_bytes());
    }

    pub(crate) fn put_u64_pairs(&mut self, pairs: &[(u64, u64)]) -> Result<(), WireError> {
        self.put_len(pairs.len())?;
        for &(a, b) in pairs {
            self.put_u64(a);
            self.put_u64(b);
        }
        Ok(())
    }
}

pub(crate) struct BinReader<'a> {
    inner: rvisor_common::bin::BinReader<'a>,
    total_len: usize,
}

impl<'a> BinReader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self {
            inner: rvisor_common::bin::BinReader::new(buf),
            total_len: buf.len(),
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.inner.remaining()
    }

    pub(crate) fn finish(&self) -> Result<(), WireError> {
        self.inner
            .clone()
            .finish_exact()
            .map_err(|e| map_bin_err(e, self.inner.position(), self.total_len))
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let pos = self.inner.position();
        self.inner
            .get_slice(n)
            .map_err(|e| map_bin_err(e, pos, self.total_len))
    }

    pub(crate) fn get_u8(&mut self) -> Result<u8, WireError> {
        let pos = self.inner.position();
        self.inner
            .get_u8()
            .map_err(|e| map_bin_err(e, pos, self.total_len))
    }

    pub(crate) fn get_bool(&mut self) -> Result<bool, WireError> {
        let pos = self.inner.position();
        self.inner
            .get_bool()
            .map_err(|e| map_bin_err(e, pos, self.total_len))
    }

    pub(crate) fn get_u16(&mut self) -> Result<u16, WireError> {
        let pos = self.inner.position();
        self.inner
            .get_u16()
            .map_err(|e| map_bin_err(e, pos, self.total_len))
    }

    pub(crate) fn get_u32(&mut self) -> Result<u32, WireError> {
        let pos = self.inner.position();
        self.inner
            .get_u32()
            .map_err(|e| map_bin_err(e, pos, self.total_len))
    }

    pub(crate) fn get_u64(&mut self) -> Result<u64, WireError> {
        let pos = self.inner.position();
        self.inner
            .get_u64()
            .map_err(|e| map_bin_err(e, pos, self.total_len))
    }

    pub(crate) fn get_opt_u32(&mut self) -> Result<Option<u32>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_u32()?)),
            v => Err(WireError::InvalidDiscriminant {
                field: "option_u32",
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_opt_u64(&mut self) -> Result<Option<u64>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_u64()?)),
            v => Err(WireError::InvalidDiscriminant {
                field: "option_u64",
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_string(&mut self) -> Result<String, WireError> {
        let pos = self.inner.position();
        self.inner
            .get_str_u32(MAX_WIRE_STRING_LEN)
            .map(str::to_owned)
            .map_err(|e| map_bin_err(e, pos, self.total_len))
    }

    pub(crate) fn get_len(&mut self, min_item_bytes: usize) -> Result<usize, WireError> {
        let len = self.get_u32()? as usize;
        if len > MAX_WIRE_VEC_LEN {
            return Err(WireError::InvalidField("vector length exceeds wire limit"));
        }
        if min_item_bytes > 0 && len > self.remaining() / min_item_bytes {
            return Err(WireError::BufferTooShort {
                expected: self
                    .inner
                    .position()
                    .saturating_add(len.saturating_mul(min_item_bytes)),
                actual: self.total_len,
            });
        }
        Ok(len)
    }

    pub(crate) fn get_blob_id(&mut self) -> Result<BlobId, WireError> {
        let pos = self.inner.position();
        let arr: [u8; BlobId::WIRE_LEN] = self
            .inner
            .get_exact::<{ BlobId::WIRE_LEN }>()
            .map_err(|e| map_bin_err(e, pos, self.total_len))?;
        Ok(BlobId::from_bytes(arr))
    }

    pub(crate) fn get_job_id(&mut self) -> Result<JobId, WireError> {
        let pos = self.inner.position();
        let arr: [u8; JobId::WIRE_LEN] = self
            .inner
            .get_exact::<{ JobId::WIRE_LEN }>()
            .map_err(|e| map_bin_err(e, pos, self.total_len))?;
        Ok(JobId::from_le_bytes(arr))
    }

    pub(crate) fn get_u64_pairs(&mut self) -> Result<Vec<(u64, u64)>, WireError> {
        let n = self.get_len(16)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push((self.get_u64()?, self.get_u64()?));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Codec implementations for protocol domain types
// ---------------------------------------------------------------------------

pub(crate) fn encode_ownership_map(w: &mut BinWriter, map: &OwnershipMap) {
    match *map {
        OwnershipMap::Passthrough => w.put_u8(0),
        OwnershipMap::Offset {
            uid_offset,
            gid_offset,
        } => {
            w.put_u8(1);
            w.put_u32(uid_offset);
            w.put_u32(gid_offset);
        }
        OwnershipMap::Squash { uid, gid } => {
            w.put_u8(2);
            w.put_u32(uid);
            w.put_u32(gid);
        }
    }
}

pub(crate) fn decode_ownership_map(r: &mut BinReader<'_>) -> Result<OwnershipMap, WireError> {
    match r.get_u8()? {
        0 => Ok(OwnershipMap::Passthrough),
        1 => Ok(OwnershipMap::Offset {
            uid_offset: r.get_u32()?,
            gid_offset: r.get_u32()?,
        }),
        2 => Ok(OwnershipMap::Squash {
            uid: r.get_u32()?,
            gid: r.get_u32()?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "ownership_map",
            value: u64::from(v),
        }),
    }
}

pub(crate) fn encode_volume_config(w: &mut BinWriter, cfg: &VolumeConfig) {
    w.put_u64(cfg.tenant_id);
    w.put_u64(cfg.max_bytes);
    w.put_u64(cfg.max_inodes);
    encode_ownership_map(w, &cfg.ownership);
    w.put_u32(cfg.flush_threshold_ops);
}

pub(crate) fn decode_volume_config(r: &mut BinReader<'_>) -> Result<VolumeConfig, WireError> {
    Ok(VolumeConfig {
        tenant_id: r.get_u64()?,
        max_bytes: r.get_u64()?,
        max_inodes: r.get_u64()?,
        ownership: decode_ownership_map(r)?,
        flush_threshold_ops: r.get_u32()?,
    })
}

pub(crate) fn encode_external_pin(w: &mut BinWriter, pin: &ExternalPin) -> Result<(), WireError> {
    match pin {
        ExternalPin::VersionId(s) => {
            w.put_u8(1);
            w.put_str(s)?;
        }
        ExternalPin::ETag(s) => {
            w.put_u8(2);
            w.put_str(s)?;
        }
    }
    Ok(())
}

pub(crate) fn decode_external_pin(r: &mut BinReader<'_>) -> Result<ExternalPin, WireError> {
    match r.get_u8()? {
        1 => Ok(ExternalPin::VersionId(r.get_string()?)),
        2 => Ok(ExternalPin::ETag(r.get_string()?)),
        v => Err(WireError::InvalidDiscriminant {
            field: "external_pin",
            value: u64::from(v),
        }),
    }
}

pub(crate) fn encode_external_ref(
    w: &mut BinWriter,
    ext: &ExternalExtentRef,
) -> Result<(), WireError> {
    w.put_u64(ext.grant_id);
    w.put_str(&ext.bucket)?;
    w.put_str(&ext.key)?;
    encode_external_pin(w, &ext.pin)?;
    w.put_u64(ext.offset);
    w.put_u64(ext.len);
    Ok(())
}

pub(crate) fn decode_external_ref(r: &mut BinReader<'_>) -> Result<ExternalExtentRef, WireError> {
    Ok(ExternalExtentRef {
        grant_id: r.get_u64()?,
        bucket: r.get_string()?,
        key: r.get_string()?,
        pin: decode_external_pin(r)?,
        offset: r.get_u64()?,
        len: r.get_u64()?,
    })
}

pub(crate) fn encode_extent_backing(
    w: &mut BinWriter,
    backing: &ExtentBacking,
) -> Result<(), WireError> {
    match backing {
        ExtentBacking::Blob(slice) => {
            w.put_u8(1);
            w.put_blob_id(&slice.blob_id);
            w.put_u32(slice.offset);
            w.put_u32(slice.len);
        }
        ExtentBacking::External(ext) => {
            w.put_u8(2);
            encode_external_ref(w, ext)?;
        }
    }
    Ok(())
}

pub(crate) fn decode_extent_backing(r: &mut BinReader<'_>) -> Result<ExtentBacking, WireError> {
    match r.get_u8()? {
        1 => Ok(ExtentBacking::Blob(BlobSlice {
            blob_id: r.get_blob_id()?,
            offset: r.get_u32()?,
            len: r.get_u32()?,
        })),
        2 => Ok(ExtentBacking::External(decode_external_ref(r)?)),
        v => Err(WireError::InvalidDiscriminant {
            field: "extent_backing",
            value: u64::from(v),
        }),
    }
}

pub(crate) fn validate_wire_str(s: &str) -> Result<(), WireError> {
    if s.len() > MAX_WIRE_STRING_LEN {
        return Err(WireError::InvalidField("string exceeds wire max length"));
    }
    Ok(())
}

pub(crate) fn validate_wire_len(len: usize) -> Result<(), WireError> {
    if len > MAX_WIRE_VEC_LEN {
        return Err(WireError::InvalidField("vector length exceeds wire limit"));
    }
    Ok(())
}

pub(crate) fn validate_extent_wire_limits(ext: &Extent) -> Result<(), WireError> {
    if let ExtentBacking::External(eref) = &ext.backing {
        validate_wire_str(&eref.bucket)?;
        validate_wire_str(&eref.key)?;
        match &eref.pin {
            ExternalPin::VersionId(s) | ExternalPin::ETag(s) => validate_wire_str(s)?,
        }
    }
    Ok(())
}

/// Exact encoded wire byte length of a single [`Extent`].
pub fn extent_wire_len(ext: &Extent) -> usize {
    // file_offset (8) + len (8) + backing_tag (1) + version (8) = 25.
    const FIXED: usize = 8 + 8 + 1 + 8;
    let backing_len = match &ext.backing {
        // blob_id (BlobId::WIRE_LEN) + offset (4) + len (4).
        ExtentBacking::Blob(_) => BlobId::WIRE_LEN + 4 + 4,
        // grant_id (8) + bucket (4 + len) + key (4 + len) + pin (1 + 4 + len) + offset (8) + len (8).
        ExtentBacking::External(eref) => {
            let pin_len = match &eref.pin {
                ExternalPin::VersionId(s) | ExternalPin::ETag(s) => s.len(),
            };
            8 + 4 + eref.bucket.len() + 4 + eref.key.len() + 1 + 4 + pin_len + 8 + 8
        }
    };
    FIXED.saturating_add(backing_len)
}

/// Pack a prefix of strictly ascending extents whose total encoded wire length stays within
/// `max_bytes`, always taking at least one extent when `iter` is non-empty to guarantee forward
/// progress. Returns `(page, has_more)`.
pub fn pack_extent_page<'a>(
    iter: impl IntoIterator<Item = &'a Extent>,
    max_bytes: usize,
) -> (Vec<Extent>, bool) {
    let mut page = Vec::new();
    let mut used = 0usize;
    let mut it = iter.into_iter();
    for ext in it.by_ref() {
        let len = extent_wire_len(ext);
        if !page.is_empty() && used.saturating_add(len) > max_bytes {
            return (page, true);
        }
        used = used.saturating_add(len);
        page.push(ext.clone());
    }
    (page, false)
}

pub(crate) fn encode_extent(w: &mut BinWriter, ext: &Extent) -> Result<(), WireError> {
    w.put_u64(ext.file_offset);
    w.put_u64(ext.len);
    encode_extent_backing(w, &ext.backing)?;
    w.put_u64(ext.version);
    Ok(())
}

pub(crate) fn decode_extent(r: &mut BinReader<'_>) -> Result<Extent, WireError> {
    Ok(Extent {
        file_offset: r.get_u64()?,
        len: r.get_u64()?,
        backing: decode_extent_backing(r)?,
        version: r.get_u64()?,
    })
}

pub(crate) fn encode_extent_delta(w: &mut BinWriter, delta: &ExtentDelta) -> Result<(), WireError> {
    w.put_u64(delta.file_offset);
    w.put_u64(delta.len);
    encode_extent_backing(w, &delta.backing)?;
    Ok(())
}

pub(crate) fn decode_extent_delta(r: &mut BinReader<'_>) -> Result<ExtentDelta, WireError> {
    Ok(ExtentDelta {
        file_offset: r.get_u64()?,
        len: r.get_u64()?,
        backing: decode_extent_backing(r)?,
    })
}

pub(crate) fn encode_held_lease(w: &mut BinWriter, lease: &HeldLease) {
    match *lease {
        HeldLease::File { inode, mode, epoch } => {
            w.put_u8(1);
            w.put_u64(inode);
            w.put_u8(mode as u8);
            w.put_u64(epoch);
        }
        HeldLease::Dir { dir_inode, epoch } => {
            w.put_u8(2);
            w.put_u64(dir_inode);
            w.put_u64(epoch);
        }
    }
}

pub(crate) fn decode_held_lease(r: &mut BinReader<'_>) -> Result<HeldLease, WireError> {
    match r.get_u8()? {
        1 => Ok(HeldLease::File {
            inode: r.get_u64()?,
            mode: LeaseMode::from_u8(r.get_u8()?)?,
            epoch: r.get_u64()?,
        }),
        2 => Ok(HeldLease::Dir {
            dir_inode: r.get_u64()?,
            epoch: r.get_u64()?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "held_lease",
            value: u64::from(v),
        }),
    }
}

pub(crate) fn encode_inode_attr(w: &mut BinWriter, attr: &InodeAttr) -> Result<(), WireError> {
    w.put_u64(attr.inode);
    w.put_u64(attr.parent);
    w.put_u8(attr.kind as u8);
    w.put_u32(attr.mode);
    w.put_u32(attr.uid);
    w.put_u32(attr.gid);
    w.put_u64(attr.size);
    w.put_u64(attr.mtime_unix_ms);
    w.put_u64(attr.atime_unix_ms);
    w.put_u32(attr.nlink);
    if let Some(target) = attr.checked_target()? {
        w.put_raw_bytes(target);
    }
    Ok(())
}

pub(crate) fn decode_inode_attr(r: &mut BinReader<'_>) -> Result<InodeAttr, WireError> {
    let mut attr = InodeAttr {
        symlink_target: None,
        inode: r.get_u64()?,
        parent: r.get_u64()?,
        kind: FileKind::from_u8(r.get_u8()?)?,
        mode: r.get_u32()?,
        uid: r.get_u32()?,
        gid: r.get_u32()?,
        size: r.get_u64()?,
        mtime_unix_ms: r.get_u64()?,
        atime_unix_ms: r.get_u64()?,
        nlink: r.get_u32()?,
    };
    if attr.kind == FileKind::Symlink {
        if !(1..=4095).contains(&attr.size) {
            return Err(WireError::InvalidField("invalid symlink size"));
        }
        let target = r.take(attr.size as usize)?;
        if !valid_symlink_target(target) {
            return Err(WireError::InvalidField("invalid symlink target"));
        }
        attr.symlink_target = Some(target.to_vec());
    }
    Ok(attr)
}

pub(crate) fn encode_byte_range_lock(w: &mut BinWriter, lock: &ByteRangeLock) {
    w.put_u64(lock.owner);
    w.put_u8(lock.kind as u8);
    w.put_u64(lock.start);
    w.put_u64(lock.len);
}

pub(crate) fn decode_byte_range_lock(r: &mut BinReader<'_>) -> Result<ByteRangeLock, WireError> {
    Ok(ByteRangeLock {
        owner: r.get_u64()?,
        kind: LockKind::from_u8(r.get_u8()?)?,
        start: r.get_u64()?,
        len: r.get_u64()?,
    })
}

pub(crate) fn encode_dir_batch_op(w: &mut BinWriter, op: &DirBatchOp) -> Result<(), WireError> {
    match op {
        DirBatchOp::CreateFile {
            parent,
            inode,
            name,
            mode,
            uid,
            gid,
            extents,
            size,
            mtime_unix_ms,
        } => {
            w.put_u8(1);
            w.put_u64(*parent);
            w.put_u64(*inode);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_len(extents.len())?;
            for d in extents {
                encode_extent_delta(w, d)?;
            }
            w.put_u64(*size);
            w.put_u64(*mtime_unix_ms);
        }
        DirBatchOp::Mkdir {
            parent,
            inode,
            name,
            mode,
            uid,
            gid,
            mtime_unix_ms,
        } => {
            w.put_u8(2);
            w.put_u64(*parent);
            w.put_u64(*inode);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_u64(*mtime_unix_ms);
        }
        DirBatchOp::Symlink {
            parent,
            inode,
            name,
            target,
            mode,
            uid,
            gid,
            mtime_unix_ms,
        } => {
            w.put_u8(5);
            w.put_u64(*parent);
            w.put_u64(*inode);
            w.put_str(name)?;
            w.put_len(target.len())?;
            w.put_raw_bytes(target);
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_u64(*mtime_unix_ms);
        }
        DirBatchOp::Unlink {
            parent,
            name,
            is_dir,
        } => {
            w.put_u8(3);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_bool(*is_dir);
        }
        DirBatchOp::Setattr {
            inode,
            mode,
            uid,
            gid,
            mtime_unix_ms,
        } => {
            w.put_u8(4);
            w.put_u64(*inode);
            w.put_opt_u32(*mode);
            w.put_opt_u32(*uid);
            w.put_opt_u32(*gid);
            w.put_opt_u64(*mtime_unix_ms);
        }
    }
    Ok(())
}

pub(crate) fn decode_dir_batch_op(r: &mut BinReader<'_>) -> Result<DirBatchOp, WireError> {
    match r.get_u8()? {
        1 => {
            let parent = r.get_u64()?;
            let inode = r.get_u64()?;
            let name = r.get_string()?;
            let mode = r.get_u32()?;
            let uid = r.get_u32()?;
            let gid = r.get_u32()?;
            let n_ext = r.get_len(17)?;
            let mut extents = Vec::with_capacity(n_ext);
            for _ in 0..n_ext {
                extents.push(decode_extent_delta(r)?);
            }
            let size = r.get_u64()?;
            let mtime_unix_ms = r.get_u64()?;
            Ok(DirBatchOp::CreateFile {
                parent,
                inode,
                name,
                mode,
                uid,
                gid,
                extents,
                size,
                mtime_unix_ms,
            })
        }
        2 => Ok(DirBatchOp::Mkdir {
            parent: r.get_u64()?,
            inode: r.get_u64()?,
            name: r.get_string()?,
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
            mtime_unix_ms: r.get_u64()?,
        }),
        5 => Ok(DirBatchOp::Symlink {
            parent: r.get_u64()?,
            inode: r.get_u64()?,
            name: r.get_string()?,
            target: {
                let len = r.get_len(1)?;
                r.take(len)?.to_vec()
            },
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
            mtime_unix_ms: r.get_u64()?,
        }),
        3 => Ok(DirBatchOp::Unlink {
            parent: r.get_u64()?,
            name: r.get_string()?,
            is_dir: r.get_bool()?,
        }),
        4 => Ok(DirBatchOp::Setattr {
            inode: r.get_u64()?,
            mode: r.get_opt_u32()?,
            uid: r.get_opt_u32()?,
            gid: r.get_opt_u32()?,
            mtime_unix_ms: r.get_opt_u64()?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "dir_batch_op",
            value: u64::from(v),
        }),
    }
}

pub(crate) fn encode_compact_swap(w: &mut BinWriter, swap: &CompactSwap) -> Result<(), WireError> {
    w.put_u64(swap.file_offset);
    w.put_u64(swap.len);
    w.put_u64_pairs(&swap.expected_versions)?;
    encode_extent_backing(w, &swap.new_backing)?;
    Ok(())
}

pub(crate) fn decode_compact_swap(r: &mut BinReader<'_>) -> Result<CompactSwap, WireError> {
    Ok(CompactSwap {
        file_offset: r.get_u64()?,
        len: r.get_u64()?,
        expected_versions: r.get_u64_pairs()?,
        new_backing: decode_extent_backing(r)?,
    })
}

pub(crate) fn encode_imported_object(
    w: &mut BinWriter,
    obj: &ImportedBucketObject,
) -> Result<(), WireError> {
    w.put_str(&obj.key)?;
    w.put_u64(obj.size);
    encode_external_pin(w, &obj.pin)?;
    w.put_u64(obj.mtime_unix_ms);
    Ok(())
}

pub(crate) fn decode_imported_object(
    r: &mut BinReader<'_>,
) -> Result<ImportedBucketObject, WireError> {
    Ok(ImportedBucketObject {
        key: r.get_string()?,
        size: r.get_u64()?,
        pin: decode_external_pin(r)?,
        mtime_unix_ms: r.get_u64()?,
    })
}

pub(crate) fn encode_recall_notice(w: &mut BinWriter, notice: &RecallNotice) {
    match *notice {
        RecallNotice::FileRecall {
            volume_id,
            inode,
            epoch,
            reason,
        } => {
            w.put_u8(1);
            w.put_u64(volume_id);
            w.put_u64(inode);
            w.put_u64(epoch);
            w.put_u8(reason as u8);
        }
        RecallNotice::DirRecall {
            volume_id,
            dir_inode,
            epoch,
            reason,
        } => {
            w.put_u8(2);
            w.put_u64(volume_id);
            w.put_u64(dir_inode);
            w.put_u64(epoch);
            w.put_u8(reason as u8);
        }
    }
}

pub(crate) fn decode_recall_notice(r: &mut BinReader<'_>) -> Result<RecallNotice, WireError> {
    match r.get_u8()? {
        1 => Ok(RecallNotice::FileRecall {
            volume_id: r.get_u64()?,
            inode: r.get_u64()?,
            epoch: r.get_u64()?,
            reason: RecallReason::from_u8(r.get_u8()?)?,
        }),
        2 => Ok(RecallNotice::DirRecall {
            volume_id: r.get_u64()?,
            dir_inode: r.get_u64()?,
            epoch: r.get_u64()?,
            reason: RecallReason::from_u8(r.get_u8()?)?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "recall_notice",
            value: u64::from(v),
        }),
    }
}
