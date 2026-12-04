//! Blob splitting rules for whole immutable objects and packed dirty extents.
//!
//! Two distinct split rules keep every stored blob at or below `cap` (typically
//! [`DEFAULT_BLOB_CAP`](crate::DEFAULT_BLOB_CAP)):
//!
//! 1. **Fixed-offset splitting ([`split_fixed`]):** Whole immutable objects (images, warden
//!    builds) are cut at exact multiples of `cap` in their own offset space so identical
//!    content at identical offsets produces identical [`BlobId`]s across independent writers.
//! 2. **Dirty-extent packing ([`ExtentPacker`]):** Dirty byte runs from a snapshot are packed
//!    sequentially into data blobs up to `cap`, with runs larger than `cap` split cleanly
//!    across consecutive blobs.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use rvisor_protocol::{BlobClass, BlobId};
use sha2::{Digest as _, Sha256};

use crate::envelope::{IndexEnvelope, IndexKind};
use crate::error::BlobError;
use crate::hash::{hash_data, hash_index};
use crate::key::hex_encode;
use crate::store::BlobStore;

/// Contiguous byte slice inside a stored data blob.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct BlobSlice {
    pub blob_id: BlobId,
    pub offset: u32,
    pub len: u32,
}

/// Compact contiguous byte slice referencing a blob by index into [`PackedRuns::blobs`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct CompactBlobSlice {
    pub blob_index: u32,
    pub offset: u32,
    pub len: u32,
}

/// Compact, flat representation of packed runs produced by [`ExtentPacker::finish_packed`].
///
/// Stores all data [`BlobId`]s in `blobs`, all slices contiguously in a single flat `slices`
/// vector, and `(start, len)` ranges per run in `run_ranges`, avoiding one heap allocation per
/// pushed run.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PackedRuns {
    blobs: Vec<BlobId>,
    slices: Vec<CompactBlobSlice>,
    run_ranges: Vec<(u32, u32)>,
}

impl PackedRuns {
    /// Return the number of pushed runs (including empty runs).
    pub fn len(&self) -> usize {
        self.run_ranges.len()
    }

    /// Return `true` if no runs were pushed.
    pub fn is_empty(&self) -> bool {
        self.run_ranges.is_empty()
    }

    /// Return the ordered list of data [`BlobId`]s written by the packer.
    pub fn blobs(&self) -> &[BlobId] {
        &self.blobs
    }

    /// Return the contiguous [`CompactBlobSlice`]s covering `run_index`.
    ///
    /// Panics if `run_index >= self.len()`.
    pub fn run_slices(&self, run_index: usize) -> &[CompactBlobSlice] {
        let (start, len) = self.run_ranges[run_index];
        let start = start as usize;
        let end = start + len as usize;
        &self.slices[start..end]
    }

    /// Return the exact heap bytes owned by this structure's backing `Vec` allocations.
    pub fn heap_bytes(&self) -> usize {
        self.blobs.capacity() * std::mem::size_of::<BlobId>()
            + self.slices.capacity() * std::mem::size_of::<CompactBlobSlice>()
            + self.run_ranges.capacity() * std::mem::size_of::<(u32, u32)>()
    }

    /// Expand into the `Vec<Vec<BlobSlice>>` representation returned by [`ExtentPacker::finish`].
    pub fn into_vec_of_vecs(self) -> Vec<Vec<BlobSlice>> {
        let mut out = Vec::with_capacity(self.run_ranges.len());
        for (start, len) in self.run_ranges {
            let start = start as usize;
            let end = start + len as usize;
            let mut run = Vec::with_capacity(len as usize);
            for s in &self.slices[start..end] {
                run.push(BlobSlice {
                    blob_id: self.blobs[s.blob_index as usize],
                    offset: s.offset,
                    len: s.len,
                });
            }
            out.push(run);
        }
        out
    }
}

fn validate_cap(cap: usize) -> Result<(), BlobError> {
    if cap == 0 || cap > u32::MAX as usize {
        return Err(BlobError::InvalidBlobCap(cap));
    }
    Ok(())
}

/// Split a whole immutable byte object at exact multiples of `cap`, storing each chunk as a
/// [`BlobClass::Data`](rvisor_protocol::BlobClass::Data) blob in `store`.
///
/// Returns the ordered list of [`BlobSlice`]s covering `data` (empty when `data` is empty).
pub fn split_fixed<S: BlobStore + ?Sized>(
    store: &S,
    data: &[u8],
    cap: usize,
) -> Result<Vec<BlobSlice>, BlobError> {
    validate_cap(cap)?;
    if data.is_empty() {
        return Ok(Vec::new());
    }

    let mut slices = Vec::with_capacity(data.len().div_ceil(cap));
    for chunk in data.chunks(cap) {
        let (blob_id, _meta) = store.put_data(chunk)?;
        slices.push(BlobSlice {
            blob_id,
            offset: 0,
            len: chunk.len() as u32,
        });
    }
    Ok(slices)
}

#[derive(Copy, Clone, Debug)]
struct PendingEntry {
    run_index: usize,
    offset: u32,
    len: u32,
}

fn push_run_slice(
    slices: &mut Vec<CompactBlobSlice>,
    run_ranges: &mut [(u32, u32)],
    run_index: usize,
    blob_index: u32,
    offset: u32,
    len: u32,
) -> Result<(), BlobError> {
    let slice_idx = u32::try_from(slices.len())
        .map_err(|_| BlobError::InvalidFormat("packed slice count exceeds u32".into()))?;
    let range = &mut run_ranges[run_index];
    if range.1 == 0 {
        range.0 = slice_idx;
    } else {
        debug_assert_eq!(range.0 + range.1, slice_idx);
    }
    let new_len = range
        .1
        .checked_add(1)
        .ok_or_else(|| BlobError::InvalidFormat("packed run slice count exceeds u32".into()))?;
    slices.push(CompactBlobSlice {
        blob_index,
        offset,
        len,
    });
    range.1 = new_len;
    Ok(())
}

/// Packs dirty byte runs into [`BlobClass::Data`](rvisor_protocol::BlobClass::Data) blobs of at
/// most `cap` bytes, returning the [`BlobSlice`] mapping for every pushed run in order.
///
/// Sub-cap runs that do not fit in the remaining space of the current batch trigger a flush
/// first so each sub-cap run remains a single contiguous [`BlobSlice`]. Runs exceeding `cap`
/// are split cleanly into `cap`-sized blobs plus any trailing remainder packed into the next
/// batch.
pub struct ExtentPacker<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    cap: usize,
    buf: Vec<u8>,
    pending: Vec<PendingEntry>,
    blobs: Vec<BlobId>,
    slices: Vec<CompactBlobSlice>,
    run_ranges: Vec<(u32, u32)>,
}

impl<'a, S: BlobStore + ?Sized> ExtentPacker<'a, S> {
    /// Create a new [`ExtentPacker`] targeting `store` with maximum blob size `cap`.
    pub fn new(store: &'a S, cap: usize) -> Result<Self, BlobError> {
        validate_cap(cap)?;
        Ok(Self {
            store,
            cap,
            buf: Vec::new(),
            pending: Vec::new(),
            blobs: Vec::new(),
            slices: Vec::new(),
            run_ranges: Vec::new(),
        })
    }

    /// Return the configured maximum blob size in bytes.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Return the number of buffered bytes awaiting flush.
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    /// Return the number of data blobs written so far.
    pub fn blobs_written(&self) -> usize {
        self.blobs.len()
    }

    fn push_blob(&mut self, blob_id: BlobId) -> Result<u32, BlobError> {
        let idx = u32::try_from(self.blobs.len())
            .map_err(|_| BlobError::InvalidFormat("packed blob count exceeds u32".into()))?;
        self.blobs.push(blob_id);
        Ok(idx)
    }

    /// Append a dirty byte run to the packer, flushing full batches as needed.
    ///
    /// Returns the zero-based run index corresponding to the entry in the result returned by
    /// [`ExtentPacker::finish`] or [`ExtentPacker::finish_packed`].
    pub fn push(&mut self, data: &[u8]) -> Result<usize, BlobError> {
        let run_index = self.run_ranges.len();
        self.run_ranges.push((0, 0));

        if data.is_empty() {
            return Ok(run_index);
        }

        if data.len() <= self.cap {
            if !self.buf.is_empty() && self.buf.len() + data.len() > self.cap {
                self.flush()?;
            }
            let offset = self.buf.len() as u32;
            self.buf.extend_from_slice(data);
            self.pending.push(PendingEntry {
                run_index,
                offset,
                len: data.len() as u32,
            });
            if self.buf.len() == self.cap {
                self.flush()?;
            }
            return Ok(run_index);
        }

        // Run exceeds `cap`: flush any prior batch, emit full `cap`-sized blobs directly,
        // and keep any non-empty remainder buffered for subsequent runs.
        if !self.buf.is_empty() {
            self.flush()?;
        }

        for chunk in data.chunks(self.cap) {
            if chunk.len() == self.cap {
                let (blob_id, _meta) = self.store.put_data(chunk)?;
                let blob_index = self.push_blob(blob_id)?;
                push_run_slice(
                    &mut self.slices,
                    &mut self.run_ranges,
                    run_index,
                    blob_index,
                    0,
                    chunk.len() as u32,
                )?;
            } else {
                let offset = self.buf.len() as u32;
                self.buf.extend_from_slice(chunk);
                self.pending.push(PendingEntry {
                    run_index,
                    offset,
                    len: chunk.len() as u32,
                });
            }
        }

        Ok(run_index)
    }

    /// Flush the currently buffered batch (if non-empty) into a data blob in `store`.
    pub fn flush(&mut self) -> Result<(), BlobError> {
        if self.buf.is_empty() {
            return Ok(());
        }

        let (blob_id, _meta) = self.store.put_data(&self.buf)?;
        let blob_index = self.push_blob(blob_id)?;

        for entry in self.pending.drain(..) {
            push_run_slice(
                &mut self.slices,
                &mut self.run_ranges,
                entry.run_index,
                blob_index,
                entry.offset,
                entry.len,
            )?;
        }
        self.buf.clear();
        Ok(())
    }

    /// Flush any remaining buffered bytes and return a compact [`PackedRuns`] mapping for every
    /// run pushed into this packer, in push order.
    pub fn finish_packed(mut self) -> Result<PackedRuns, BlobError> {
        self.flush()?;
        Ok(PackedRuns {
            blobs: self.blobs,
            slices: self.slices,
            run_ranges: self.run_ranges,
        })
    }

    /// Flush any remaining buffered bytes and return the [`BlobSlice`] mapping for every run
    /// pushed into this packer, in push order.
    pub fn finish(self) -> Result<Vec<Vec<BlobSlice>>, BlobError> {
        Ok(self.finish_packed()?.into_vec_of_vecs())
    }
}

/// Binary magic header for encoded [`WardenBuildManifest`] payloads (`"RVWB"`).
pub const WARDEN_BUILD_MAGIC: [u8; 4] = *b"RVWB";

/// Current binary format version for [`WardenBuildManifest`].
pub const WARDEN_BUILD_VERSION: u16 = 1;

/// Domain-separation prefix prepended to canonical unsigned manifest bytes before Ed25519
/// signing and verification.
pub const WARDEN_BUILD_SIG_DOMAIN: &[u8] = b"rvisor-warden-build-v1\0";

/// Byte length of an Ed25519 public key.
pub const ED25519_PUBLIC_KEY_LEN: usize = 32;

/// Byte length of an Ed25519 signature.
pub const ED25519_SIGNATURE_LEN: usize = 64;

/// Maximum number of chunks permitted in a single [`WardenBuildManifest`].
pub const MAX_WARDEN_BUILD_CHUNKS: usize = 65_536;

const MAX_BUILD_VERSION_LEN: usize = 128;
const MAX_TARGET_ARCH_LEN: usize = 64;
const MAX_SIGNER_KEY_ID_LEN: usize = 64;
const CHUNK_WIRE_LEN: usize = BlobId::WIRE_LEN + 8;

fn validate_label(field: &'static str, value: &str, max_len: usize) -> Result<(), BlobError> {
    if value.is_empty() {
        return Err(BlobError::InvalidFormat(format!(
            "warden build {field} must not be empty"
        )));
    }
    if value.len() > max_len {
        return Err(BlobError::InvalidFormat(format!(
            "warden build {field} length {} exceeds maximum {max_len}",
            value.len()
        )));
    }
    if value.bytes().any(|b| b.is_ascii_control()) {
        return Err(BlobError::InvalidFormat(format!(
            "warden build {field} must not contain ASCII control characters or NUL"
        )));
    }
    Ok(())
}

/// Metadata describing a signed warden build packaged as capped data blobs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenBuildMetadata {
    pub build_version: String,
    pub target_arch: String,
    pub min_schema_epoch: u32,
    pub max_schema_epoch: u32,
}

impl WardenBuildMetadata {
    /// Validate metadata string bounds, character restrictions, and schema epoch ordering.
    pub fn validate(&self) -> Result<(), BlobError> {
        validate_label("build_version", &self.build_version, MAX_BUILD_VERSION_LEN)?;
        validate_label("target_arch", &self.target_arch, MAX_TARGET_ARCH_LEN)?;
        if self.min_schema_epoch > self.max_schema_epoch {
            return Err(BlobError::InvalidFormat(format!(
                "warden build min_schema_epoch ({}) exceeds max_schema_epoch ({})",
                self.min_schema_epoch, self.max_schema_epoch
            )));
        }
        Ok(())
    }
}

/// Signed manifest stored as the payload of an [`IndexKind::BuildIndex`] [`IndexEnvelope`].
///
/// Canonical unsigned wire layout (all integers little-endian):
/// - `magic`: `[u8; 4]` (`"RVWB"`)
/// - `version`: `u16` (`1`)
/// - `build_version`: `u16` len + UTF-8 bytes
/// - `target_arch`: `u16` len + UTF-8 bytes
/// - `min_schema_epoch`: `u32`
/// - `max_schema_epoch`: `u32`
/// - `binary_len`: `u64`
/// - `binary_sha256`: `[u8; 32]`
/// - `chunk_cap`: `u32`
/// - `chunk_count`: `u32`
/// - `chunks`: `chunk_count` × (`BlobId` 33B + `offset: u32` + `len: u32`)
/// - `signer_key_id`: `u16` len + UTF-8 bytes
///
/// The full encoded payload appends the 64-byte Ed25519 `signature` computed over
/// `WARDEN_BUILD_SIG_DOMAIN || canonical_unsigned_bytes`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenBuildManifest {
    pub version: u16,
    pub build_version: String,
    pub target_arch: String,
    pub min_schema_epoch: u32,
    pub max_schema_epoch: u32,
    pub binary_len: u64,
    pub binary_sha256: [u8; 32],
    pub chunk_cap: u32,
    pub chunks: Vec<BlobSlice>,
    pub signer_key_id: String,
    pub signature: [u8; ED25519_SIGNATURE_LEN],
}

impl WardenBuildManifest {
    /// Validate all structural invariants of this manifest (excluding cryptographic signature).
    pub fn validate(&self) -> Result<(), BlobError> {
        if self.version != WARDEN_BUILD_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "warden_build_manifest",
                version: self.version,
            });
        }
        validate_label("build_version", &self.build_version, MAX_BUILD_VERSION_LEN)?;
        validate_label("target_arch", &self.target_arch, MAX_TARGET_ARCH_LEN)?;
        validate_label("signer_key_id", &self.signer_key_id, MAX_SIGNER_KEY_ID_LEN)?;
        if self.min_schema_epoch > self.max_schema_epoch {
            return Err(BlobError::InvalidFormat(format!(
                "warden build min_schema_epoch ({}) exceeds max_schema_epoch ({})",
                self.min_schema_epoch, self.max_schema_epoch
            )));
        }
        if self.binary_len == 0 {
            return Err(BlobError::InvalidFormat(
                "warden build binary_len must be > 0".into(),
            ));
        }
        if self.chunk_cap == 0 {
            return Err(BlobError::InvalidBlobCap(0));
        }
        if self.chunks.is_empty() {
            return Err(BlobError::InvalidFormat(
                "warden build manifest must contain at least one chunk".into(),
            ));
        }
        if self.chunks.len() > MAX_WARDEN_BUILD_CHUNKS {
            return Err(BlobError::InvalidFormat(format!(
                "warden build chunk count {} exceeds maximum {MAX_WARDEN_BUILD_CHUNKS}",
                self.chunks.len()
            )));
        }

        let mut total_len: u64 = 0;
        let last_idx = self.chunks.len() - 1;
        for (idx, slice) in self.chunks.iter().enumerate() {
            if slice.blob_id.is_zero() {
                return Err(BlobError::InvalidFormat(format!(
                    "warden build chunk {idx} has zero BlobId"
                )));
            }
            let _alg = slice.blob_id.tag.algorithm()?;
            let actual_class = slice.blob_id.tag.class();
            if actual_class != BlobClass::Data {
                return Err(BlobError::InvalidBlobClass {
                    expected: BlobClass::Data,
                    actual: actual_class,
                });
            }
            if slice.offset != 0 {
                return Err(BlobError::InvalidFormat(format!(
                    "warden build chunk {idx} offset {} must be 0",
                    slice.offset
                )));
            }
            if slice.len == 0 || slice.len > self.chunk_cap {
                return Err(BlobError::InvalidFormat(format!(
                    "warden build chunk {idx} len {} must be in 1..={}",
                    slice.len, self.chunk_cap
                )));
            }
            if idx < last_idx && slice.len != self.chunk_cap {
                return Err(BlobError::InvalidFormat(format!(
                    "warden build non-final chunk {idx} len {} must equal chunk_cap {}",
                    slice.len, self.chunk_cap
                )));
            }
            total_len = total_len.checked_add(u64::from(slice.len)).ok_or_else(|| {
                BlobError::InvalidFormat("warden build chunk length sum overflow".into())
            })?;
        }
        if total_len != self.binary_len {
            return Err(BlobError::LengthMismatch {
                expected: self.binary_len,
                actual: total_len,
            });
        }
        Ok(())
    }

    /// Encode the canonical unsigned wire representation of this manifest.
    pub fn encode_unsigned(&self) -> Result<Vec<u8>, BlobError> {
        self.validate()?;

        let chunk_count = u32::try_from(self.chunks.len())
            .map_err(|_| BlobError::InvalidFormat("warden build chunk_count exceeds u32".into()))?;
        let approx_len = 4
            + 2
            + (2 + self.build_version.len())
            + (2 + self.target_arch.len())
            + 4
            + 4
            + 8
            + 32
            + 4
            + 4
            + self.chunks.len().saturating_mul(CHUNK_WIRE_LEN)
            + (2 + self.signer_key_id.len());
        let mut out = Vec::with_capacity(approx_len);

        out.extend_from_slice(&WARDEN_BUILD_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        write_u16_str(&mut out, &self.build_version);
        write_u16_str(&mut out, &self.target_arch);
        out.extend_from_slice(&self.min_schema_epoch.to_le_bytes());
        out.extend_from_slice(&self.max_schema_epoch.to_le_bytes());
        out.extend_from_slice(&self.binary_len.to_le_bytes());
        out.extend_from_slice(&self.binary_sha256);
        out.extend_from_slice(&self.chunk_cap.to_le_bytes());
        out.extend_from_slice(&chunk_count.to_le_bytes());
        for slice in &self.chunks {
            out.extend_from_slice(&slice.blob_id.to_bytes());
            out.extend_from_slice(&slice.offset.to_le_bytes());
            out.extend_from_slice(&slice.len.to_le_bytes());
        }
        write_u16_str(&mut out, &self.signer_key_id);
        Ok(out)
    }

    /// Encode the full signed payload (`canonical_unsigned_bytes || signature`).
    pub fn encode(&self) -> Result<Vec<u8>, BlobError> {
        let mut out = self.encode_unsigned()?;
        out.extend_from_slice(&self.signature);
        Ok(out)
    }

    /// Decode a [`WardenBuildManifest`] from its signed payload bytes, strictly validating all
    /// fields, chunk invariants, and absence of trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, BlobError> {
        let (manifest, _unsigned) = Self::decode_with_unsigned(bytes)?;
        Ok(manifest)
    }

    fn decode_with_unsigned(bytes: &[u8]) -> Result<(Self, &[u8]), BlobError> {
        let mut cursor = 0usize;

        let magic: [u8; 4] = read_exact_array(bytes, &mut cursor)?;
        if magic != WARDEN_BUILD_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: WARDEN_BUILD_MAGIC,
                actual: magic,
            });
        }

        let version = u16::from_le_bytes(read_exact_array(bytes, &mut cursor)?);
        if version != WARDEN_BUILD_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "warden_build_manifest",
                version,
            });
        }

        let build_version =
            read_u16_str(bytes, &mut cursor, "build_version", MAX_BUILD_VERSION_LEN)?;
        let target_arch = read_u16_str(bytes, &mut cursor, "target_arch", MAX_TARGET_ARCH_LEN)?;
        let min_schema_epoch = u32::from_le_bytes(read_exact_array(bytes, &mut cursor)?);
        let max_schema_epoch = u32::from_le_bytes(read_exact_array(bytes, &mut cursor)?);
        let binary_len = u64::from_le_bytes(read_exact_array(bytes, &mut cursor)?);
        let binary_sha256: [u8; 32] = read_exact_array(bytes, &mut cursor)?;
        let chunk_cap = u32::from_le_bytes(read_exact_array(bytes, &mut cursor)?);
        let chunk_count = u32::from_le_bytes(read_exact_array(bytes, &mut cursor)?) as usize;

        if chunk_count == 0 {
            return Err(BlobError::InvalidFormat(
                "warden build manifest must contain at least one chunk".into(),
            ));
        }
        if chunk_count > MAX_WARDEN_BUILD_CHUNKS {
            return Err(BlobError::InvalidFormat(format!(
                "warden build chunk count {chunk_count} exceeds maximum {MAX_WARDEN_BUILD_CHUNKS}"
            )));
        }

        let chunks_bytes = chunk_count.checked_mul(CHUNK_WIRE_LEN).ok_or_else(|| {
            BlobError::InvalidFormat("warden build chunk table length overflow".into())
        })?;
        let chunks_end = cursor.checked_add(chunks_bytes).ok_or_else(|| {
            BlobError::InvalidFormat("warden build chunk table offset overflow".into())
        })?;
        if chunks_end > bytes.len() {
            return Err(BlobError::BufferTooShort {
                expected: chunks_end,
                actual: bytes.len(),
            });
        }

        let mut chunks = Vec::with_capacity(chunk_count);
        for _ in 0..chunk_count {
            let id_bytes: [u8; BlobId::WIRE_LEN] = read_exact_array(bytes, &mut cursor)?;
            let offset = u32::from_le_bytes(read_exact_array(bytes, &mut cursor)?);
            let len = u32::from_le_bytes(read_exact_array(bytes, &mut cursor)?);
            chunks.push(BlobSlice {
                blob_id: BlobId::from_bytes(id_bytes),
                offset,
                len,
            });
        }

        let signer_key_id =
            read_u16_str(bytes, &mut cursor, "signer_key_id", MAX_SIGNER_KEY_ID_LEN)?;
        let unsigned_end = cursor;
        let signature: [u8; ED25519_SIGNATURE_LEN] = read_exact_array(bytes, &mut cursor)?;

        if cursor != bytes.len() {
            return Err(BlobError::InvalidFormat(format!(
                "warden build manifest has {} trailing bytes",
                bytes.len() - cursor
            )));
        }

        let manifest = Self {
            version,
            build_version,
            target_arch,
            min_schema_epoch,
            max_schema_epoch,
            binary_len,
            binary_sha256,
            chunk_cap,
            chunks,
            signer_key_id,
            signature,
        };
        manifest.validate()?;
        Ok((manifest, &bytes[..unsigned_end]))
    }
}

fn write_u16_str(out: &mut Vec<u8>, s: &str) {
    let len = u16::try_from(s.len()).expect("validated label fits in u16");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn read_exact_array<const N: usize>(
    bytes: &[u8],
    cursor: &mut usize,
) -> Result<[u8; N], BlobError> {
    let end = cursor
        .checked_add(N)
        .ok_or_else(|| BlobError::InvalidFormat("warden build manifest cursor overflow".into()))?;
    if end > bytes.len() {
        return Err(BlobError::BufferTooShort {
            expected: end,
            actual: bytes.len(),
        });
    }
    let arr: [u8; N] = bytes[*cursor..end].try_into().expect("slice length N");
    *cursor = end;
    Ok(arr)
}

fn read_u16_str(
    bytes: &[u8],
    cursor: &mut usize,
    field: &'static str,
    max_len: usize,
) -> Result<String, BlobError> {
    let len = u16::from_le_bytes(read_exact_array(bytes, cursor)?) as usize;
    if len == 0 {
        return Err(BlobError::InvalidFormat(format!(
            "warden build {field} must not be empty"
        )));
    }
    if len > max_len {
        return Err(BlobError::InvalidFormat(format!(
            "warden build {field} length {len} exceeds maximum {max_len}"
        )));
    }
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| BlobError::InvalidFormat(format!("warden build {field} length overflow")))?;
    if end > bytes.len() {
        return Err(BlobError::BufferTooShort {
            expected: end,
            actual: bytes.len(),
        });
    }
    let s = std::str::from_utf8(&bytes[*cursor..end])
        .map_err(|_| BlobError::InvalidFormat(format!("invalid UTF-8 in warden build {field}")))?;
    validate_label(field, s, max_len)?;
    *cursor = end;
    Ok(s.to_owned())
}

fn build_signed_message(unsigned_payload: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(WARDEN_BUILD_SIG_DOMAIN.len() + unsigned_payload.len());
    msg.extend_from_slice(WARDEN_BUILD_SIG_DOMAIN);
    msg.extend_from_slice(unsigned_payload);
    msg
}

/// Ed25519 signer for [`WardenBuildManifest`] payloads.
pub struct WardenBuildSigner {
    key_id: String,
    key_pair: Ed25519KeyPair,
}

impl fmt::Debug for WardenBuildSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WardenBuildSigner")
            .field("key_id", &self.key_id)
            .field("public_key", &hex_encode(&self.public_key()))
            .field("key_pair", &"<redacted>")
            .finish()
    }
}

impl WardenBuildSigner {
    /// Load an Ed25519 signing key from PKCS#8 DER bytes under `key_id`.
    pub fn from_pkcs8(key_id: impl Into<String>, pkcs8_bytes: &[u8]) -> Result<Self, BlobError> {
        let key_id = key_id.into();
        validate_label("signer_key_id", &key_id, MAX_SIGNER_KEY_ID_LEN)?;
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_bytes).map_err(|err| {
            BlobError::InvalidConfig(format!("invalid Ed25519 PKCS#8 key: {err}"))
        })?;
        Ok(Self { key_id, key_pair })
    }

    /// Generate a fresh Ed25519 signing keypair using OS randomness under `key_id`.
    pub fn generate(key_id: impl Into<String>) -> Result<Self, BlobError> {
        let key_id = key_id.into();
        validate_label("signer_key_id", &key_id, MAX_SIGNER_KEY_ID_LEN)?;
        let rng = SystemRandom::new();
        let pkcs8_doc = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| {
            BlobError::InvalidConfig("failed to generate Ed25519 signing keypair".into())
        })?;
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_doc.as_ref()).map_err(|err| {
            BlobError::InvalidConfig(format!("generated Ed25519 PKCS#8 key rejected: {err}"))
        })?;
        Ok(Self { key_id, key_pair })
    }

    /// Return the signer's key identifier.
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Return the 32-byte Ed25519 public key corresponding to this signer.
    pub fn public_key(&self) -> [u8; ED25519_PUBLIC_KEY_LEN] {
        self.key_pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("Ed25519 public key is 32 bytes")
    }

    /// Sign canonical unsigned manifest bytes with domain separation (`WARDEN_BUILD_SIG_DOMAIN`).
    pub fn sign_manifest_payload(&self, unsigned_payload: &[u8]) -> [u8; ED25519_SIGNATURE_LEN] {
        let msg = build_signed_message(unsigned_payload);
        self.key_pair
            .sign(&msg)
            .as_ref()
            .try_into()
            .expect("Ed25519 signature is 64 bytes")
    }
}

/// Trust store of Ed25519 public keys authorized to sign warden builds.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WardenBuildTrustStore {
    keys: BTreeMap<String, [u8; ED25519_PUBLIC_KEY_LEN]>,
}

impl WardenBuildTrustStore {
    /// Create an empty trust store.
    pub fn new() -> Self {
        Self {
            keys: BTreeMap::new(),
        }
    }

    /// Register or replace a trusted Ed25519 public key under `key_id`.
    pub fn add_key(
        &mut self,
        key_id: impl Into<String>,
        public_key: [u8; ED25519_PUBLIC_KEY_LEN],
    ) -> Result<(), BlobError> {
        let key_id = key_id.into();
        validate_label("signer_key_id", &key_id, MAX_SIGNER_KEY_ID_LEN)?;
        self.keys.insert(key_id, public_key);
        Ok(())
    }

    /// Revoke `key_id`, returning `true` if the key was previously trusted.
    pub fn revoke_key(&mut self, key_id: &str) -> bool {
        self.keys.remove(key_id).is_some()
    }

    /// Look up a trusted public key by `key_id`.
    pub fn get_key(&self, key_id: &str) -> Option<&[u8; ED25519_PUBLIC_KEY_LEN]> {
        self.keys.get(key_id)
    }

    /// Verify a domain-separated Ed25519 signature over `unsigned_payload` against `signer_key_id`.
    pub fn verify_signature(
        &self,
        signer_key_id: &str,
        unsigned_payload: &[u8],
        signature: &[u8; ED25519_SIGNATURE_LEN],
    ) -> Result<(), BlobError> {
        let public_key = self.keys.get(signer_key_id).ok_or_else(|| {
            BlobError::Unauthorized(format!(
                "untrusted warden build signer key: {signer_key_id:?}"
            ))
        })?;
        let msg = build_signed_message(unsigned_payload);
        UnparsedPublicKey::new(&ED25519, public_key)
            .verify(&msg, signature)
            .map_err(|_| {
                BlobError::Unauthorized(format!(
                    "invalid Ed25519 signature for warden build signer {signer_key_id:?}"
                ))
            })
    }
}

fn canonical_chunk_refs(chunks: &[BlobSlice]) -> Vec<BlobId> {
    let mut seen = HashSet::with_capacity(chunks.len());
    let mut refs = Vec::with_capacity(chunks.len());
    for slice in chunks {
        if seen.insert(slice.blob_id) {
            refs.push(slice.blob_id);
        }
    }
    refs
}

/// Split `binary` into fixed-offset capped data blobs, sign a [`WardenBuildManifest`], and store
/// it in an [`IndexKind::BuildIndex`] [`IndexEnvelope`].
///
/// The envelope's `refs` list contains every unique chunk [`BlobId`] in first-seen order so GC
/// pins all chunks without duplicate references.
pub fn package_signed_warden_build<S: BlobStore + ?Sized>(
    store: &S,
    binary: &[u8],
    meta: WardenBuildMetadata,
    cap: usize,
    signer: &WardenBuildSigner,
) -> Result<(BlobId, WardenBuildManifest), BlobError> {
    if binary.is_empty() {
        return Err(BlobError::InvalidFormat(
            "warden build binary must not be empty".into(),
        ));
    }
    meta.validate()?;
    validate_cap(cap)?;
    let chunk_count = binary.len().div_ceil(cap);
    if chunk_count > MAX_WARDEN_BUILD_CHUNKS {
        return Err(BlobError::InvalidFormat(format!(
            "warden build chunk count {chunk_count} exceeds maximum {MAX_WARDEN_BUILD_CHUNKS}"
        )));
    }

    let chunks = split_fixed(store, binary, cap)?;
    let binary_sha256: [u8; 32] = Sha256::digest(binary).into();

    let mut manifest = WardenBuildManifest {
        version: WARDEN_BUILD_VERSION,
        build_version: meta.build_version,
        target_arch: meta.target_arch,
        min_schema_epoch: meta.min_schema_epoch,
        max_schema_epoch: meta.max_schema_epoch,
        binary_len: binary.len() as u64,
        binary_sha256,
        chunk_cap: cap as u32,
        chunks,
        signer_key_id: signer.key_id().to_owned(),
        signature: [0u8; ED25519_SIGNATURE_LEN],
    };

    let unsigned = manifest.encode_unsigned()?;
    let signature = signer.sign_manifest_payload(&unsigned);
    manifest.signature = signature;

    let mut payload = unsigned;
    payload.extend_from_slice(&signature);

    let refs = canonical_chunk_refs(&manifest.chunks);

    let env = IndexEnvelope::new(IndexKind::BuildIndex, refs, payload);
    let (build_index_id, _meta) = store.put_index(&env)?;
    Ok((build_index_id, manifest))
}

/// Fetch, hash-verify, decode, GC-closure-check, and Ed25519-verify a [`WardenBuildManifest`]
/// stored at `build_index_id`.
pub fn verify_warden_build_manifest<S: BlobStore + ?Sized>(
    store: &S,
    build_index_id: &BlobId,
    trust_store: &WardenBuildTrustStore,
) -> Result<WardenBuildManifest, BlobError> {
    let _alg = build_index_id.tag.algorithm()?;
    let actual_class = build_index_id.tag.class();
    if actual_class != BlobClass::Index {
        return Err(BlobError::InvalidBlobClass {
            expected: BlobClass::Index,
            actual: actual_class,
        });
    }

    let raw = store.get(build_index_id)?;
    let actual_id = hash_index(&raw);
    if actual_id != *build_index_id {
        return Err(BlobError::BlobIdMismatch {
            expected: *build_index_id,
            actual: actual_id,
        });
    }

    let env = IndexEnvelope::decode(&raw)?;
    if env.kind != IndexKind::BuildIndex {
        return Err(BlobError::InvalidFormat(format!(
            "expected IndexKind::BuildIndex envelope, got {:?}",
            env.kind
        )));
    }

    let (manifest, unsigned) = WardenBuildManifest::decode_with_unsigned(&env.payload)?;

    let expected_refs = canonical_chunk_refs(&manifest.chunks);
    if env.refs != expected_refs {
        return Err(BlobError::InvalidFormat(
            "warden build index envelope refs do not match canonical manifest chunk BlobIds".into(),
        ));
    }

    trust_store.verify_signature(&manifest.signer_key_id, unsigned, &manifest.signature)?;
    Ok(manifest)
}

/// Verify a signed warden build manifest, enforce `max_binary_bytes`, fetch and hash-verify every
/// data chunk, reassemble the binary, and verify its end-to-end SHA-256 digest.
pub fn fetch_and_verify_warden_build<S: BlobStore + ?Sized>(
    store: &S,
    build_index_id: &BlobId,
    trust_store: &WardenBuildTrustStore,
    max_binary_bytes: u64,
) -> Result<(WardenBuildManifest, Vec<u8>), BlobError> {
    let manifest = verify_warden_build_manifest(store, build_index_id, trust_store)?;
    if manifest.binary_len > max_binary_bytes {
        return Err(BlobError::OutOfBounds {
            offset: 0,
            len: manifest.binary_len,
            total: max_binary_bytes,
        });
    }

    let total_len = usize::try_from(manifest.binary_len).map_err(|_| {
        BlobError::InvalidFormat("warden build binary_len exceeds platform usize".into())
    })?;
    let mut binary = Vec::with_capacity(total_len);

    for slice in &manifest.chunks {
        let chunk_bytes = store.get(&slice.blob_id)?;
        let actual_id = hash_data(&chunk_bytes);
        if actual_id != slice.blob_id {
            return Err(BlobError::BlobIdMismatch {
                expected: slice.blob_id,
                actual: actual_id,
            });
        }
        if chunk_bytes.len() != slice.len as usize {
            return Err(BlobError::LengthMismatch {
                expected: u64::from(slice.len),
                actual: chunk_bytes.len() as u64,
            });
        }
        binary.extend_from_slice(&chunk_bytes);
    }

    let actual_sha256: [u8; 32] = Sha256::digest(&binary).into();
    if actual_sha256 != manifest.binary_sha256 {
        return Err(BlobError::DigestMismatch {
            expected: manifest.binary_sha256,
            actual: actual_sha256,
        });
    }

    Ok((manifest, binary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiered::MemoryStore;

    #[test]
    fn finish_packed_empty_packer() {
        let store = MemoryStore::new();
        let packer = ExtentPacker::new(&store, 16).expect("valid cap");
        let packed = packer.finish_packed().expect("finish_packed");
        assert!(packed.is_empty());
        assert_eq!(packed.len(), 0);
        assert!(packed.blobs().is_empty());
        assert_eq!(packed.heap_bytes(), 0);
        assert!(packed.into_vec_of_vecs().is_empty());
    }

    #[test]
    fn finish_packed_matches_finish_across_run_patterns() {
        let cap = 16usize;
        let exact_cap = vec![0xAAu8; cap];
        let multi_exact = (0u8..(cap * 2) as u8).collect::<Vec<_>>();
        let multi_rem_a = (0u8..(cap * 2 + 5) as u8).collect::<Vec<_>>();
        let multi_rem_b = (0u8..(cap + 3) as u8).collect::<Vec<_>>();

        let inputs: Vec<&[u8]> = vec![
            b"",
            b"hello",
            b"world",
            b"1234567890",
            &exact_cap,
            b"",
            &multi_exact,
            &multi_rem_a,
            b"tail",
            b"",
            &multi_rem_b,
        ];

        let store_packed = MemoryStore::new();
        let mut packer_packed = ExtentPacker::new(&store_packed, cap).expect("valid cap");
        for (expected_idx, input) in inputs.iter().enumerate() {
            let idx = packer_packed.push(input).expect("push packed");
            assert_eq!(idx, expected_idx);
        }
        let packed = packer_packed.finish_packed().expect("finish_packed");

        let store_legacy = MemoryStore::new();
        let mut packer_legacy = ExtentPacker::new(&store_legacy, cap).expect("valid cap");
        for input in &inputs {
            packer_legacy.push(input).expect("push legacy");
        }
        let legacy = packer_legacy.finish().expect("finish");

        assert!(!packed.is_empty());
        assert_eq!(packed.len(), inputs.len());
        assert_eq!(packed.len(), legacy.len());
        assert!(packed.heap_bytes() > 0);

        for (i, input) in inputs.iter().enumerate() {
            let compact_slices = packed.run_slices(i);
            let expanded: Vec<BlobSlice> = compact_slices
                .iter()
                .map(|s| BlobSlice {
                    blob_id: packed.blobs()[s.blob_index as usize],
                    offset: s.offset,
                    len: s.len,
                })
                .collect();
            assert_eq!(expanded, legacy[i], "run {i} slices mismatch");

            let mut reconstructed = Vec::new();
            for s in compact_slices {
                let blob_id = packed.blobs()[s.blob_index as usize];
                let raw = store_packed.get(&blob_id).expect("stored blob");
                let start = s.offset as usize;
                let end = start + s.len as usize;
                reconstructed.extend_from_slice(&raw[start..end]);
            }
            assert_eq!(reconstructed.as_slice(), *input, "run {i} payload mismatch");
        }

        assert_eq!(packed.into_vec_of_vecs(), legacy);
    }
}
