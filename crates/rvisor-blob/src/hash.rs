//! Leaf-digest hashing (`Sha256Leaf`) and range verification.
//!
//! A [`BlobId`] digest is computed over the blob's list of verification-leaf SHA-256 digests
//! together with its domain separator, [`BlobClass`], leaf size, and raw length:
//!
//! ```text
//! root = SHA-256(
//!     b"rvisor-blob-v1\0"
//!     || [class as u8]
//!     || leaf_size.to_le_bytes()
//!     || raw_len.to_le_bytes()
//!     || D_0 || D_1 || ... || D_{N-1}
//! )
//! ```
//!
//! where `D_i = SHA-256(leaf_i)` and `N = raw_len.div_ceil(leaf_size)`. Multi-leaf hashing
//! uses [`rotary_sha256::hash_many`] to saturate SIMD lanes while single-leaf blobs take
//! a direct [`sha2::Sha256`] fast path.

use rvisor_protocol::{BlobClass, BlobId, BlobTag, Digest, HashAlgorithm};
use sha2::{Digest as _, Sha256};

use crate::error::BlobError;
use crate::{DEFAULT_LEAF_SIZE, MAX_LEAF_SIZE, MIN_LEAF_SIZE};

/// Domain separation prefix for `Sha256Leaf` root digest calculation.
pub const ROOT_DOMAIN_PREFIX: &[u8] = b"rvisor-blob-v1\0";

/// Binary magic header for encoded [`LeafManifest`] payloads (`"RVLM"`).
pub const LEAF_MANIFEST_MAGIC: [u8; 4] = *b"RVLM";

/// Current binary format version for [`LeafManifest`].
pub const LEAF_MANIFEST_VERSION: u16 = 1;

/// Fixed header byte size of an encoded [`LeafManifest`].
pub const LEAF_MANIFEST_HEADER_LEN: usize = 24;

/// Validate that `leaf_size` is a power of two within `[MIN_LEAF_SIZE, MAX_LEAF_SIZE]`.
pub(crate) fn validate_leaf_size(leaf_size: u32) -> Result<(), BlobError> {
    if !(MIN_LEAF_SIZE..=MAX_LEAF_SIZE).contains(&leaf_size) || !leaf_size.is_power_of_two() {
        return Err(BlobError::InvalidLeafSize(leaf_size));
    }
    Ok(())
}

/// Compute SHA-256 of a single slice using [`sha2::Sha256`].
#[inline]
pub(crate) fn sha256_single(bytes: &[u8]) -> Digest {
    Sha256::digest(bytes).into()
}

/// Invoke [`rotary_sha256::hash_many`] safely across debug and release profiles.
///
/// In unoptimized debug builds (`opt-level = 0`), `rotary_sha256`'s flat-unrolled AVX-512
/// kernel allocates >2 MiB of stack frame, overflowing default 2 MiB Rust worker thread
/// stacks (such as `cargo test` threads). Under `debug_assertions`, run it on a scoped helper
/// thread with an 8 MiB stack; in release builds (~4.4 KiB frame) invoke it directly inline.
#[inline]
fn hash_many_leaves(leaves: &[&[u8]], digests: &mut [Digest]) {
    #[cfg(debug_assertions)]
    {
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .name("rvisor-blob-hash".into())
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(s, || {
                    rotary_sha256::hash_many(leaves, digests);
                })
                .expect("spawn rotary-sha256 helper thread")
                .join()
                .expect("rotary_sha256::hash_many panicked");
        });
    }
    #[cfg(not(debug_assertions))]
    {
        rotary_sha256::hash_many(leaves, digests);
    }
}

/// Compute SHA-256 digests for a slice of leaf buffers, using `sha2` for a single leaf
/// and `rotary_sha256::hash_many` for two or more leaves.
fn hash_leaves(data: &[u8], leaf_size: usize) -> Vec<Digest> {
    if data.is_empty() {
        return Vec::new();
    }
    if data.len() <= leaf_size {
        return vec![sha256_single(data)];
    }
    let leaves: Vec<&[u8]> = data.chunks(leaf_size).collect();
    let mut digests = vec![[0u8; 32]; leaves.len()];
    hash_many_leaves(&leaves, &mut digests);
    digests
}

/// Compute the `Sha256Leaf` root digest from validated manifest fields.
fn compute_root_digest(
    class: BlobClass,
    leaf_size: u32,
    raw_len: u64,
    leaf_digests: &[Digest],
) -> Digest {
    let mut hasher = Sha256::new();
    hasher.update(ROOT_DOMAIN_PREFIX);
    hasher.update([class as u8]);
    hasher.update(leaf_size.to_le_bytes());
    hasher.update(raw_len.to_le_bytes());
    for d in leaf_digests {
        hasher.update(d);
    }
    hasher.finalize().into()
}

/// Verification-leaf manifest binding a blob's length, leaf size, and per-leaf SHA-256 digests
/// to its [`BlobId`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LeafManifest {
    pub class: BlobClass,
    pub algorithm: HashAlgorithm,
    pub leaf_size: u32,
    pub raw_len: u64,
    pub leaf_digests: Vec<Digest>,
}

impl LeafManifest {
    /// Hash `data` with the given `leaf_size` and return its [`BlobId`] and [`LeafManifest`].
    pub fn compute(
        class: BlobClass,
        data: &[u8],
        leaf_size: u32,
    ) -> Result<(BlobId, Self), BlobError> {
        validate_leaf_size(leaf_size)?;
        let leaf_digests = hash_leaves(data, leaf_size as usize);
        let manifest = Self {
            class,
            algorithm: HashAlgorithm::Sha256Leaf,
            leaf_size,
            raw_len: data.len() as u64,
            leaf_digests,
        };
        let id = manifest.blob_id()?;
        Ok((id, manifest))
    }

    /// Validate internal invariants of this manifest (`leaf_size`, `algorithm`, and leaf count).
    pub fn validate(&self) -> Result<(), BlobError> {
        validate_leaf_size(self.leaf_size)?;
        match self.algorithm {
            HashAlgorithm::Sha256Leaf => {}
        }
        let expected_leaves = self.raw_len.div_ceil(u64::from(self.leaf_size));
        if self.leaf_digests.len() as u64 != expected_leaves {
            return Err(BlobError::InvalidFormat(format!(
                "leaf_digests length {} does not match raw_len {} / leaf_size {} (expected {expected_leaves})",
                self.leaf_digests.len(),
                self.raw_len,
                self.leaf_size
            )));
        }
        Ok(())
    }

    /// Return the expected uncompressed byte length of leaf `leaf_index`, accounting for a
    /// potentially partial final leaf.
    pub fn expected_leaf_len(&self, leaf_index: usize) -> Result<usize, BlobError> {
        self.validate()?;
        let count = self.leaf_digests.len();
        if leaf_index >= count {
            return Err(BlobError::OutOfBounds {
                offset: leaf_index as u64,
                len: 1,
                total: count as u64,
            });
        }
        if leaf_index + 1 < count {
            Ok(self.leaf_size as usize)
        } else {
            let rem = (self.raw_len % u64::from(self.leaf_size)) as usize;
            Ok(if rem == 0 {
                self.leaf_size as usize
            } else {
                rem
            })
        }
    }

    /// Compute the [`BlobId`] committed to by this manifest.
    pub fn blob_id(&self) -> Result<BlobId, BlobError> {
        self.validate()?;
        let root =
            compute_root_digest(self.class, self.leaf_size, self.raw_len, &self.leaf_digests);
        Ok(BlobId::new(BlobTag::new(self.algorithm, self.class), root))
    }

    /// Verify that this manifest hashes to `expected`.
    pub fn verify_id(&self, expected: &BlobId) -> Result<(), BlobError> {
        let _alg = expected.tag.algorithm()?;
        let actual = self.blob_id()?;
        if actual != *expected {
            return Err(BlobError::BlobIdMismatch {
                expected: *expected,
                actual,
            });
        }
        Ok(())
    }

    /// Verify a single leaf's raw bytes against its expected length and digest in this manifest.
    pub fn verify_leaf(&self, leaf_index: usize, leaf_bytes: &[u8]) -> Result<(), BlobError> {
        let expected_len = self.expected_leaf_len(leaf_index)?;
        if leaf_bytes.len() != expected_len {
            return Err(BlobError::LengthMismatch {
                expected: expected_len as u64,
                actual: leaf_bytes.len() as u64,
            });
        }
        let actual = sha256_single(leaf_bytes);
        let expected = self.leaf_digests[leaf_index];
        if actual != expected {
            return Err(BlobError::DigestMismatch { expected, actual });
        }
        Ok(())
    }

    /// Verify a leaf-aligned byte range `[byte_offset, byte_offset + bytes.len())` against
    /// this manifest.
    ///
    /// `byte_offset` must be a multiple of `leaf_size`, and `byte_offset + bytes.len()` must
    /// either be a multiple of `leaf_size` or equal to `self.raw_len` (when covering the final
    /// partial leaf). Multi-leaf spans are hashed in parallel with [`rotary_sha256::hash_many`].
    pub fn verify_range(&self, byte_offset: u64, bytes: &[u8]) -> Result<(), BlobError> {
        self.validate()?;
        let leaf_size_u64 = u64::from(self.leaf_size);
        let len_u64 = bytes.len() as u64;
        let end = byte_offset
            .checked_add(len_u64)
            .ok_or(BlobError::OutOfBounds {
                offset: byte_offset,
                len: len_u64,
                total: self.raw_len,
            })?;
        if end > self.raw_len {
            return Err(BlobError::OutOfBounds {
                offset: byte_offset,
                len: len_u64,
                total: self.raw_len,
            });
        }
        if !byte_offset.is_multiple_of(leaf_size_u64) {
            return Err(BlobError::UnalignedRange {
                offset: byte_offset,
                len: len_u64,
                leaf_size: self.leaf_size,
            });
        }
        if bytes.is_empty() {
            return Ok(());
        }
        if end < self.raw_len && !end.is_multiple_of(leaf_size_u64) {
            return Err(BlobError::UnalignedRange {
                offset: byte_offset,
                len: len_u64,
                leaf_size: self.leaf_size,
            });
        }

        let start_leaf = (byte_offset / leaf_size_u64) as usize;
        let actual_digests = hash_leaves(bytes, self.leaf_size as usize);
        for (i, actual) in actual_digests.into_iter().enumerate() {
            let expected = self.leaf_digests[start_leaf + i];
            if actual != expected {
                return Err(BlobError::DigestMismatch { expected, actual });
            }
        }
        Ok(())
    }

    /// Encode this manifest into its canonical binary representation.
    ///
    /// Layout:
    /// - `0..4`: `b"RVLM"`
    /// - `4..6`: `version: u16 = 1` (LE)
    /// - `6`: `class: u8`
    /// - `7`: `algorithm: u8`
    /// - `8..12`: `leaf_size: u32` (LE)
    /// - `12..20`: `raw_len: u64` (LE)
    /// - `20..24`: `leaf_count: u32` (LE)
    /// - `24..`: `leaf_count` × 32-byte digests
    pub fn encode(&self) -> Vec<u8> {
        let leaf_count =
            u32::try_from(self.leaf_digests.len()).expect("leaf_count exceeds u32::MAX");
        let mut out = Vec::with_capacity(LEAF_MANIFEST_HEADER_LEN + self.leaf_digests.len() * 32);
        self.encode_into(&mut out, leaf_count);
        out
    }

    pub(crate) fn encode_into(&self, out: &mut Vec<u8>, leaf_count: u32) {
        out.extend_from_slice(&LEAF_MANIFEST_MAGIC);
        out.extend_from_slice(&LEAF_MANIFEST_VERSION.to_le_bytes());
        out.push(self.class as u8);
        out.push(self.algorithm as u8);
        out.extend_from_slice(&self.leaf_size.to_le_bytes());
        out.extend_from_slice(&self.raw_len.to_le_bytes());
        out.extend_from_slice(&leaf_count.to_le_bytes());
        for digest in &self.leaf_digests {
            out.extend_from_slice(digest);
        }
    }

    /// Decode a [`LeafManifest`] from `bytes`, strictly rejecting trailing bytes, overflow,
    /// invalid leaf size, or mismatched leaf counts.
    pub fn decode(bytes: &[u8]) -> Result<Self, BlobError> {
        let (manifest, consumed) = Self::decode_prefix(bytes)?;
        if consumed != bytes.len() {
            return Err(BlobError::InvalidFormat(format!(
                "leaf manifest has {} trailing bytes",
                bytes.len() - consumed
            )));
        }
        Ok(manifest)
    }

    /// Decode a [`LeafManifest`] from the front of `bytes`, returning `(manifest, bytes_consumed)`.
    pub(crate) fn decode_prefix(bytes: &[u8]) -> Result<(Self, usize), BlobError> {
        if bytes.len() < LEAF_MANIFEST_HEADER_LEN {
            return Err(BlobError::BufferTooShort {
                expected: LEAF_MANIFEST_HEADER_LEN,
                actual: bytes.len(),
            });
        }

        let magic: [u8; 4] = bytes[0..4].try_into().expect("4 bytes");
        if magic != LEAF_MANIFEST_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: LEAF_MANIFEST_MAGIC,
                actual: magic,
            });
        }

        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != LEAF_MANIFEST_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "leaf_manifest",
                version,
            });
        }

        let class = match bytes[6] {
            0 => BlobClass::Data,
            1 => BlobClass::Index,
            v => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "leaf_manifest.class",
                    value: u64::from(v),
                });
            }
        };

        let algorithm = match bytes[7] {
            1 => HashAlgorithm::Sha256Leaf,
            v => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "leaf_manifest.algorithm",
                    value: u64::from(v),
                });
            }
        };

        let leaf_size = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
        validate_leaf_size(leaf_size)?;

        let raw_len = u64::from_le_bytes(bytes[12..20].try_into().expect("8 bytes"));
        let leaf_count = u32::from_le_bytes(bytes[20..24].try_into().expect("4 bytes"));

        let expected_leaves = raw_len.div_ceil(u64::from(leaf_size));
        if u64::from(leaf_count) != expected_leaves {
            return Err(BlobError::InvalidFormat(format!(
                "leaf_manifest leaf_count {leaf_count} does not match raw_len {raw_len} / leaf_size {leaf_size} (expected {expected_leaves})"
            )));
        }

        let leaf_count_usize = leaf_count as usize;
        let digests_len = leaf_count_usize.checked_mul(32).ok_or_else(|| {
            BlobError::InvalidFormat("leaf_manifest digest table overflow".into())
        })?;
        let total_len = LEAF_MANIFEST_HEADER_LEN
            .checked_add(digests_len)
            .ok_or_else(|| {
                BlobError::InvalidFormat("leaf_manifest total length overflow".into())
            })?;
        if bytes.len() < total_len {
            return Err(BlobError::BufferTooShort {
                expected: total_len,
                actual: bytes.len(),
            });
        }

        let mut leaf_digests = Vec::with_capacity(leaf_count_usize);
        let (chunks, _) = bytes[LEAF_MANIFEST_HEADER_LEN..total_len].as_chunks::<32>();
        leaf_digests.extend_from_slice(chunks);

        Ok((
            Self {
                class,
                algorithm,
                leaf_size,
                raw_len,
                leaf_digests,
            },
            total_len,
        ))
    }
}

/// Hash `data` under [`DEFAULT_LEAF_SIZE`] for the specified [`BlobClass`].
pub fn hash_blob(class: BlobClass, data: &[u8]) -> BlobId {
    hash_blob_with_leaf_size(class, data, DEFAULT_LEAF_SIZE)
        .expect("DEFAULT_LEAF_SIZE is always a valid power of two")
}

/// Hash opaque bytes as a [`BlobClass::Data`] blob using [`DEFAULT_LEAF_SIZE`].
pub fn hash_data(data: &[u8]) -> BlobId {
    hash_blob(BlobClass::Data, data)
}

/// Hash an encoded index envelope as a [`BlobClass::Index`] blob using [`DEFAULT_LEAF_SIZE`].
pub fn hash_index(data: &[u8]) -> BlobId {
    hash_blob(BlobClass::Index, data)
}

/// Hash `data` with an explicit verification leaf size.
pub fn hash_blob_with_leaf_size(
    class: BlobClass,
    data: &[u8],
    leaf_size: u32,
) -> Result<BlobId, BlobError> {
    let (id, _) = LeafManifest::compute(class, data, leaf_size)?;
    Ok(id)
}
