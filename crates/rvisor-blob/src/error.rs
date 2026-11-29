//! Error types for `rvisor-blob`.

use std::fmt;
use std::io;

use rvisor_protocol::{BlobClass, BlobId, Digest, WireError};

use crate::key::hex_encode;

/// Errors returned by `rvisor-blob` hashing, framing, envelope, split, and store operations.
#[derive(Debug)]
pub enum BlobError {
    /// A [`BlobId`](rvisor_protocol::BlobId) carried an invalid or unsupported [`BlobTag`](rvisor_protocol::BlobTag).
    InvalidBlobTag(WireError),
    /// A formatted blob key did not match `d/<64-hex>` or `i/<64-hex>`.
    InvalidKey(String),
    /// Hexadecimal digest string had wrong length or non-lowercase-hex characters.
    InvalidHex(String),
    /// Leaf size was not a power of two within `[MIN_LEAF_SIZE, MAX_LEAF_SIZE]`.
    InvalidLeafSize(u32),
    /// Blob cap was zero or exceeded `u32::MAX`.
    InvalidBlobCap(usize),
    /// Input buffer ended before the required header or body length.
    BufferTooShort { expected: usize, actual: usize },
    /// Binary header magic bytes did not match expected constant.
    InvalidMagic { expected: [u8; 4], actual: [u8; 4] },
    /// Format version is outside the supported version window.
    UnsupportedVersion { kind: &'static str, version: u16 },
    /// Reserved flags field contained non-zero bits.
    NonZeroFlags { kind: &'static str, flags: u32 },
    /// Enum discriminant was unrecognized.
    InvalidDiscriminant { field: &'static str, value: u64 },
    /// Binary payload or structure failed validation (e.g. overflow, trailing bytes, invalid UTF-8).
    InvalidFormat(String),
    /// Blob had a different [`BlobClass`] than required by the operation.
    InvalidBlobClass {
        expected: BlobClass,
        actual: BlobClass,
    },
    /// Computed leaf digest did not match the manifest digest.
    DigestMismatch { expected: Digest, actual: Digest },
    /// Computed [`BlobId`] did not match the expected [`BlobId`].
    BlobIdMismatch { expected: BlobId, actual: BlobId },
    /// Byte length did not match the expected length.
    LengthMismatch { expected: u64, actual: u64 },
    /// Requested byte range or leaf index exceeded blob bounds.
    OutOfBounds { offset: u64, len: u64, total: u64 },
    /// Range verification offset or end was not aligned to leaf boundaries.
    UnalignedRange {
        offset: u64,
        len: u64,
        leaf_size: u32,
    },
    /// Frame compression or decompression failed.
    CompressionError(String),
    /// Requested blob does not exist in the store.
    NotFound(BlobId),
    /// Conditional delete failed because the stored version did not match `expected_version`.
    VersionMismatch {
        id: BlobId,
        expected: String,
        actual: Option<String>,
    },
    /// Invalid store or transport configuration.
    InvalidConfig(String),
    /// Remote HTTP backend returned an unexpected status code.
    HttpStatus { status: u16, message: String },
    /// Tiered write did not meet its durability requirement.
    DurabilityNotMet(String),
    /// Access to an external bucket object was denied (invalid grant, prefix escape, or auth failure).
    Unauthorized(String),
    /// Requested external bucket object does not exist.
    ExternalNotFound { bucket: String, key: String },
    /// Pinned external bucket object changed or disappeared before/during a ranged read.
    ExternalContentChanged {
        bucket: String,
        key: String,
        expected_pin: String,
    },
    /// Underlying filesystem or I/O error.
    Io(io::Error),
}

impl fmt::Display for BlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBlobTag(err) => write!(f, "invalid blob tag: {err}"),
            Self::InvalidKey(msg) => write!(f, "invalid blob key: {msg}"),
            Self::InvalidHex(msg) => write!(f, "invalid hex digest: {msg}"),
            Self::InvalidLeafSize(size) => write!(
                f,
                "invalid leaf size {size}: must be a power of two in [4096, 1048576]"
            ),
            Self::InvalidBlobCap(cap) => {
                write!(f, "invalid blob cap {cap}: must be in 1..=u32::MAX")
            }
            Self::BufferTooShort { expected, actual } => {
                write!(
                    f,
                    "buffer too short: expected at least {expected} bytes, got {actual}"
                )
            }
            Self::InvalidMagic { expected, actual } => {
                write!(f, "invalid magic: expected {expected:?}, got {actual:?}")
            }
            Self::UnsupportedVersion { kind, version } => {
                write!(f, "unsupported {kind} version: {version}")
            }
            Self::NonZeroFlags { kind, flags } => {
                write!(f, "non-zero reserved flags in {kind}: {flags:#x}")
            }
            Self::InvalidDiscriminant { field, value } => {
                write!(f, "invalid discriminant for {field}: {value}")
            }
            Self::InvalidFormat(msg) => write!(f, "invalid format: {msg}"),
            Self::InvalidBlobClass { expected, actual } => {
                write!(
                    f,
                    "invalid blob class: expected {expected:?}, got {actual:?}"
                )
            }
            Self::DigestMismatch { expected, actual } => write!(
                f,
                "digest mismatch: expected {}, got {}",
                hex_encode(expected),
                hex_encode(actual)
            ),
            Self::BlobIdMismatch { expected, actual } => write!(
                f,
                "blob id mismatch: expected ({:?}, {}), got ({:?}, {})",
                expected.tag.class(),
                hex_encode(&expected.digest),
                actual.tag.class(),
                hex_encode(&actual.digest),
            ),
            Self::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "length mismatch: expected {expected} bytes, got {actual}"
                )
            }
            Self::OutOfBounds { offset, len, total } => write!(
                f,
                "range out of bounds: offset {offset} + len {len} exceeds total {total}"
            ),
            Self::UnalignedRange {
                offset,
                len,
                leaf_size,
            } => write!(
                f,
                "range [{offset}, {}) is not aligned to leaf size {leaf_size}",
                offset.saturating_add(*len)
            ),
            Self::CompressionError(msg) => write!(f, "compression error: {msg}"),
            Self::NotFound(id) => write!(
                f,
                "blob not found: {}/{}",
                id.tag.class().key_prefix(),
                hex_encode(&id.digest)
            ),
            Self::VersionMismatch {
                id,
                expected,
                actual,
            } => write!(
                f,
                "version mismatch for {}/{}: expected {expected:?}, actual {actual:?}",
                id.tag.class().key_prefix(),
                hex_encode(&id.digest)
            ),
            Self::InvalidConfig(msg) => write!(f, "invalid configuration: {msg}"),
            Self::HttpStatus { status, message } => {
                write!(f, "unexpected HTTP status {status}: {message}")
            }
            Self::DurabilityNotMet(msg) => write!(f, "durability requirement not met: {msg}"),
            Self::Unauthorized(msg) => write!(f, "unauthorized: {msg}"),
            Self::ExternalNotFound { bucket, key } => {
                write!(f, "external object not found: s3://{bucket}/{key}")
            }
            Self::ExternalContentChanged {
                bucket,
                key,
                expected_pin,
            } => write!(
                f,
                "external object s3://{bucket}/{key} changed from pinned {expected_pin}"
            ),
            Self::Io(err) => write!(f, "blob store I/O error: {err}"),
        }
    }
}

impl std::error::Error for BlobError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidBlobTag(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for BlobError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WireError> for BlobError {
    fn from(err: WireError) -> Self {
        Self::InvalidBlobTag(err)
    }
}
