#![forbid(unsafe_code)]

//! Error types for `rvisor-warden-snapshot`.

use core::fmt;

use rvisor_blob::BlobError;
use rvisor_kernel_core::HostError;
use rvisor_kernel_frames::FrameError;
use rvisor_kernel_mm::MmError;
use rvisor_kernel_table::PersistError;
use rvisor_kernel_task::StopWorldError;

/// Unified error type returned by snapshot manifest, extent tree, profile,
/// schema upgrade, capture, fork, restore, and pass-scheduling operations.
#[derive(Debug)]
pub enum SnapshotError {
    /// Underlying blob store or envelope error.
    Blob(BlobError),
    /// Table snapshot encoding, decoding, or schema-upgrade error.
    Persist(PersistError),
    /// Host boundary error (Rule H1).
    Host(HostError),
    /// Guest frame / extent pool error.
    Frame(FrameError),
    /// Address space / file-mapping manager error.
    Mm(MmError),
    /// Stop-the-world timed out (for example, waiting on a `WaitKind::Short`
    /// wait). The sandbox was cleanly resumed unharmed.
    StopTimedOut,
    /// Invalid [`crate::SnapshotParts`] combination (for example, missing
    /// `FILESYSTEM`, unknown bits, or `GPU` set without `MEMORY`).
    InvalidParts(&'static str),
    /// Malformed or inconsistent manifest envelope/payload.
    InvalidManifest(String),
    /// Malformed or inconsistent extent tree node/envelope.
    InvalidExtentTree(String),
    /// Malformed or inconsistent `BlobProfile` envelope/payload.
    InvalidProfile(String),
    /// Attempted to encode or validate TLS/transient secrets inside a durable
    /// manifest.
    TransientSecretsForbiddenInDurable,
    /// Manifest requires a newer warden build than the currently running build.
    IncompatibleBuild { required: u32, current: u32 },
    /// No registered upgrade path exists in [`crate::SchemaRegistry`] for a
    /// table from `from_epoch` to `to_epoch`.
    SchemaUpgradeMissing {
        table_name: String,
        from_epoch: u32,
        to_epoch: u32,
    },
    /// A registered schema upgrade failed during planning or row migration.
    SchemaUpgradeFailed {
        table_name: String,
        from_epoch: u32,
        to_epoch: u32,
        reason: String,
    },
    /// A restore or clone hook returned an error.
    HookFailed { hook_name: String, reason: String },
    /// Expected table entry was missing from the manifest or restore targets.
    TableNotFound(String),
    /// Caller supplied invalid arguments.
    InvalidArgument(String),
    /// A task carries state the manifest cannot describe; nothing was captured.
    UnsupportedTaskState(&'static str),
    /// The restoring host CPU lacks features or cache geometry required by the
    /// manifest's recorded `guest_cpu` descriptor (Issue #457).
    IncompatibleGuestCpu(String),
    /// Refused arm64 snapshot capture because host pointer-authentication (PAC)
    /// address keys are not disabled for guest stubs (`guest_pac_keys_disabled() == false`).
    PacKeysNotDisabled,
}

impl From<BlobError> for SnapshotError {
    fn from(err: BlobError) -> Self {
        Self::Blob(err)
    }
}

impl From<PersistError> for SnapshotError {
    fn from(err: PersistError) -> Self {
        Self::Persist(err)
    }
}

impl From<HostError> for SnapshotError {
    fn from(err: HostError) -> Self {
        Self::Host(err)
    }
}

impl From<FrameError> for SnapshotError {
    fn from(err: FrameError) -> Self {
        Self::Frame(err)
    }
}

impl From<MmError> for SnapshotError {
    fn from(err: MmError) -> Self {
        Self::Mm(err)
    }
}

impl From<StopWorldError> for SnapshotError {
    fn from(err: StopWorldError) -> Self {
        match err {
            StopWorldError::TimedOut => Self::StopTimedOut,
        }
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blob(e) => write!(f, "snapshot blob error: {e}"),
            Self::Persist(e) => write!(f, "snapshot table persistence error: {e}"),
            Self::Host(e) => write!(f, "snapshot host error: {e}"),
            Self::Frame(e) => write!(f, "snapshot frame pool error: {e}"),
            Self::Mm(e) => write!(f, "snapshot memory manager error: {e}"),
            Self::StopTimedOut => write!(
                f,
                "stop-the-world timed out before all tasks reached safe points"
            ),
            Self::InvalidParts(msg) => write!(f, "invalid snapshot parts: {msg}"),
            Self::InvalidManifest(msg) => write!(f, "invalid snapshot manifest: {msg}"),
            Self::InvalidExtentTree(msg) => write!(f, "invalid extent tree: {msg}"),
            Self::InvalidProfile(msg) => write!(f, "invalid BlobProfile: {msg}"),
            Self::TransientSecretsForbiddenInDurable => write!(
                f,
                "durable snapshot manifests must not carry TLS secrets or transient session keys"
            ),
            Self::IncompatibleBuild { required, current } => write!(
                f,
                "manifest requires minimum warden build {required}, but current build is {current}"
            ),
            Self::SchemaUpgradeMissing {
                table_name,
                from_epoch,
                to_epoch,
            } => write!(
                f,
                "no registered schema upgrade path for table `{table_name}` from epoch {from_epoch} to {to_epoch}"
            ),
            Self::SchemaUpgradeFailed {
                table_name,
                from_epoch,
                to_epoch,
                reason,
            } => write!(
                f,
                "schema upgrade failed for table `{table_name}` (epoch {from_epoch} -> {to_epoch}): {reason}"
            ),
            Self::HookFailed { hook_name, reason } => {
                write!(f, "snapshot hook `{hook_name}` failed: {reason}")
            }
            Self::TableNotFound(name) => write!(f, "snapshot table not found: `{name}`"),
            Self::InvalidArgument(msg) => write!(f, "invalid snapshot argument: {msg}"),
            Self::UnsupportedTaskState(what) => {
                write!(f, "snapshot refused, task state is not carried yet: {what}")
            }
            Self::IncompatibleGuestCpu(reason) => {
                write!(f, "incompatible host CPU for snapshot restore: {reason}")
            }
            Self::PacKeysNotDisabled => write!(
                f,
                "arm64 snapshot refused: host pointer-authentication (PAC) address keys are not disabled for guest stubs"
            ),
        }
    }
}

impl std::error::Error for SnapshotError {}
