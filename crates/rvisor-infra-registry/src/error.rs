//! Error types for `rvisor-infra-registry`.

use std::fmt;
use std::io;

use rvisor_blob::{BlobError, BlobId, FamilyId, format_key};

/// Why a blob reference encountered during garbage-collection mark was broken.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DanglingReason {
    /// A referenced `BlobClass::Index` blob was missing from the store.
    MissingIndexBlob,
    /// A referenced `BlobClass::Data` blob was missing from the store.
    MissingDataBlob,
    /// A referenced `BlobClass::Index` blob existed but failed envelope parsing or verification.
    InvalidIndexEnvelope(String),
}

impl fmt::Display for DanglingReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingIndexBlob => write!(f, "missing index blob"),
            Self::MissingDataBlob => write!(f, "missing data blob"),
            Self::InvalidIndexEnvelope(msg) => write!(f, "invalid index envelope: {msg}"),
        }
    }
}

/// A broken or missing blob reference discovered during GC traversal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DanglingRef {
    /// The parent `BlobClass::Index` blob that held this reference, or `None` if it was a root.
    pub parent: Option<BlobId>,
    /// The missing or unreadable target blob.
    pub missing: BlobId,
    /// Reason the reference is considered dangling.
    pub reason: DanglingReason,
}

impl fmt::Display for DanglingRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let missing_str =
            format_key(&self.missing).unwrap_or_else(|_| format!("{:?}", self.missing));
        match self.parent {
            Some(parent) => {
                let parent_str = format_key(&parent).unwrap_or_else(|_| format!("{parent:?}"));
                write!(f, "{missing_str} (from {parent_str}): {}", self.reason)
            }
            None => write!(f, "{missing_str} (root): {}", self.reason),
        }
    }
}

/// Errors returned by manifest registry, root provider, uploader, and GC operations.
#[derive(Debug)]
pub enum RegistryError {
    /// Garbage collector timing parameters violate the dedupe-vs-GC safety invariant.
    InvalidGcConfig(String),
    /// Caller passed an invalid argument (empty identifier, zero `BlobId`, invalid epoch range).
    InvalidInput(String),
    /// Requested registry item does not exist.
    NotFound(String),
    /// A signed warden build failed signature or trust-store authorization checks.
    UnauthorizedBuild(String),
    /// A warden build manifest blob was missing, tampered, mismatched, or regressed.
    BuildVerificationFailed(String),
    /// A registration named a blob that is in no store global mark reads roots from.
    BlobNotUploaded(BlobId),
    /// A registration found the snapshot's lease lapsed, so GC may have swept what it references.
    LeaseLapsed(BlobId),
    /// A family's base image is still uploaded, with everything it references, so it stays pinned.
    BaseImageInUse(FamilyId),
    /// GC sweep is temporarily paused (for example during a planned region evacuation).
    SweepPaused { reason: String },
    /// Target region is currently fenced in blackout state and cannot accept evacuation traffic.
    RegionBlackout { region: String },
    /// Underlying blob store or envelope error.
    Blob(BlobError),
    /// A live root provider failed during mark; GC aborts fail-closed and deletes nothing.
    RootSource {
        source: &'static str,
        message: String,
    },
    /// Mark encountered missing or unreadable index blobs while `abort_on_missing_index` is enabled.
    MarkAborted { dangling_refs: Vec<DanglingRef> },
    /// Persisted registry state file is corrupt or has an unsupported format version.
    StateFormat(String),
    /// Underlying filesystem or network I/O error.
    Io(io::Error),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidGcConfig(msg) => write!(f, "invalid GC configuration: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid registry input: {msg}"),
            Self::NotFound(msg) => write!(f, "registry entry not found: {msg}"),
            Self::UnauthorizedBuild(msg) => write!(f, "unauthorized warden build: {msg}"),
            Self::BuildVerificationFailed(msg) => {
                write!(f, "warden build verification failed: {msg}")
            }
            Self::BlobNotUploaded(id) => write!(
                f,
                "blob {} is not in the store; upload it before registering it",
                format_key(id).unwrap_or_else(|_| format!("{id:?}"))
            ),
            Self::LeaseLapsed(id) => write!(
                f,
                "the lease of snapshot {} has lapsed; upload it and every blob it references again, then register it again",
                format_key(id).unwrap_or_else(|_| format!("{id:?}"))
            ),
            Self::BaseImageInUse(fid) => write!(
                f,
                "the base image of family {} is still uploaded and whole; only a lost one can be unpinned",
                fid.0
            ),
            Self::SweepPaused { reason } => write!(f, "GC sweep is paused: {reason}"),
            Self::RegionBlackout { region } => {
                write!(f, "region '{region}' is in blackout state")
            }
            Self::Blob(err) => write!(f, "blob error: {err}"),
            Self::RootSource { source, message } => {
                write!(f, "root source '{source}' failed: {message}")
            }
            Self::MarkAborted { dangling_refs } => write!(
                f,
                "GC mark aborted due to {} dangling/unreadable index reference(s)",
                dangling_refs.len()
            ),
            Self::StateFormat(msg) => write!(f, "corrupt registry state: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for RegistryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Blob(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<BlobError> for RegistryError {
    fn from(err: BlobError) -> Self {
        Self::Blob(err)
    }
}

impl From<io::Error> for RegistryError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
