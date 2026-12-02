//! Error types for `rvisor-image`.

use std::fmt;
use std::io;

use rvisor_blob::{BlobError, IndexKind};

use crate::format::ImageInodeId;

/// Errors returned when encoding, decoding, reading, or ingesting images.
#[derive(Debug)]
pub enum ImageError {
    /// Underlying blob store, envelope, or hash verification error.
    Blob(BlobError),
    /// Filesystem or stream I/O error.
    Io(io::Error),
    /// Envelope had a different [`IndexKind`] than expected.
    UnexpectedIndexKind(IndexKind),
    /// Binary payload ended before the required length.
    BufferTooShort { expected: usize, actual: usize },
    /// Binary image payload magic bytes did not match `b"RVIM"`.
    InvalidMagic { expected: [u8; 4], actual: [u8; 4] },
    /// Image payload version is outside the supported window.
    UnsupportedVersion(u16),
    /// Non-zero reserved flags or padding field in the binary payload.
    NonZeroReserved { field: &'static str, value: u32 },
    /// Enum discriminant in binary payload was unrecognized.
    InvalidDiscriminant { field: &'static str, value: u64 },
    /// Image binary structure or invariant validation failed.
    InvalidFormat(String),
    /// JSON parsing or schema validation failed for a manifest, layout, or config.
    InvalidJson(String),
    /// Source tar archive or OCI layout was malformed or missing required entries.
    InvalidArchive(String),
    /// Requested repository tag or OCI ref name was not present in the archive.
    TagNotFound(String),
    /// Requested inode ID does not exist in this image.
    InodeNotFound(ImageInodeId),
    /// Operation required a directory inode.
    NotADirectory(ImageInodeId),
    /// Operation required a regular file inode.
    NotARegularFile(ImageInodeId),
    /// Operation required a symlink inode.
    NotASymlink(ImageInodeId),
    /// Path resolution exceeded the maximum symlink indirection depth.
    SymlinkLoop,
    /// Invalid path argument (empty, NUL byte, or root-escaping traversal).
    InvalidPath(String),
    /// Dockerfile syntax or semantic error at a 1-based line number.
    DockerfileParse { line: usize, message: String },
    /// `.dockerignore` pattern syntax error.
    DockerIgnore(String),
    /// Invalid OCI image reference string.
    InvalidImageRef(String),
    /// OCI registry protocol, authentication, or HTTP transport error.
    Registry {
        status: Option<u16>,
        message: String,
    },
    /// Content digest verification failed for a manifest, config, or layer.
    DigestMismatch { expected: String, actual: String },
    /// Multi-platform OCI index did not contain a manifest matching the requested platform.
    PlatformNotFound {
        platform: String,
        available: Vec<String>,
    },
    /// Build plan compilation, step resolution, or cache key computation failed.
    BuildPlan(String),
    /// Required external e2fsprogs tool(s) for building a Vivid root disk were not found.
    MissingRootDiskTools { missing: Vec<String> },
    /// Requested Vivid root disk size is too small for the image and overlay.
    RootDiskTooSmall {
        requested: u64,
        required: u64,
        detail: String,
    },
    /// A Vivid root disk build exceeded a configured inode or staged-byte budget.
    RootDiskBudgetExceeded {
        budget: &'static str,
        limit: u64,
        actual: u64,
    },
    /// An external tool (`mke2fs` or `debugfs`) failed or timed out while building a root disk.
    RootDiskToolFailed { tool: &'static str, detail: String },
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blob(err) => write!(f, "blob error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::UnexpectedIndexKind(kind) => {
                write!(f, "unexpected IndexEnvelope kind: {kind:?}")
            }
            Self::BufferTooShort { expected, actual } => write!(
                f,
                "image buffer too short: expected at least {expected} bytes, got {actual}"
            ),
            Self::InvalidMagic { expected, actual } => {
                write!(
                    f,
                    "invalid image magic: expected {expected:?}, got {actual:?}"
                )
            }
            Self::UnsupportedVersion(v) => write!(f, "unsupported image format version: {v}"),
            Self::NonZeroReserved { field, value } => {
                write!(f, "non-zero reserved field {field}: {value:#x}")
            }
            Self::InvalidDiscriminant { field, value } => {
                write!(f, "invalid discriminant for {field}: {value}")
            }
            Self::InvalidFormat(msg) => write!(f, "invalid image format: {msg}"),
            Self::InvalidJson(msg) => write!(f, "invalid JSON: {msg}"),
            Self::InvalidArchive(msg) => write!(f, "invalid image archive: {msg}"),
            Self::TagNotFound(tag) => write!(f, "image tag not found: {tag}"),
            Self::InodeNotFound(ino) => write!(f, "image inode not found: {ino}"),
            Self::NotADirectory(ino) => write!(f, "inode {ino} is not a directory"),
            Self::NotARegularFile(ino) => write!(f, "inode {ino} is not a regular file"),
            Self::NotASymlink(ino) => write!(f, "inode {ino} is not a symlink"),
            Self::SymlinkLoop => write!(f, "too many levels of symbolic links"),
            Self::InvalidPath(msg) => write!(f, "invalid path: {msg}"),
            Self::DockerfileParse { line, message } => {
                write!(f, "Dockerfile parse error at line {line}: {message}")
            }
            Self::DockerIgnore(msg) => write!(f, "invalid .dockerignore pattern: {msg}"),
            Self::InvalidImageRef(msg) => write!(f, "invalid image reference: {msg}"),
            Self::Registry {
                status: Some(code),
                message,
            } => write!(f, "OCI registry error (HTTP {code}): {message}"),
            Self::Registry {
                status: None,
                message,
            } => write!(f, "OCI registry error: {message}"),
            Self::DigestMismatch { expected, actual } => {
                write!(f, "digest mismatch: expected {expected}, got {actual}")
            }
            Self::PlatformNotFound {
                platform,
                available,
            } => write!(
                f,
                "no manifest matching platform {platform} (available: {})",
                available.join(", ")
            ),
            Self::BuildPlan(msg) => write!(f, "build plan error: {msg}"),
            Self::MissingRootDiskTools { missing } => write!(
                f,
                "missing required root disk tool(s): {}",
                missing.join(", ")
            ),
            Self::RootDiskTooSmall {
                requested,
                required,
                detail,
            } => write!(
                f,
                "root disk size {requested} bytes is too small (need at least {required} bytes): {detail}"
            ),
            Self::RootDiskBudgetExceeded {
                budget,
                limit,
                actual,
            } => write!(
                f,
                "root disk staging exceeded {budget} budget ({actual} > {limit})"
            ),
            Self::RootDiskToolFailed { tool, detail } => {
                write!(f, "root disk tool `{tool}` failed: {detail}")
            }
        }
    }
}

impl std::error::Error for ImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Blob(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<BlobError> for ImageError {
    fn from(err: BlobError) -> Self {
        Self::Blob(err)
    }
}

impl From<io::Error> for ImageError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
