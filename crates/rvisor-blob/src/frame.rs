//! Per-leaf framed compression container (`RVFB`).
//!
//! Each verification leaf is framed independently with an offset table embedded beside the
//! [`LeafManifest`] so callers can range-read, decompress, and cryptographically verify
//! individual leaves. Both the [`BlobId`] and [`LeafManifest`] are always computed over the
//! raw uncompressed bytes so deduplication is independent of compression codec.

use rvisor_protocol::{BlobClass, BlobId};

use crate::error::BlobError;
use crate::hash::{LEAF_MANIFEST_HEADER_LEN, LeafManifest};

/// Binary magic header for framed blobs (`"RVFB"`).
pub const FRAMED_MAGIC: [u8; 4] = *b"RVFB";

/// Current binary format version for framed blobs.
pub const FRAMED_VERSION: u16 = 1;

/// Fixed prefix size before the embedded [`LeafManifest`] (`magic + version + codec + flags`).
pub const FRAMED_PREFIX_LEN: usize = 8;

/// Encoded byte size of each [`FrameEntry`] (`offset: u64 + stored_len: u32 + raw_len: u32 + flags: u32`).
pub const FRAME_ENTRY_LEN: usize = 20;

/// Per-frame flag bit indicating the frame is stored uncompressed (raw bytes).
pub const FRAME_FLAG_RAW: u32 = 1 << 0;

/// Compression codec for per-leaf framed blobs.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum Codec {
    /// Store leaves uncompressed.
    None = 0,
    /// Compress leaves with LZ4 block compression, falling back to raw per leaf when
    /// compression does not reduce size.
    Lz4 = 1,
}

impl Codec {
    /// Decode a [`Codec`] from its wire discriminant byte.
    pub const fn from_u8(v: u8) -> Result<Self, BlobError> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Lz4),
            other => Err(BlobError::InvalidDiscriminant {
                field: "framed_blob.codec",
                value: other as u64,
            }),
        }
    }
}

/// Frame table entry describing one leaf inside a framed blob.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FrameEntry {
    /// Byte offset of this frame from the start of the framed blob.
    pub offset: u64,
    /// Stored byte length in the framed blob.
    pub stored_len: u32,
    /// Uncompressed raw byte length of this leaf.
    pub raw_len: u32,
    /// Per-frame flags (`FRAME_FLAG_RAW` when stored uncompressed).
    pub flags: u32,
}

impl FrameEntry {
    /// Returns `true` if this frame is stored uncompressed.
    pub const fn is_raw(self) -> bool {
        (self.flags & FRAME_FLAG_RAW) != 0
    }
}

/// Parsed header of a per-leaf framed blob (`RVFB`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FramedHeader {
    pub version: u16,
    pub codec: Codec,
    pub flags: u8,
    pub manifest: LeafManifest,
    pub frames: Vec<FrameEntry>,
    /// Byte length of the entire header (prefix + embedded manifest + frame table).
    pub header_len: usize,
    /// Total expected byte size of the framed blob (header + all stored frames).
    pub total_size: u64,
}

impl FramedHeader {
    /// Compute the raw-content [`BlobId`] committed to by the embedded [`LeafManifest`].
    pub fn blob_id(&self) -> Result<BlobId, BlobError> {
        self.manifest.blob_id()
    }

    /// Look up the [`FrameEntry`] for `leaf_index`.
    pub fn frame(&self, leaf_index: usize) -> Result<FrameEntry, BlobError> {
        self.frames
            .get(leaf_index)
            .copied()
            .ok_or(BlobError::OutOfBounds {
                offset: leaf_index as u64,
                len: 1,
                total: self.frames.len() as u64,
            })
    }
}

/// Owned per-leaf framed blob holding a validated [`FramedHeader`] and wire bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FramedBlob {
    pub header: FramedHeader,
    pub bytes: Vec<u8>,
}

impl FramedBlob {
    /// Encode `raw` into a [`FramedBlob`], returning its raw-content [`BlobId`] and container.
    pub fn encode(
        class: BlobClass,
        raw: &[u8],
        leaf_size: u32,
        codec: Codec,
    ) -> Result<(BlobId, Self), BlobError> {
        let (id, _manifest, bytes) = encode_framed(class, raw, leaf_size, codec)?;
        let header = decode_framed_header(&bytes)?;
        Ok((id, Self { header, bytes }))
    }

    /// Wrap and validate existing framed blob bytes, rejecting truncated or trailing bytes.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, BlobError> {
        let header = decode_framed_header(&bytes)?;
        if bytes.len() as u64 != header.total_size {
            return Err(BlobError::LengthMismatch {
                expected: header.total_size,
                actual: bytes.len() as u64,
            });
        }
        Ok(Self { header, bytes })
    }

    /// Return the parsed [`FramedHeader`].
    pub fn header(&self) -> &FramedHeader {
        &self.header
    }

    /// Return the embedded [`LeafManifest`].
    pub fn manifest(&self) -> &LeafManifest {
        &self.header.manifest
    }

    /// Return the underlying framed bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consume the container and return its framed bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Borrow the raw stored frame slice for `leaf_index`.
    pub fn frame_bytes(&self, leaf_index: usize) -> Result<&[u8], BlobError> {
        let entry = self.header.frame(leaf_index)?;
        let start = usize::try_from(entry.offset)
            .map_err(|_| BlobError::InvalidFormat("frame offset exceeds usize".into()))?;
        let end = start
            .checked_add(entry.stored_len as usize)
            .ok_or_else(|| BlobError::InvalidFormat("frame end overflow".into()))?;
        self.bytes.get(start..end).ok_or(BlobError::OutOfBounds {
            offset: entry.offset,
            len: u64::from(entry.stored_len),
            total: self.bytes.len() as u64,
        })
    }

    /// Decode, decompress, and cryptographically verify leaf `leaf_index`.
    pub fn decode_leaf(&self, leaf_index: usize) -> Result<Vec<u8>, BlobError> {
        let frame_bytes = self.frame_bytes(leaf_index)?;
        decode_framed_leaf(&self.header, leaf_index, frame_bytes)
    }

    /// Verify the embedded manifest against `expected_id` and decode all leaves.
    pub fn decode_all(&self, expected_id: &BlobId) -> Result<Vec<u8>, BlobError> {
        decode_framed_all(expected_id, &self.bytes)
    }
}

/// Encode `raw` into a per-leaf framed container (`RVFB`).
///
/// The returned [`BlobId`] and [`LeafManifest`] are always computed over `raw` uncompressed
/// bytes. Under [`Codec::Lz4`], each leaf is compressed independently and falls back to raw
/// storage (with [`FRAME_FLAG_RAW`]) whenever compressed output is not strictly smaller than
/// the raw leaf.
pub fn encode_framed(
    class: BlobClass,
    raw: &[u8],
    leaf_size: u32,
    codec: Codec,
) -> Result<(BlobId, LeafManifest, Vec<u8>), BlobError> {
    let (id, manifest) = LeafManifest::compute(class, raw, leaf_size)?;
    let leaf_count = manifest.leaf_digests.len();
    let leaf_count_u32 = u32::try_from(leaf_count)
        .map_err(|_| BlobError::InvalidFormat("leaf_count exceeds u32::MAX".into()))?;

    let manifest_len = LEAF_MANIFEST_HEADER_LEN + leaf_count * 32;
    let table_start = FRAMED_PREFIX_LEN + manifest_len;
    let header_len = table_start + leaf_count * FRAME_ENTRY_LEN;

    let mut out = Vec::with_capacity(header_len + raw.len());
    out.extend_from_slice(&FRAMED_MAGIC);
    out.extend_from_slice(&FRAMED_VERSION.to_le_bytes());
    out.push(codec as u8);
    out.push(0u8); // reserved header flags
    manifest.encode_into(&mut out, leaf_count_u32);
    debug_assert_eq!(out.len(), table_start);

    // Reserve frame table space to be populated in-place as frames are written.
    out.resize(header_len, 0u8);

    let mut table_cursor = table_start;
    for leaf in raw.chunks(leaf_size as usize) {
        let offset = out.len() as u64;
        let raw_len = u32::try_from(leaf.len())
            .map_err(|_| BlobError::InvalidFormat("leaf length exceeds u32::MAX".into()))?;
        let (stored_len, flags) = match codec {
            Codec::None => {
                out.extend_from_slice(leaf);
                (raw_len, FRAME_FLAG_RAW)
            }
            Codec::Lz4 => {
                let compressed = lz4_flex::block::compress(leaf);
                if compressed.len() < leaf.len() {
                    let stored = u32::try_from(compressed.len()).map_err(|_| {
                        BlobError::InvalidFormat("compressed frame exceeds u32::MAX".into())
                    })?;
                    out.extend_from_slice(&compressed);
                    (stored, 0u32)
                } else {
                    out.extend_from_slice(leaf);
                    (raw_len, FRAME_FLAG_RAW)
                }
            }
        };

        out[table_cursor..table_cursor + 8].copy_from_slice(&offset.to_le_bytes());
        out[table_cursor + 8..table_cursor + 12].copy_from_slice(&stored_len.to_le_bytes());
        out[table_cursor + 12..table_cursor + 16].copy_from_slice(&raw_len.to_le_bytes());
        out[table_cursor + 16..table_cursor + 20].copy_from_slice(&flags.to_le_bytes());
        table_cursor += FRAME_ENTRY_LEN;
    }
    debug_assert_eq!(table_cursor, header_len);

    Ok((id, manifest, out))
}

/// Decode and validate a [`FramedHeader`] from the start of `bytes`.
///
/// `bytes` may be either a complete framed blob or just a prefix containing the full header
/// (useful when fetching the header before range-reading individual frames).
/// A prefix that is too short fails with [`BlobError::BufferTooShort`], whose `expected` is a
/// length from the start of the blob that lets the decoder get further: the end of the embedded
/// manifest while that is incomplete, then the end of the header.
pub fn decode_framed_header(bytes: &[u8]) -> Result<FramedHeader, BlobError> {
    if bytes.len() < FRAMED_PREFIX_LEN {
        return Err(BlobError::BufferTooShort {
            expected: FRAMED_PREFIX_LEN,
            actual: bytes.len(),
        });
    }

    let magic: [u8; 4] = bytes[0..4].try_into().expect("4 bytes");
    if magic != FRAMED_MAGIC {
        return Err(BlobError::InvalidMagic {
            expected: FRAMED_MAGIC,
            actual: magic,
        });
    }

    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != FRAMED_VERSION {
        return Err(BlobError::UnsupportedVersion {
            kind: "framed_blob",
            version,
        });
    }

    let codec = Codec::from_u8(bytes[6])?;
    let flags = bytes[7];
    if flags != 0 {
        return Err(BlobError::NonZeroFlags {
            kind: "framed_blob",
            flags: u32::from(flags),
        });
    }

    // A short manifest reports its own length; callers read from the start of the blob.
    let (manifest, manifest_len) = LeafManifest::decode_prefix(&bytes[FRAMED_PREFIX_LEN..])
        .map_err(|err| match err {
            BlobError::BufferTooShort { expected, .. } => {
                match FRAMED_PREFIX_LEN.checked_add(expected) {
                    Some(total) => BlobError::BufferTooShort {
                        expected: total,
                        actual: bytes.len(),
                    },
                    None => BlobError::InvalidFormat("framed header size overflow".into()),
                }
            }
            err => err,
        })?;
    let table_start = FRAMED_PREFIX_LEN + manifest_len;
    let leaf_count = manifest.leaf_digests.len();
    let table_bytes = leaf_count
        .checked_mul(FRAME_ENTRY_LEN)
        .ok_or_else(|| BlobError::InvalidFormat("frame table size overflow".into()))?;
    let header_len = table_start
        .checked_add(table_bytes)
        .ok_or_else(|| BlobError::InvalidFormat("framed header size overflow".into()))?;
    if bytes.len() < header_len {
        return Err(BlobError::BufferTooShort {
            expected: header_len,
            actual: bytes.len(),
        });
    }

    let mut frames = Vec::with_capacity(leaf_count);
    let mut expected_offset = header_len as u64;
    let (entry_chunks, _) = bytes[table_start..header_len].as_chunks::<FRAME_ENTRY_LEN>();
    for (i, chunk) in entry_chunks.iter().enumerate() {
        let offset = u64::from_le_bytes(chunk[0..8].try_into().expect("8 bytes"));
        let stored_len = u32::from_le_bytes(chunk[8..12].try_into().expect("4 bytes"));
        let raw_len = u32::from_le_bytes(chunk[12..16].try_into().expect("4 bytes"));
        let entry_flags = u32::from_le_bytes(chunk[16..20].try_into().expect("4 bytes"));

        if entry_flags & !FRAME_FLAG_RAW != 0 {
            return Err(BlobError::NonZeroFlags {
                kind: "framed_blob.frame_entry",
                flags: entry_flags,
            });
        }

        let expected_raw_len = manifest.expected_leaf_len(i)?;
        if raw_len as usize != expected_raw_len {
            return Err(BlobError::LengthMismatch {
                expected: expected_raw_len as u64,
                actual: u64::from(raw_len),
            });
        }

        if offset != expected_offset {
            return Err(BlobError::InvalidFormat(format!(
                "frame {i} offset {offset} does not match expected contiguous offset {expected_offset}"
            )));
        }

        let is_raw = codec == Codec::None || (entry_flags & FRAME_FLAG_RAW) != 0;
        if is_raw {
            if stored_len != raw_len {
                return Err(BlobError::LengthMismatch {
                    expected: u64::from(raw_len),
                    actual: u64::from(stored_len),
                });
            }
        } else if stored_len == 0 {
            return Err(BlobError::InvalidFormat(format!(
                "compressed frame {i} cannot have stored_len 0"
            )));
        }

        expected_offset = offset
            .checked_add(u64::from(stored_len))
            .ok_or_else(|| BlobError::InvalidFormat("framed blob total size overflow".into()))?;

        frames.push(FrameEntry {
            offset,
            stored_len,
            raw_len,
            flags: entry_flags,
        });
    }

    Ok(FramedHeader {
        version,
        codec,
        flags,
        manifest,
        frames,
        header_len,
        total_size: expected_offset,
    })
}

/// Decompress (when needed) and cryptographically verify a single framed leaf against
/// `header.manifest`.
pub fn decode_framed_leaf(
    header: &FramedHeader,
    leaf_index: usize,
    frame_bytes: &[u8],
) -> Result<Vec<u8>, BlobError> {
    header.manifest.validate()?;
    if header.frames.len() != header.manifest.leaf_digests.len() {
        return Err(BlobError::InvalidFormat(format!(
            "frame table length {} does not match manifest leaf count {}",
            header.frames.len(),
            header.manifest.leaf_digests.len()
        )));
    }

    let entry = header.frame(leaf_index)?;
    if entry.flags & !FRAME_FLAG_RAW != 0 {
        return Err(BlobError::NonZeroFlags {
            kind: "framed_blob.frame_entry",
            flags: entry.flags,
        });
    }

    let expected_raw_len = header.manifest.expected_leaf_len(leaf_index)?;
    if entry.raw_len as usize != expected_raw_len {
        return Err(BlobError::LengthMismatch {
            expected: expected_raw_len as u64,
            actual: u64::from(entry.raw_len),
        });
    }

    if frame_bytes.len() != entry.stored_len as usize {
        return Err(BlobError::LengthMismatch {
            expected: u64::from(entry.stored_len),
            actual: frame_bytes.len() as u64,
        });
    }

    let is_raw = header.codec == Codec::None || entry.is_raw();
    if is_raw {
        if entry.stored_len != entry.raw_len {
            return Err(BlobError::LengthMismatch {
                expected: u64::from(entry.raw_len),
                actual: u64::from(entry.stored_len),
            });
        }
        header.manifest.verify_leaf(leaf_index, frame_bytes)?;
        return Ok(frame_bytes.to_vec());
    }

    let raw = lz4_flex::block::decompress(frame_bytes, expected_raw_len)
        .map_err(|e| BlobError::CompressionError(e.to_string()))?;
    if raw.len() != expected_raw_len {
        return Err(BlobError::LengthMismatch {
            expected: expected_raw_len as u64,
            actual: raw.len() as u64,
        });
    }
    header.manifest.verify_leaf(leaf_index, &raw)?;
    Ok(raw)
}

/// Verify a framed blob against `expected_id`, decompress all leaves, and verify every leaf
/// digest against the embedded [`LeafManifest`].
pub fn decode_framed_all(expected_id: &BlobId, framed: &[u8]) -> Result<Vec<u8>, BlobError> {
    let header = decode_framed_header(framed)?;
    header.manifest.verify_id(expected_id)?;

    if framed.len() as u64 != header.total_size {
        return Err(BlobError::LengthMismatch {
            expected: header.total_size,
            actual: framed.len() as u64,
        });
    }

    if header.manifest.raw_len == 0 {
        return Ok(Vec::new());
    }

    let raw_len = usize::try_from(header.manifest.raw_len)
        .map_err(|_| BlobError::InvalidFormat("framed blob raw_len exceeds usize".into()))?;
    let mut raw = vec![0u8; raw_len];
    let mut dst_off = 0usize;

    for entry in &header.frames {
        let start = usize::try_from(entry.offset)
            .map_err(|_| BlobError::InvalidFormat("frame offset exceeds usize".into()))?;
        let end = start + entry.stored_len as usize;
        let frame_bytes = &framed[start..end];
        let leaf_len = entry.raw_len as usize;
        let dst = &mut raw[dst_off..dst_off + leaf_len];

        let is_raw = header.codec == Codec::None || entry.is_raw();
        if is_raw {
            dst.copy_from_slice(frame_bytes);
        } else {
            let written = lz4_flex::block::decompress_into(frame_bytes, dst)
                .map_err(|e| BlobError::CompressionError(e.to_string()))?;
            if written != leaf_len {
                return Err(BlobError::LengthMismatch {
                    expected: leaf_len as u64,
                    actual: written as u64,
                });
            }
        }
        dst_off += leaf_len;
    }
    debug_assert_eq!(dst_off, raw_len);

    header.manifest.verify_range(0, &raw)?;
    Ok(raw)
}
