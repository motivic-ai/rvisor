//! Lazy memory restore, `BlobProfile` warm preload, S5a resume hooks & clock
//! rebase, and S5b clone specialization (`new_job_id`, RNG reseed,
//! `sandbox_epoch` bump, eager socket/waiter/epoll resets).
//!
//! # Depth-Independent Restore (Issue #100)
//! Restoring from a snapshot at depth 1, 10, or 100 opens ONLY that snapshot's
//! own [`SnapshotManifest`], its [`TableImageIndex`] blobs, and its single
//! persistent CoW [`ExtentTreeReader`] root — **parent manifests are NEVER read
//! on restore**.

mod backing;
mod engine;
mod shared;

use rvisor_kernel_core::ObjectKind;
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::{
    PersistError, Table, TableSchemaDescriptor, TableSchemaUpgrade, TableSnapshotInfo,
};
use rvisor_kernel_task::ClockOffsets;
use rvisor_protocol::JobId;

use crate::error::SnapshotError;
#[cfg(doc)]
use crate::extent_tree::ExtentTreeReader;
use crate::manifest::SnapshotManifest;
#[cfg(doc)]
use crate::manifest::TableImageIndex;

pub use backing::{
    BackingStatsSnapshot, DEFAULT_PRELOAD_MAX_GAP_BYTES, DEFAULT_PRELOAD_MAX_READ_BYTES,
    PreloadReport, SnapshotExtentBacking, WAN_PRELOAD_MAX_GAP_BYTES, WarmPageCache, WarmPageSlice,
};
pub use engine::{RestoreInput, RestoreOptions, RestoreResult};

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

/// Mode selected when restoring a [`SnapshotManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RestoreMode {
    /// S5a Resume (stop/resume, move, upgrade, restart from pass): keeps job
    /// identity, rebases clocks, and rebuilds host-side resources.
    Resume,
    /// S5b Clone (template create, fork): assigns `new_job_id`, rewrites
    /// identity, reseeds RNG via `host().fill_random`, bumps `sandbox_epoch`,
    /// notifies waiters, and invokes clone reset hooks.
    Clone {
        new_job_id: JobId,
        new_network_identity: Option<String>,
    },
}

/// Context passed to every registered [`HostResourceRebuilder`] (S5a / X2 seam)
/// on both `Resume` and `Clone`.
pub struct RebuildContext<'a> {
    pub manifest: &'a SnapshotManifest,
    pub mode: &'a RestoreMode,
    pub effective_job_id: JobId,
    pub clock_offsets: ClockOffsets,
    pub sandbox_epoch: u64,
}

/// X2 seam implemented by subsystems holding host-side resources (open files,
/// timers, rings, sockets) so restore cleanly rebuilds them on both `Resume`
/// and `Clone` (Package S5a).
pub trait HostResourceRebuilder: Send + Sync {
    fn name(&self) -> &str;
    fn rebuild(&self, ctx: &RebuildContext<'_>) -> Result<(), SnapshotError>;
}

/// Hook invoked exclusively during `RestoreMode::Clone` (and `fork_in_memory`)
/// to rewrite sandbox/job identity metadata (Package S5b).
pub trait IdentityRewriteHook: Send + Sync {
    fn name(&self) -> &str;
    fn rewrite_identity(
        &self,
        new_job_id: JobId,
        new_network_identity: Option<&str>,
    ) -> Result<(), SnapshotError>;
}

/// Context passed to every registered [`CloneResetHook`] on `RestoreMode::Clone`
/// (never invoked on `Resume`).
pub struct CloneContext<'a> {
    pub new_job_id: JobId,
    pub new_network_identity: Option<&'a str>,
    pub sandbox_epoch: u64,
    pub reseeded_rng_seed: [u8; 32],
    pub clock_offsets: ClockOffsets,
}

/// Clone-only reset hook (Package S5b): eager TCP/socket reset, waiter
/// notification, and epoll epoch rescan/bump.
pub trait CloneResetHook: Send + Sync {
    fn name(&self) -> &str;
    fn on_clone_reset(&self, ctx: &CloneContext<'_>) -> Result<(), SnapshotError>;
}

/// Safe abstraction over any mutable target [`rvisor_kernel_table::Table<K>`]
/// being restored from a snapshot manifest.
pub trait SnapshotTableTarget {
    fn table_name(&self) -> &str;
    fn target_schema(&self) -> TableSchemaDescriptor;
    fn restore_from_images(
        &mut self,
        base_bytes: &[u8],
        deltas: &[&[u8]],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<TableSnapshotInfo, PersistError>;
}

/// Mutable adapter exposing `&mut Table<K>` as a [`SnapshotTableTarget`].
pub struct TableTarget<'a, K: ObjectKind> {
    name: String,
    table: &'a mut Table<K>,
}

impl<'a, K: ObjectKind> TableTarget<'a, K> {
    pub fn new(name: impl Into<String>, table: &'a mut Table<K>) -> Self {
        Self {
            name: name.into(),
            table,
        }
    }
}

impl<K: ObjectKind> SnapshotTableTarget for TableTarget<'_, K> {
    fn table_name(&self) -> &str {
        &self.name
    }

    fn target_schema(&self) -> TableSchemaDescriptor {
        self.table.schema_descriptor()
    }

    fn restore_from_images(
        &mut self,
        base_bytes: &[u8],
        deltas: &[&[u8]],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<TableSnapshotInfo, PersistError> {
        match upgrade {
            Some(up) => self.table.restore_full_with_upgrade(base_bytes, deltas, up),
            None => self.table.restore_full_with_deltas(base_bytes, deltas),
        }
    }
}
