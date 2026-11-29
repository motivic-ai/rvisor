//! Recall policy, chunked publish-with-progress orchestration, and outcome types (`B:F16.3`).
//!
//! During a file lease recall, dirty extents are uploaded and published in bounded chunks
//! (`recall_chunk_bytes`), emitting [`crate::VolumeRequest::ReportRecallProgress`] after
//! every chunk with strictly decreasing `bytes_remaining` so large publishes are never
//! prematurely revoked by the short silence timeout.
//!
//! If the service rejects a publish with [`crate::VolumeClientError::StaleLeaseEpoch`], the
//! lease is marked revoked and all remaining dirty pages are preserved locally with their
//! original base extent versions and strict version checking enabled.

use crate::proto::{DirLeaseEpoch, InodeId, LeaseEpoch};

/// Default chunk size (256 KiB) for chunked recall publishes and progress heartbeats.
pub const DEFAULT_RECALL_CHUNK_BYTES: usize = 256 * 1024;

/// Policy governing how an active writable shared mapping (`MAP_SHARED | PROT_WRITE`)
/// behaves when its backing `Exclusive` file lease is recalled (`B:F14.3`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum SharedMmapRecallPolicy {
    /// Publish dirty data, revoke the writable shared mapping cleanly, hand over locks,
    /// and release the exclusive lease.
    #[default]
    RevokeAfterPublish,
    /// Publish dirty data and refuse the lease downgrade while a writable shared mapping
    /// remains mapped (returning `Err(VolumeClientError::SharedMmapRefused)`).
    RefuseDowngrade,
}

/// Outcome of handling a file lease recall (`SharedVolumeMount::handle_file_recall`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileRecallOutcome {
    /// Dirty chunks published (with progress heartbeats), local locks handed over, and lease
    /// released cleanly.
    Released {
        inode: InodeId,
        epoch: LeaseEpoch,
        chunks_published: usize,
        bytes_published: u64,
        progress_reports_sent: usize,
        locks_handed_over: usize,
        shared_mmap_revoked: bool,
    },
    /// The service had already revoked the lease (`StaleLeaseEpoch`); local lease is marked
    /// revoked and all unpublished dirty bytes are preserved locally with base versions.
    RevokedPreservedDirty {
        inode: InodeId,
        epoch: LeaseEpoch,
        preserved_dirty_bytes: u64,
        preserved_dirty_pages: usize,
    },
    /// Recall notice did not match any currently held local lease (already released or stale).
    AlreadyReleased { inode: InodeId, epoch: LeaseEpoch },
}

impl FileRecallOutcome {
    /// Returns `true` if the lease was found revoked and dirty data was preserved locally.
    pub const fn is_revoked(&self) -> bool {
        matches!(self, Self::RevokedPreservedDirty { .. })
    }
}

/// Outcome of handling a directory lease recall (`SharedVolumeMount::handle_dir_recall`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirRecallOutcome {
    /// Pending directory batch flushed and directory lease released cleanly.
    Released {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
        ops_flushed: u32,
    },
    /// Directory lease had already been revoked by the service (`StaleLeaseEpoch`).
    Revoked {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
    /// Recall notice did not match any currently held local directory lease.
    AlreadyReleased {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
}

/// Unified outcome returned by `SharedVolumeMount::poll_and_handle_recalls`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecallOutcome {
    File(FileRecallOutcome),
    Dir(DirRecallOutcome),
}
