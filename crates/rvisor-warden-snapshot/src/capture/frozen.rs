use std::collections::HashMap;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use rvisor_blob::BlobStore;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_frames::{DirtyPage, DirtyPageSet, ExtentId, ExtentPool, ExtentSlice};
use rvisor_kernel_table::Handle;

use super::commit::{commit_memory_delta, commit_memory_full};
use super::{
    CaptureOptions, CapturedTablePayload, CleanPageRecord, CommittedSnapshot, FrozenPageRun,
    FrozenRunSource, LazyBackedRange, SnapshotCommitStats, SnapshotLineage, TableLineage,
    alloc_family_id,
};
use crate::error::SnapshotError;
use crate::manifest::{
    CapturedTaskState, FileContentDesc, FsRootRef, MemorySpaceDesc, SNAPSHOT_MANIFEST_VERSION,
    SavedClocks, SnapshotManifest, SnapshotMode, SnapshotParts, TableImageIndex, TableImageRef,
    VolumeMountManifestEntry,
};

/// completes, returns an error, or unwinds via panic.
pub struct FrozenExtentHold {
    pool: Arc<ExtentPool>,
    slices: Vec<ExtentSlice>,
    total_pages: usize,
}

impl FrozenExtentHold {
    /// Create an empty [`FrozenExtentHold`] bound to `pool`.
    pub fn new(pool: Arc<ExtentPool>) -> Self {
        Self {
            pool,
            slices: Vec::new(),
            total_pages: 0,
        }
    }

    /// Increment refcount via `pool.share_range(slice)` and take RAII ownership
    /// of the frozen hold.
    pub fn acquire(&mut self, slice: ExtentSlice) -> Result<(), SnapshotError> {
        let held = self.pool.share_range(slice)?;
        self.total_pages += held.page_count as usize;
        self.slices.push(held);
        Ok(())
    }

    /// Number of coalesced extent slices currently held.
    #[inline]
    pub fn held_slice_count(&self) -> usize {
        self.slices.len()
    }

    /// Total 4 KiB pages currently held frozen.
    #[inline]
    pub fn held_page_count(&self) -> usize {
        self.total_pages
    }

    /// Underlying [`ExtentPool`].
    #[inline]
    pub fn pool(&self) -> &Arc<ExtentPool> {
        &self.pool
    }

    /// Explicitly release all frozen holds back to [`ExtentPool`].
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for FrozenExtentHold {
    fn drop(&mut self) {
        for slice in self.slices.drain(..) {
            let _ = self.pool.release_range(slice);
        }
        self.total_pages = 0;
    }
}

pub(super) fn rollback_slice_dirty(
    pool: &ExtentPool,
    dirty_pages: &DirtyPageSet,
    slice: ExtentSlice,
) {
    let mut dirty_start: Option<u32> = None;
    for rel in 0..slice.page_count {
        let ext_page = slice.start_page + rel;
        let is_dirty = pool
            .dirty_page_for(slice.extent, ext_page)
            .is_ok_and(|dp| dirty_pages.contains(dp));
        if is_dirty {
            if dirty_start.is_none() {
                dirty_start = Some(ext_page);
            }
        } else if let Some(ds) = dirty_start.take() {
            let _ = pool.mark_slice_dirty(ExtentSlice::new(slice.extent, ds, ext_page - ds));
        }
    }
    if let Some(ds) = dirty_start {
        let end = slice.start_page + slice.page_count;
        let _ = pool.mark_slice_dirty(ExtentSlice::new(slice.extent, ds, end - ds));
    }
}

#[inline]
pub(super) fn is_in_ranges(ranges: Option<&Vec<(u64, u64)>>, logical_page: u64) -> bool {
    ranges.is_some_and(|rs| {
        rs.iter()
            .any(|&(s, e)| logical_page >= s && logical_page < e)
    })
}

#[inline]
pub(super) fn dirty_page_at(base: Option<DirtyPage>, rel: u32) -> Option<DirtyPage> {
    base.and_then(|b| b.page.checked_add(rel).map(|p| DirtyPage::new(b.region, p)))
}

#[inline]
pub(super) fn is_provably_clean_page(
    dirty_pages: &DirtyPageSet,
    prev_rec: Option<CleanPageRecord>,
    in_invalidated: bool,
    extent_id: ExtentId,
    extent_page: u32,
    dirty_page: Option<DirtyPage>,
) -> bool {
    !in_invalidated
        && prev_rec.is_some_and(|prev| {
            prev.extent_id == Some(extent_id) && prev.extent_page == extent_page
        })
        && dirty_page.is_some_and(|dp| !dirty_pages.contains(dp))
}

/// RAII rollback guard pairing [`FrozenExtentHold`] with the drained STW
/// `dirty_pages` and `frozen_runs`.
///
/// If [`FrozenSnapshot`] is dropped without committing — or if `commit_to_store`
/// returns `Err(...)` or panics before the manifest commits — `Drop::drop` runs
/// strictly BEFORE `self.hold` drops, re-marking every drained dirty page back
/// into `ExtentPool` while every extent is still pinned resident so the next
/// delta snapshot never loses modified pages.
pub(super) struct FrozenMemoryGuard {
    pub(super) hold: FrozenExtentHold,
    pub(super) frozen_runs: Vec<FrozenPageRun>,
    pub(super) dirty_pages: DirtyPageSet,
    pub(super) committed: bool,
}

impl FrozenMemoryGuard {
    pub(super) fn mark_committed(&mut self) {
        self.committed = true;
    }

    fn rollback_dirty_if_uncommitted(&mut self) {
        if self.committed || self.dirty_pages.is_empty() {
            return;
        }
        let pool = self.hold.pool();
        for run in &self.frozen_runs {
            let slice = match &run.source {
                FrozenRunSource::Extent(slice)
                | FrozenRunSource::CopiedBytes {
                    slice: Some(slice), ..
                } => *slice,
                FrozenRunSource::CopiedBytes { slice: None, .. }
                | FrozenRunSource::CleanSharedAnon => continue,
            };
            rollback_slice_dirty(pool, &self.dirty_pages, slice);
        }
    }
}

impl Drop for FrozenMemoryGuard {
    fn drop(&mut self) {
        self.rollback_dirty_if_uncommitted();
    }
}

/// Self-contained frozen snapshot state produced by [`SnapshotEngine::prepare_snapshot_stw`].
///
/// The guest sandbox is **already resumed** when [`SnapshotEngine::prepare_snapshot_stw`]
/// returns this struct, and still stopped when [`SnapshotEngine::prepare_snapshot_stopped`]
/// does. Calling [`Self::commit_to_store`] or [`Self::commit_in_background`] performs
/// all hashing, false-dirt checks, CoW extent-tree updates, and blob writes
/// concurrently with live guest execution, and releases [`FrozenExtentHold`]
/// automatically on completion, error, or drop. Dropping an uncommitted
/// `FrozenSnapshot` (or failing during commit) automatically rolls back the
/// drained dirty-page state into `ExtentPool` before releasing frozen holds.
/// Caller-supplied raw table payload (such as `RVPT0002` `TaskTreeSnapshot` bytes)
/// committed as a self-contained [`TableImageIndex`] in `manifest.table_entries`.
pub(super) struct RawTableBlob {
    table_name: String,
    kind_id: u16,
    schema_version: u32,
    schema_digest: u64,
    bytes: Vec<u8>,
}

/// Caller-supplied filesystem/metadata payload (such as `RVFS0001` `VfsSnapshot` bytes)
/// committed as a data blob referenced from `manifest.fs_roots`.
pub(super) struct FsRootBlob {
    mount_path: String,
    fs_kind: String,
    lease_epoch: u64,
    bytes: Vec<u8>,
}

pub struct FrozenSnapshot {
    pub(super) options: CaptureOptions,
    /// The requested parts, without FILESYSTEM when no filesystem state was given
    /// next to MEMORY.
    pub(super) captured_parts: SnapshotParts,
    pub(super) lineage: SnapshotLineage,
    pub(super) saved_clocks: SavedClocks,
    pub(super) sandbox_epoch: u64,
    pub(super) tables: Vec<CapturedTablePayload>,
    pub(super) raw_table_blobs: Vec<RawTableBlob>,
    pub(super) fs_root_blobs: Vec<FsRootBlob>,
    pub(super) memory_spaces: Vec<MemorySpaceDesc>,
    pub(super) file_contents: Vec<FileContentDesc>,
    /// Lazy ranges from `lineage.lazy_backed_ranges` whose exact `(file_content, file_offset)`
    /// backing identity remained valid at STW time.
    pub(super) surviving_lazy_ranges: HashMap<u64, Vec<LazyBackedRange>>,
    /// Lazy page intervals invalidated by `munmap`, `MAP_FIXED` replacement, `brk` shrink,
    /// or `truncate_file` shrink since the last snapshot.
    pub(super) invalidated_lazy_ranges: HashMap<u64, Vec<(u64, u64)>>,
    pub(super) next_shared_anon_id: u64,
    pub(super) shared_anon_fcs: HashMap<Handle<FileContent>, u64>,
    pub(super) shared_anon_extents: HashMap<ExtentId, (u64, u64)>,
    pub(super) mem_guard: FrozenMemoryGuard,
    pub(super) transient_secrets: Option<Vec<u8>>,
    pub(super) live_tasks: Vec<CapturedTaskState>,
    pub(super) stw_pause_ns: u64,
    pub(super) table_dump_ns: u64,
    pub(super) write_protect_ns: u64,
}

impl FrozenSnapshot {
    /// Number of 4 KiB pages currently pinned in this snapshot's [`FrozenExtentHold`].
    #[inline]
    pub fn held_page_count(&self) -> usize {
        self.mem_guard.hold.held_page_count()
    }

    /// Number of coalesced extent slices currently held frozen.
    #[inline]
    pub fn held_slice_count(&self) -> usize {
        self.mem_guard.hold.held_slice_count()
    }

    /// Attach or replace serialized `/run/rvisor` guestfs state captured at STW time.
    pub fn set_guestfs_state(&mut self, guestfs_state: Option<Vec<u8>>) {
        self.options.guestfs_state = guestfs_state;
    }

    /// Attach or replace mounted shared volumes recorded in the manifest.
    pub fn set_volume_mounts(&mut self, volume_mounts: Vec<VolumeMountManifestEntry>) {
        self.options.volume_mounts = volume_mounts;
    }

    /// Attach a self-contained raw table payload (e.g. `RVPT0002` `TaskTreeSnapshot` bytes)
    /// to be committed via [`TableImageIndex::store_full`] into `manifest.table_entries`.
    pub fn push_raw_table_blob(
        &mut self,
        table_name: impl Into<String>,
        kind_id: u16,
        schema_version: u32,
        schema_digest: u64,
        bytes: Vec<u8>,
    ) {
        self.raw_table_blobs.push(RawTableBlob {
            table_name: table_name.into(),
            kind_id,
            schema_version,
            schema_digest,
            bytes,
        });
    }

    /// Include an existing content-addressed filesystem index in the manifest's GC roots.
    pub fn push_fs_root(&mut self, root: FsRootRef) {
        self.options.fs_roots.push(root);
    }

    /// Attach a serialized filesystem/metadata payload (e.g. `RVFS0001` `VfsSnapshot` bytes)
    /// to be committed as a data blob referenced from `manifest.fs_roots`.
    pub fn push_fs_root_blob(
        &mut self,
        mount_path: impl Into<String>,
        fs_kind: impl Into<String>,
        lease_epoch: u64,
        bytes: Vec<u8>,
    ) {
        self.fs_root_blobs.push(FsRootBlob {
            mount_path: mount_path.into(),
            fs_kind: fs_kind.into(),
            lease_epoch,
            bytes,
        });
        if self.options.parts.contains(SnapshotParts::FILESYSTEM) {
            self.captured_parts = self.captured_parts.union(SnapshotParts::FILESYSTEM);
        }
    }

    /// Stop-the-world pause duration in nanoseconds.
    #[inline]
    pub fn stw_pause_ns(&self) -> u64 {
        self.stw_pause_ns
    }

    /// Include companion filesystem and task capture performed under the same stop.
    pub fn add_stopped_time(&mut self, nanos: u64) {
        self.stw_pause_ns = self.stw_pause_ns.saturating_add(nanos);
    }

    /// Breakdown `(table_dump_ns, write_protect_ns)` of the STW pause.
    #[inline]
    pub fn pause_breakdown_ns(&self) -> (u64, u64) {
        (self.table_dump_ns, self.write_protect_ns)
    }

    /// Number of parked live tasks captured during STW.
    #[inline]
    pub fn live_tasks_count(&self) -> usize {
        self.live_tasks.len()
    }

    /// Hash frozen extents, filter false dirt, pack dirty data blobs, update
    /// the persistent CoW extent tree, commit table/manifest blobs into `store`,
    /// and release every frozen extent hold (rolling back drained dirty state
    /// automatically on error or panic).
    pub fn commit_to_store(
        self,
        store: &Arc<dyn BlobStore>,
    ) -> Result<CommittedSnapshot, SnapshotError> {
        let commit_start_ns = host().monotonic_nanos();
        // Destructure keeping `mem_guard` armed until `manifest.commit` succeeds;
        // any early `?` error return or unwind drops `mem_guard` while uncommitted,
        // restoring dirty bits into `ExtentPool` before releasing `hold`.
        let Self {
            options,
            captured_parts,
            mut lineage,
            saved_clocks,
            sandbox_epoch,
            tables,
            raw_table_blobs,
            fs_root_blobs,
            memory_spaces,
            file_contents,
            surviving_lazy_ranges,
            invalidated_lazy_ranges,
            next_shared_anon_id,
            shared_anon_fcs,
            shared_anon_extents,
            mut mem_guard,
            transient_secrets,
            live_tasks,
            stw_pause_ns,
            table_dump_ns,
            write_protect_ns,
        } = self;

        let mut stats = SnapshotCommitStats {
            stw_pause_ns,
            table_dump_ns,
            write_protect_ns,
            ..SnapshotCommitStats::default()
        };

        let is_full = options.mode == SnapshotMode::Full;
        if is_full {
            lineage.family_id = alloc_family_id();
            lineage.last_manifest = None;
        }

        // 1. Commit table images (Full or Delta via TableImageIndex).
        let mut table_entries = Vec::with_capacity(tables.len());
        let mut new_table_lineage = HashMap::with_capacity(tables.len());
        for cap in tables {
            if !is_full
                && cap.unchanged_delta
                && let Some(prev) = lineage.tables.get(&cap.table_name)
            {
                // Table had zero dirty pages and identical directory/free state;
                // reuse previous TableImageIndex directly with 0 bytes written!
                table_entries.push(TableImageRef {
                    table_name: cap.table_name.clone(),
                    kind_id: cap.kind_id,
                    schema_version: cap.schema_version,
                    schema_digest: cap.schema_digest,
                    persist_mode: prev.index.persist_mode,
                    image_blob: prev.index_blob,
                });
                new_table_lineage.insert(cap.table_name, prev.clone());
                continue;
            }

            let (idx_obj, idx_blob, data_b, idx_b) = if cap.is_full || is_full {
                TableImageIndex::store_full(
                    store.as_ref(),
                    options.blob_cap,
                    &cap.table_name,
                    cap.kind_id,
                    cap.schema_version,
                    cap.schema_digest,
                    &cap.bytes,
                )?
            } else if let Some(prev) = lineage.tables.get(&cap.table_name) {
                prev.index
                    .append_delta(store.as_ref(), options.blob_cap, &cap.bytes)?
            } else {
                TableImageIndex::store_full(
                    store.as_ref(),
                    options.blob_cap,
                    &cap.table_name,
                    cap.kind_id,
                    cap.schema_version,
                    cap.schema_digest,
                    &cap.bytes,
                )?
            };

            stats.data_bytes_written += data_b;
            stats.index_bytes_written += idx_b;

            table_entries.push(TableImageRef {
                table_name: cap.table_name.clone(),
                kind_id: cap.kind_id,
                schema_version: cap.schema_version,
                schema_digest: cap.schema_digest,
                persist_mode: idx_obj.persist_mode,
                image_blob: idx_blob,
            });
            new_table_lineage.insert(
                cap.table_name,
                TableLineage {
                    index: idx_obj,
                    index_blob: idx_blob,
                    last_digest: cap.image_digest,
                    last_retired_total: cap.retired_total,
                    last_dir_free_digest: cap.dir_free_digest,
                },
            );
        }
        lineage.tables = new_table_lineage;

        // 1b. Commit self-contained raw table payloads (e.g. RVPT0002 task tree).
        for raw in raw_table_blobs {
            let (idx_obj, idx_blob, data_b, idx_b) = TableImageIndex::store_full(
                store.as_ref(),
                options.blob_cap,
                &raw.table_name,
                raw.kind_id,
                raw.schema_version,
                raw.schema_digest,
                &raw.bytes,
            )?;
            stats.data_bytes_written += data_b;
            stats.index_bytes_written += idx_b;
            table_entries.push(TableImageRef {
                table_name: raw.table_name,
                kind_id: raw.kind_id,
                schema_version: raw.schema_version,
                schema_digest: raw.schema_digest,
                persist_mode: idx_obj.persist_mode,
                image_blob: idx_blob,
            });
        }

        // 1c. Commit filesystem/metadata root blobs (e.g. RVFS0001 VFS + proc metadata).
        let mut fs_roots = options.fs_roots.clone();
        for fsb in fs_root_blobs {
            let (root_blob, meta) = store.put_data(&fsb.bytes)?;
            stats.data_bytes_written += meta.size;
            fs_roots.push(FsRootRef {
                mount_path: fsb.mount_path,
                fs_kind: fsb.fs_kind,
                root_blob,
                lease_epoch: fsb.lease_epoch,
            });
        }

        // 2. Commit memory / file extent tree (when MEMORY part is set or file contents exist).
        let memory_tree_root = if options.parts.contains(SnapshotParts::MEMORY) {
            let root = if is_full {
                commit_memory_full(
                    store,
                    mem_guard.hold.pool(),
                    &options,
                    &mut lineage,
                    &mem_guard.frozen_runs,
                    &surviving_lazy_ranges,
                    &mut stats,
                )?
            } else {
                commit_memory_delta(
                    store,
                    mem_guard.hold.pool(),
                    &options,
                    &mut lineage,
                    &mem_guard.frozen_runs,
                    &surviving_lazy_ranges,
                    &invalidated_lazy_ranges,
                    &mem_guard.dirty_pages,
                    &mut stats,
                )?
            };
            lineage.last_memory_tree_root = Some(root);
            lineage.next_shared_anon_id = next_shared_anon_id;
            lineage.shared_anon_fcs = shared_anon_fcs;
            lineage.shared_anon_extents = shared_anon_extents;
            Some(root)
        } else {
            None
        };

        // 3. Build and commit the SnapshotManifest envelope.
        let parent_manifest = if is_full { None } else { lineage.last_manifest };
        let format_version = if !options.volume_mounts.is_empty() {
            SNAPSHOT_MANIFEST_VERSION
        } else if fs_roots
            .iter()
            .any(|r| r.fs_kind == crate::manifest::RVIM_FS_KIND)
        {
            crate::manifest::LAST_VERSION_WITHOUT_VOLUME_MOUNTS
        } else {
            crate::manifest::LAST_VERSION_WITHOUT_IMAGE_FILES
        };
        let manifest = SnapshotManifest {
            format_version,
            schema_epoch: options.schema_epoch,
            min_build: options.min_build,
            arch: options.arch,
            job_id: options.job_id,
            parts: captured_parts,
            mode: options.mode,
            durable: options.durable,
            family_id: lineage.family_id,
            parent_manifest,
            sandbox_epoch,
            saved_clocks,
            table_entries,
            memory_tree_root,
            memory_spaces,
            file_contents,
            fs_roots,
            gpu_meta: options.gpu_meta,
            transient_secrets,
            live_tasks,
            guest_cpu: options.guest_cpu,
            guestfs_state: options.guestfs_state,
            volume_mounts: options.volume_mounts,
        };
        let (manifest_id, manifest_meta) = manifest.commit(store.as_ref())?;
        stats.index_bytes_written += manifest_meta.size;
        lineage.last_manifest = Some(manifest_id);

        // Disarm dirty rollback and explicitly release all frozen extent holds now
        // that every blob and the manifest are durably committed.
        mem_guard.mark_committed();
        drop(mem_guard);

        stats.background_commit_ns = host().monotonic_nanos().saturating_sub(commit_start_ns);

        Ok(CommittedSnapshot {
            manifest_id,
            manifest,
            stats,
            lineage,
        })
    }

    /// Spawn [`Self::commit_to_store`] onto a background thread, returning a
    /// [`BackgroundCommitHandle`] so the caller can continue executing
    /// immediately while extents are hashed and committed.
    pub fn commit_in_background(self, store: Arc<dyn BlobStore>) -> BackgroundCommitHandle {
        let handle = thread::spawn(move || self.commit_to_store(&store));
        BackgroundCommitHandle { handle }
    }
}

/// Join handle for an asynchronous background snapshot commit.
pub struct BackgroundCommitHandle {
    handle: JoinHandle<Result<CommittedSnapshot, SnapshotError>>,
}

impl BackgroundCommitHandle {
    /// Wait for the background commit thread to finish and return its result.
    pub fn join(self) -> Result<CommittedSnapshot, SnapshotError> {
        self.handle.join().map_err(|_| {
            SnapshotError::InvalidArgument("background snapshot commit thread panicked".into())
        })?
    }
}
