#![forbid(unsafe_code)]

//! Memory snapshot capture, frozen extent holds, asynchronous background commit,
//! false-dirt filtering, `BlobProfile`-ordered full layout, and same-host
//! in-memory fork fast path (Package S4 & Issue #100).
//!
//! # Stop-the-World Discipline
//! 1. Acquire [`StopTheWorldCoordinator::stop_the_world`] (returning
//!    [`SnapshotError::StopTimedOut`] cleanly if a `WaitKind::Short` wait does
//!    not finish within `stw_timeout`).
//! 2. Inside the brief STW pause: dump tables (`dump_full` / `dump_dirty_delta`),
//!    write-protect guest address spaces and file contents, take frozen extent
//!    holds ([`FrozenExtentHold`] via `ExtentPool::share_range`, strictly outside
//!    table images), drain hardware + software dirty pages, and record guest
//!    clocks via `rvisor_kernel_core::host()`.
//! 3. **Resume the world immediately** by dropping `WorldStoppedGuard`.
//! 4. Hash, filter false dirt, pack dirty extents, rewrite changed CoW extent
//!    tree paths, and commit the manifest completely **outside** the STW pause
//!    (synchronously or on a background thread), releasing every frozen extent
//!    hold via RAII drop on completion, error, or panic.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_blob::{BlobId, BlobStore, DEFAULT_BLOB_CAP, ExtentPacker};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Task};
use rvisor_kernel_core::{ObjectKind, Platform, Prot, host};
use rvisor_kernel_frames::{DirtyPage, DirtyPageSet, ExtentId, ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_table::{
    Handle, PersistError, QuiescenceDomain, RegisteredThread, Table, TableSchemaDescriptor,
    inspect_snapshot,
};
use rvisor_kernel_task::{
    ClockOffsets, ClockRebase, StopTheWorldCoordinator, TaskTables, WorldStoppedGuard,
};
use rvisor_protocol::{HostArch, JobId};

use crate::cpu_compat::GuestCpuFeatures;
use crate::error::SnapshotError;
use crate::extent_tree::{
    ExtentBacking, ExtentEntry, ExtentTreeConfig, ExtentTreeReader, ExtentTreeWriter, ExtentUpdate,
    address_space_object_id, file_content_object_id, is_shared_anon_object_id,
    shared_anon_object_id,
};
use crate::manifest::{
    CapturedTaskState, FileContentDesc, FsRootRef, GpuSnapshotMeta, MemorySpaceDesc,
    SNAPSHOT_MANIFEST_VERSION, SavedClocks, SnapshotManifest, SnapshotMode, SnapshotParts,
    TableImageIndex, TableImageRef, VmaSnapshotDesc, VolumeMountManifestEntry,
};
use crate::profile::BlobProfile;
use crate::restore::{CloneContext, CloneResetHook, IdentityRewriteHook};
use crate::schema::table_schema_digest;

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

static NEXT_FAMILY_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a globally unique non-zero family arena identifier (Issue #100).
pub fn alloc_family_id() -> u64 {
    NEXT_FAMILY_ID.fetch_add(1, Ordering::Relaxed)
}

/// RAII guard holding frozen extent references acquired via
/// [`ExtentPool::share_range`] during stop-the-world.
///
/// Kept strictly outside all persisted table images. Guarantees that every held
/// extent slice is released back to [`ExtentPool`] when background commit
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

/// Safe abstraction over any columnar [`rvisor_kernel_table::Table<K>`]
/// participating in a snapshot.
pub trait SnapshotTableSource {
    fn table_name(&self) -> &str;
    fn schema(&self) -> TableSchemaDescriptor;
    fn dump_full(&self) -> Result<Vec<u8>, PersistError>;
    fn dump_dirty_delta(&self) -> Result<Vec<u8>, PersistError>;
    fn mark_delta_baseline(&self, baseline_digest: u64);
}

/// Borrowed adapter exposing any `&Table<K>` as a [`SnapshotTableSource`].
pub struct TableSource<'a, K: ObjectKind> {
    name: String,
    table: &'a Table<K>,
}

impl<'a, K: ObjectKind> TableSource<'a, K> {
    pub fn new(name: impl Into<String>, table: &'a Table<K>) -> Self {
        Self {
            name: name.into(),
            table,
        }
    }
}

impl<K: ObjectKind> SnapshotTableSource for TableSource<'_, K> {
    fn table_name(&self) -> &str {
        &self.name
    }

    fn schema(&self) -> TableSchemaDescriptor {
        self.table.schema_descriptor()
    }

    fn dump_full(&self) -> Result<Vec<u8>, PersistError> {
        self.table.dump_full()
    }

    fn dump_dirty_delta(&self) -> Result<Vec<u8>, PersistError> {
        self.table.dump_dirty_delta()
    }

    fn mark_delta_baseline(&self, baseline_digest: u64) {
        self.table.mark_delta_baseline(baseline_digest);
    }
}

/// Optional provider for transient TLS / session secrets.
///
/// Only invoked when `durable == false`; durable snapshots explicitly skip and
/// forbid transient secrets.
pub trait TransientSecretsProvider: Send + Sync {
    fn capture_transient_secrets(&self) -> Result<Option<Vec<u8>>, SnapshotError>;
}

/// Per-page clean-backing record tracked across delta passes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CleanPageRecord {
    /// Extent identity when last committed (`None` for lazily-restored pages not yet faulted in).
    pub extent_id: Option<ExtentId>,
    pub extent_page: u32,
    pub backing: ExtentBacking,
}

/// Per-table lineage retained across delta snapshots.
#[derive(Clone, Debug)]
pub struct TableLineage {
    pub index: TableImageIndex,
    pub index_blob: BlobId,
    pub last_digest: u64,
    pub last_retired_total: u64,
    pub last_dir_free_digest: u64,
}

/// Exact page range backed lazily by [`SnapshotLineage::last_memory_tree_root`]
/// through a specific [`FileContent`] handle created by
/// [`SnapshotEngine::restore_snapshot`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LazyBackedRange {
    /// Starting logical 4 KiB page in the snapshot extent tree (`vma.start / PAGE_SIZE`
    /// for an `AddressSpace`, `0` for a `FileContent`).
    pub page_start: u64,
    /// Exclusive ending logical 4 KiB page (`page_end > page_start`).
    pub page_end: u64,
    /// Exact `Handle<FileContent>` created by `restore_snapshot` (`lazy_fc` for
    /// address-space VMAs; the restored `FileContent` handle for `FileContent` objects).
    pub file_content: Handle<FileContent>,
    /// Expected `file_offset / PAGE_SIZE` inside `file_content` at `page_start`.
    pub base_file_page: u64,
}

/// Incremental snapshot lineage tracked by a warden across successive snapshots.
#[derive(Clone, Debug)]
pub struct SnapshotLineage {
    pub family_id: u64,
    pub last_manifest: Option<BlobId>,
    pub last_memory_tree_root: Option<BlobId>,
    pub tables: HashMap<String, TableLineage>,
    /// Per-object map of `page -> CleanPageRecord` from the last committed snapshot
    /// (tracks only resident/faulted pages — never materialized eagerly on restore).
    pub clean_pages: HashMap<u64, HashMap<u64, CleanPageRecord>>,
    /// Objects lazily restored from `last_memory_tree_root` that still carry at
    /// least one unfaulted lazy range in `lazy_backed_ranges`.
    pub lazy_backed_objects: HashSet<u64>,
    /// Exact per-object unfaulted lazy page ranges with backing identity
    /// (`Handle<FileContent>` + aligned `base_file_page`) so `munmap`, `MAP_FIXED`
    /// replacement, `brk` shrink, and `truncate_file` shrink+regrow invalidate the
    /// exact affected intervals cleanly.
    pub lazy_backed_ranges: HashMap<u64, Vec<LazyBackedRange>>,
    /// Lazy restore backing of a `MAP_PRIVATE` file VMA -> `(file object_id, file page at
    /// backing page 0)`, so the next capture keeps the VMA's link to its file.
    pub lazy_file_links: HashMap<Handle<FileContent>, (u64, u64)>,
    /// Next raw shared-anonymous identifier to allocate in [`crate::OBJECT_NS_SHARED_ANON`].
    pub next_shared_anon_id: u64,
    /// Shared-anonymous `FileContent` handle (created on restore or promoted from an unlisted
    /// `MAP_SHARED` `FileContent`) -> canonical `shared_anon_object_id`, so subsequent delta
    /// snapshots reuse the exact same extent-tree object ID and preserve lazy ranges.
    pub shared_anon_fcs: HashMap<Handle<FileContent>, u64>,
    /// Live pure-anonymous `MAP_SHARED` `ExtentId` -> `(shared_anon_object_id, base_page)` from
    /// the last snapshot so consecutive delta snapshots before restore reuse stable object IDs.
    pub shared_anon_extents: HashMap<ExtentId, (u64, u64)>,
}

impl Default for SnapshotLineage {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotLineage {
    /// Start a fresh lineage in a new family arena.
    pub fn new() -> Self {
        Self::with_family(alloc_family_id())
    }

    /// Start a lineage with an explicit `family_id`.
    pub fn with_family(family_id: u64) -> Self {
        Self {
            family_id,
            last_manifest: None,
            last_memory_tree_root: None,
            tables: HashMap::new(),
            clean_pages: HashMap::new(),
            lazy_backed_objects: HashSet::new(),
            lazy_backed_ranges: HashMap::new(),
            lazy_file_links: HashMap::new(),
            next_shared_anon_id: 1,
            shared_anon_fcs: HashMap::new(),
            shared_anon_extents: HashMap::new(),
        }
    }
}

/// Configuration for [`SnapshotEngine::capture_snapshot`] and
/// [`SnapshotEngine::prepare_snapshot_stw`].
#[derive(Clone, Debug)]
pub struct CaptureOptions {
    pub job_id: JobId,
    pub arch: HostArch,
    pub schema_epoch: u32,
    pub min_build: u32,
    pub parts: SnapshotParts,
    pub mode: SnapshotMode,
    /// `true` for durable manifests (must carry zero TLS secrets); `false` for
    /// one-shot transient manifests (move / live upgrade).
    pub durable: bool,
    /// Maximum time to wait for STW safe points (including `WaitKind::Short` waits).
    pub stw_timeout: Duration,
    /// Maximum data blob size cap (defaults to [`DEFAULT_BLOB_CAP`] = 8 MiB).
    pub blob_cap: usize,
    /// Persistent CoW extent tree branching configuration.
    pub tree_config: ExtentTreeConfig,
    /// Detect and skip false-dirty pages during delta capture by comparing
    /// frozen bytes against locally readable base blob bytes.
    pub filter_false_dirty: bool,
    /// Fold all-zero dirty pages into [`ExtentBacking::Zero`] instead of packing 4 KiB zeros.
    pub fold_zero_pages: bool,
    /// Return folded all-zero pages of private anonymous VMAs to the host after reading
    /// them, so capture does not leave never-written (fault-around) pages committed.
    pub discard_zero_pages: bool,
    /// Compact a table's delta chain into a fresh full table image once its
    /// delta layer count reaches this threshold (`0` disables automatic compaction).
    pub max_table_delta_layers: usize,
    /// Filesystem root references recorded in the manifest.
    pub fs_roots: Vec<FsRootRef>,
    /// Optional GPU checkpoint metadata (required iff `parts.contains(SnapshotParts::GPU)`).
    pub gpu_meta: Option<GpuSnapshotMeta>,
    /// Optional [`BlobProfile`] guiding `Full` snapshot hot-first contiguous layout.
    pub layout_profile: Option<BlobProfile>,
    /// Optional serialized `/run/rvisor` guestfs state (`GuestFsSnapshotState` bytes)
    /// persisted in `SnapshotManifest::guestfs_state` (Issue #659).
    pub guestfs_state: Option<Vec<u8>>,
    /// Optional guest-visible CPU feature descriptor recorded in
    /// [`SnapshotManifest::guest_cpu`] (Issue #457 / #960).
    pub guest_cpu: Option<GuestCpuFeatures>,
    /// When `true`, allow multi-thread / multi-process sandboxes whose task tree
    /// is captured by the caller via `RVPT0002` (`FrozenSnapshot::push_raw_table_blob`)
    /// rather than failing closed inside STW on `capture_process_snapshot_state`.
    pub allow_multitask_capture: bool,
    /// Mounted shared volumes recorded in a version 4 manifest (written only when non-empty).
    pub volume_mounts: Vec<VolumeMountManifestEntry>,
    /// Caller holds STW until `commit_to_store` finishes (`Stop` / `Move`), so
    /// shared-anonymous extents can be pinned directly instead of copied.
    pub world_stays_stopped_through_commit: bool,
}

impl CaptureOptions {
    /// Construct sensible defaults for a durable `Delta` memory+filesystem snapshot.
    pub fn durable_delta(job_id: JobId, arch: HostArch) -> Self {
        Self {
            job_id,
            arch,
            schema_epoch: 1,
            min_build: 1,
            parts: SnapshotParts::FS_AND_MEMORY,
            mode: SnapshotMode::Delta,
            durable: true,
            stw_timeout: Duration::from_secs(5),
            blob_cap: DEFAULT_BLOB_CAP,
            tree_config: ExtentTreeConfig::default(),
            filter_false_dirty: true,
            fold_zero_pages: true,
            discard_zero_pages: true,
            max_table_delta_layers: 16,
            fs_roots: Vec::new(),
            gpu_meta: None,
            layout_profile: None,
            guestfs_state: None,
            guest_cpu: None,
            allow_multitask_capture: false,
            volume_mounts: Vec::new(),
            world_stays_stopped_through_commit: false,
        }
    }

    /// Construct sensible defaults for a durable `Full` memory+filesystem snapshot.
    pub fn durable_full(job_id: JobId, arch: HostArch) -> Self {
        let mut opts = Self::durable_delta(job_id, arch);
        opts.mode = SnapshotMode::Full;
        opts
    }

    /// Construct sensible defaults for a filesystem-only image (`FILESYSTEM` without `MEMORY`).
    pub fn filesystem_only(job_id: JobId, arch: HostArch, mode: SnapshotMode) -> Self {
        let mut opts = Self::durable_delta(job_id, arch);
        opts.parts = SnapshotParts::FS_ONLY;
        opts.mode = mode;
        opts
    }
}

/// Detailed performance and write-amplification breakdown for one committed snapshot.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotCommitStats {
    /// Total stop-the-world pause time in nanoseconds (world stopped -> resumed).
    pub stw_pause_ns: u64,
    /// Portion of STW pause spent dumping table images.
    pub table_dump_ns: u64,
    /// Portion of STW pause spent write-protecting address spaces/files and taking frozen holds.
    pub write_protect_ns: u64,
    /// Asynchronous background hashing, tree-update, and blob-commit time (world running!).
    pub background_commit_ns: u64,
    /// Data blob bytes written for guest memory/files + table payloads.
    pub data_bytes_written: u64,
    /// Data blob bytes written specifically for guest memory/file extents.
    pub memory_data_bytes_written: u64,
    /// Index blob bytes written (`ExtentTreeNode`s + `TableImageIndex`s + `Manifest`).
    pub index_bytes_written: u64,
    /// Index blob bytes written specifically for `ExtentTreeNode`s.
    pub extent_tree_index_bytes_written: u64,
    /// Number of `ExtentTreeNode` blobs written.
    pub extent_tree_nodes_written: u64,
    /// Number of untouched `ExtentTreeNode` subtrees reused without rewriting.
    pub extent_tree_subtrees_reused: u64,
    /// Number of dirty 4 KiB pages considered (true dirty + false dirty).
    pub dirty_pages_scanned: u64,
    /// Number of true-dirty 4 KiB pages packed or folded.
    pub dirty_pages_committed: u64,
    /// Number of false-dirty 4 KiB pages detected and skipped (Issue #100).
    pub false_dirty_pages: u64,
    /// Number of zero-folded 4 KiB pages.
    pub zero_pages_folded: u64,
    /// Number of zero 4 KiB pages returned to the host (`CaptureOptions::discard_zero_pages`).
    pub zero_pages_discarded: u64,
    /// Number of clean 4 KiB pages reused directly without reading bytes.
    pub clean_pages_reused: u64,
    /// Number of data blobs written by memory packing/splitting.
    pub memory_data_blobs_written: u64,
}

/// Result of committing a snapshot to a [`BlobStore`].
#[derive(Clone, Debug)]
pub struct CommittedSnapshot {
    pub manifest_id: BlobId,
    pub manifest: SnapshotManifest,
    pub stats: SnapshotCommitStats,
    pub lineage: SnapshotLineage,
}

/// Captured table bytes from STW (committed outside STW).
struct CapturedTablePayload {
    table_name: String,
    kind_id: u16,
    schema_version: u32,
    schema_digest: u64,
    is_full: bool,
    unchanged_delta: bool,
    image_digest: u64,
    retired_total: u64,
    dir_free_digest: u64,
    bytes: Vec<u8>,
}

/// One frozen resident memory run captured during STW.
#[derive(Clone)]
struct FrozenPageRun {
    object_id: u64,
    page_start: u64,
    page_count: u32,
    source: FrozenRunSource,
    /// Pages of a private anonymous VMA: every writer breaks CoW while frozen, so a
    /// zero page may be returned to the host. Clean file pages are written in place.
    discardable: bool,
}

#[derive(Clone)]
enum FrozenRunSource {
    /// Held directly in `FrozenExtentHold` (CoW-protected, or shared-anon when
    /// the world stays stopped through commit).
    Extent(ExtentSlice),
    /// Eagerly copied during STW; `slice` is `Some` for anonymous `MAP_SHARED`
    /// runs so commit records `(ExtentId, extent_page)` and uncommitted drops
    /// roll back drained dirty bits.
    CopiedBytes {
        slice: Option<ExtentSlice>,
        bytes: Vec<u8>,
    },
    /// Shared-anon run proved unchanged in Phase 1; commit reuses its prior
    /// `CleanPageRecord` without copying or reading bytes.
    CleanSharedAnon,
}

fn rollback_slice_dirty(pool: &ExtentPool, dirty_pages: &DirtyPageSet, slice: ExtentSlice) {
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
fn is_in_ranges(ranges: Option<&Vec<(u64, u64)>>, logical_page: u64) -> bool {
    ranges.is_some_and(|rs| {
        rs.iter()
            .any(|&(s, e)| logical_page >= s && logical_page < e)
    })
}

#[inline]
fn dirty_page_at(base: Option<DirtyPage>, rel: u32) -> Option<DirtyPage> {
    base.and_then(|b| b.page.checked_add(rel).map(|p| DirtyPage::new(b.region, p)))
}

#[inline]
fn is_provably_clean_page(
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
struct FrozenMemoryGuard {
    hold: FrozenExtentHold,
    frozen_runs: Vec<FrozenPageRun>,
    dirty_pages: DirtyPageSet,
    committed: bool,
}

impl FrozenMemoryGuard {
    fn mark_committed(&mut self) {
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
struct RawTableBlob {
    table_name: String,
    kind_id: u16,
    schema_version: u32,
    schema_digest: u64,
    bytes: Vec<u8>,
}

/// Caller-supplied filesystem/metadata payload (such as `RVFS0001` `VfsSnapshot` bytes)
/// committed as a data blob referenced from `manifest.fs_roots`.
struct FsRootBlob {
    mount_path: String,
    fs_kind: String,
    lease_epoch: u64,
    bytes: Vec<u8>,
}

pub struct FrozenSnapshot {
    options: CaptureOptions,
    /// The requested parts, without FILESYSTEM when no filesystem state was given
    /// next to MEMORY.
    captured_parts: SnapshotParts,
    lineage: SnapshotLineage,
    saved_clocks: SavedClocks,
    sandbox_epoch: u64,
    tables: Vec<CapturedTablePayload>,
    raw_table_blobs: Vec<RawTableBlob>,
    fs_root_blobs: Vec<FsRootBlob>,
    memory_spaces: Vec<MemorySpaceDesc>,
    file_contents: Vec<FileContentDesc>,
    /// Lazy ranges from `lineage.lazy_backed_ranges` whose exact `(file_content, file_offset)`
    /// backing identity remained valid at STW time.
    surviving_lazy_ranges: HashMap<u64, Vec<LazyBackedRange>>,
    /// Lazy page intervals invalidated by `munmap`, `MAP_FIXED` replacement, `brk` shrink,
    /// or `truncate_file` shrink since the last snapshot.
    invalidated_lazy_ranges: HashMap<u64, Vec<(u64, u64)>>,
    next_shared_anon_id: u64,
    shared_anon_fcs: HashMap<Handle<FileContent>, u64>,
    shared_anon_extents: HashMap<ExtentId, (u64, u64)>,
    mem_guard: FrozenMemoryGuard,
    transient_secrets: Option<Vec<u8>>,
    live_tasks: Vec<CapturedTaskState>,
    stw_pause_ns: u64,
    table_dump_ns: u64,
    write_protect_ns: u64,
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

/// Parameters referencing live sandbox subsystems during snapshot capture.
pub struct CaptureInput<'a, P: Platform> {
    pub tasks: &'a TaskTables,
    pub stw: &'a StopTheWorldCoordinator,
    pub quiescence: &'a QuiescenceDomain,
    pub clock_rebase: Option<&'a ClockRebase>,
    pub mm: Option<&'a MmManager<P>>,
    pub address_spaces: &'a [(u64, Handle<AddressSpace>)],
    pub file_contents: &'a [(u64, Handle<FileContent>)],
    pub tables: &'a [&'a dyn SnapshotTableSource],
    pub secrets_provider: Option<&'a dyn TransientSecretsProvider>,
}

/// Result of a same-host zero-upload in-memory fork (Issue #100).
pub struct InMemoryForkResult {
    pub new_job_id: JobId,
    pub child_spaces: Vec<(u64, Handle<AddressSpace>)>,
    pub child_files: Vec<(u64, Handle<FileContent>)>,
    pub clock_offsets: ClockOffsets,
    pub saved_clocks: SavedClocks,
    pub reseeded_rng_seed: [u8; 32],
    pub child_sandbox_epoch: u64,
    pub stw_pause_ns: u64,
    pub shared_pages: usize,
    /// Always `0` for same-host in-memory fork (zero blob hashing/upload).
    pub blobs_written: u64,
    /// Always `0` for same-host in-memory fork (zero blob hashing/upload).
    pub bytes_hashed: u64,
}

/// Stateless snapshot engine coordinating capture, background commit,
/// same-host in-memory fork, and lazy restore.
pub struct SnapshotEngine;

/// Image-backed page caches indexed by their exported inode. Orphans are refused when mapped.
pub type ImageFileInodes = HashMap<Handle<FileContent>, Option<u32>>;
type StoppedResources = (Vec<(u64, Handle<AddressSpace>)>, ImageFileInodes);

impl SnapshotEngine {
    /// Phase 1 (STW): Pause all guest tasks, capture table snapshots,
    /// write-protect memory, take frozen extent holds, record clocks, and
    /// **immediately resume the world** before returning [`FrozenSnapshot`].
    pub fn prepare_snapshot_stw<P: Platform>(
        input: &CaptureInput<'_, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<FrozenSnapshot, SnapshotError> {
        Self::prepare_snapshot_stw_checked(input, options, lineage, kick_vcpu, || Ok(()))
    }

    /// [`Self::prepare_snapshot_stw`], calling `stopped_check` once every guest task is
    /// paused; if it fails the world resumes and nothing is captured.
    pub fn prepare_snapshot_stw_checked<P: Platform>(
        input: &CaptureInput<'_, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        stopped_check: impl FnOnce() -> Result<(), SnapshotError>,
    ) -> Result<FrozenSnapshot, SnapshotError> {
        if options.world_stays_stopped_through_commit {
            return Err(SnapshotError::InvalidArgument(
                "world_stays_stopped_through_commit requires prepare_snapshot_stopped".into(),
            ));
        }
        let (frozen, stopped) =
            Self::prepare_snapshot_stopped(input, options, lineage, kick_vcpu, stopped_check)?;
        let _ = stopped.resume();
        Ok(frozen)
    }

    /// [`Self::prepare_snapshot_stw_checked`] for a snapshot that ends the sandbox: the
    /// world stays stopped until the returned guard is resumed or dropped, so the caller
    /// can commit the capture before any task runs past the captured point.
    pub fn prepare_snapshot_stopped<'a, P: Platform>(
        input: &CaptureInput<'a, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        stopped_check: impl FnOnce() -> Result<(), SnapshotError>,
    ) -> Result<(FrozenSnapshot, WorldStoppedGuard<'a>), SnapshotError> {
        Self::prepare_snapshot_stopped_with(input, options, lineage, kick_vcpu, || {
            stopped_check()?;
            Ok(input.address_spaces.to_vec())
        })
    }

    /// Like [`Self::prepare_snapshot_stopped`], but resolves the `(raw_id, Handle<AddressSpace>)`
    /// list *after* the world has stopped (inside STW, before any table dump, write-protect, or
    /// dirty-page drain). Returning `Err(...)` resumes the world cleanly without freezing or
    /// mutating anything, preventing races with concurrent task exit or `execve` address-space
    /// swaps.
    pub fn prepare_snapshot_stopped_with<'a, P: Platform>(
        input: &CaptureInput<'a, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        resolve_stopped: impl FnOnce() -> Result<Vec<(u64, Handle<AddressSpace>)>, SnapshotError>,
    ) -> Result<(FrozenSnapshot, WorldStoppedGuard<'a>), SnapshotError> {
        Self::prepare_snapshot_with_image_files(input, options, lineage, kick_vcpu, || {
            Ok((resolve_stopped()?, ImageFileInodes::new()))
        })
    }

    /// Resolve both address spaces and durable image inodes atomically under the same stop.
    pub fn prepare_snapshot_with_image_files<'a, P: Platform>(
        input: &CaptureInput<'a, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        resolve_stopped: impl FnOnce() -> Result<StoppedResources, SnapshotError>,
    ) -> Result<(FrozenSnapshot, WorldStoppedGuard<'a>), SnapshotError> {
        options.parts.validate()?;
        options.tree_config.validate()?;
        if options.parts.contains(SnapshotParts::GPU) && options.gpu_meta.is_none() {
            return Err(SnapshotError::InvalidManifest(
                "SnapshotParts::GPU requires gpu_meta".into(),
            ));
        }
        if !options.parts.contains(SnapshotParts::GPU) && options.gpu_meta.is_some() {
            return Err(SnapshotError::InvalidManifest(
                "gpu_meta supplied without SnapshotParts::GPU".into(),
            ));
        }
        if let Some(ref guest_cpu) = options.guest_cpu
            && guest_cpu.arch() != options.arch
        {
            return Err(SnapshotError::InvalidManifest(format!(
                "manifest arch {:?} does not match guest_cpu arch {:?}",
                options.arch,
                guest_cpu.arch()
            )));
        }
        if options.blob_cap < PAGE_SIZE
            || options.blob_cap > u32::MAX as usize
            || !options.blob_cap.is_multiple_of(PAGE_SIZE)
        {
            return Err(SnapshotError::InvalidArgument(format!(
                "CaptureOptions.blob_cap ({}) must be page-aligned and between PAGE_SIZE ({PAGE_SIZE}) and u32::MAX",
                options.blob_cap
            )));
        }

        let mut captured_parts = options.parts;
        if input.tables.is_empty()
            && options.fs_roots.is_empty()
            && options.parts.contains(SnapshotParts::MEMORY)
        {
            captured_parts.0 &= !SnapshotParts::FILESYSTEM.0;
        }

        // Durable snapshots MUST NEVER capture or embed TLS/transient secrets!
        let transient_secrets = if options.durable {
            None
        } else if let Some(provider) = input.secrets_provider {
            provider.capture_transient_secrets()?
        } else {
            None
        };

        // 1. Stop the world (S3). If WaitKind::Short exceeds timeout, cleanly
        //    returns SnapshotError::StopTimedOut without harming the sandbox.
        let stw_guard = input.stw.stop_the_world(
            input.tasks,
            input.quiescence,
            options.stw_timeout,
            kick_vcpu,
        )?;
        let pause_start_ns = host().monotonic_nanos();
        let (address_spaces, image_files) = resolve_stopped()?;
        if let Some(mm) = input.mm {
            refuse_device_mappings(mm, &address_spaces)?;
            // A MAP_SHARED writer may store bytes after EOF within the final
            // cached page. RVIM stores file bytes only. Reject this cache state
            // before publishing a snapshot that would silently zero those bytes.
            for fc in image_files.keys() {
                let size = mm.file_content_size(*fc)?;
                let first = (size % PAGE_SIZE_U64) as usize;
                if first == 0 {
                    continue;
                }
                if let Some((slice, _)) =
                    mm.file_content_extent_for_page(*fc, size / PAGE_SIZE_U64)?
                {
                    let mut tail = [0; PAGE_SIZE];
                    let bytes = &mut tail[first..];
                    mm.pool()
                        .copy_from_guest(slice.extent, slice.byte_offset() + first as u64, bytes)
                        .map_err(|_| {
                            SnapshotError::InvalidArgument("unable to read image cache tail".into())
                        })?;
                    if !is_all_zero(bytes) {
                        return Err(SnapshotError::InvalidArgument(
                            "image mapping contains cached bytes past EOF".into(),
                        ));
                    }
                }
            }
        }

        // 2. Capture guest clocks via ClockRebase or raw host clocks (Rule H1).
        let saved_clocks = match input.clock_rebase {
            Some(rebase) => SavedClocks::from(rebase.capture_snapshot_clocks()),
            None => {
                let h = host();
                SavedClocks {
                    monotonic_ns: h.monotonic_nanos(),
                    realtime_ns: h.realtime_nanos(),
                    boottime_ns: h.boottime_nanos(),
                }
            }
        };
        let sandbox_epoch = input.tasks.sandbox_epoch();

        // 2b. Capture what can refuse the snapshot before anything is frozen or drained.
        let reg_thread = input.tasks.quiescence().register();
        let mut process_states = Vec::new();
        if options.parts.contains(SnapshotParts::MEMORY) {
            let alive = input.tasks.alive_tasks();
            if options.allow_multitask_capture {
                // Keep legacy single-task `live_tasks` populated when the single-task
                // capture succeeds (backwards compatibility), and allow multi-thread /
                // multi-process states to be carried by the caller's `RVPT0002` blob.
                if alive.len() == 1
                    && let Ok(state) = input
                        .tasks
                        .capture_process_snapshot_state(&reg_thread, alive[0])
                {
                    process_states.push((alive[0], state));
                }
            } else {
                for task_h in alive {
                    let state = input
                        .tasks
                        .capture_process_snapshot_state(&reg_thread, task_h)
                        .map_err(SnapshotError::UnsupportedTaskState)?;
                    process_states.push((task_h, state));
                }
            }
        }

        // 3. Dump table snapshots inside STW.
        let t_dump_start = host().monotonic_nanos();
        let mut captured_tables = Vec::with_capacity(input.tables.len());
        let is_full_mode = options.mode == SnapshotMode::Full;
        for &tbl in input.tables {
            let name = tbl.table_name().to_owned();
            let schema = tbl.schema();
            let digest = table_schema_digest(&schema);
            let prev_tbl = lineage.tables.get(&name);
            let need_full = is_full_mode
                || prev_tbl.is_none()
                || (options.max_table_delta_layers > 0
                    && prev_tbl.is_some_and(|p| {
                        p.index.delta_layers.len() >= options.max_table_delta_layers
                    }));

            let (mut bytes, mut dumped_full) = if need_full {
                (tbl.dump_full()?, true)
            } else {
                (tbl.dump_dirty_delta()?, false)
            };
            let mut info = inspect_snapshot(&bytes)?;

            // If an earlier STW capture advanced this table's baseline (and consumed
            // host dirty bits) but was aborted/dropped before committing into `lineage`,
            // `info.parent_digest` diverges from `prev.last_digest`. Fall back cleanly
            // to `dump_full()` so zero table row mutations are ever lost.
            if !dumped_full
                && let Some(prev) = prev_tbl
                && info.parent_digest != prev.last_digest
            {
                bytes = tbl.dump_full()?;
                dumped_full = true;
                info = inspect_snapshot(&bytes)?;
            }

            // Check if a DirtyDelta emitted zero chunk records and identical metadata
            // compared to the previous baseline; if so, skip writing a redundant layer
            // and keep the table's delta baseline at `prev.last_digest`.
            let unchanged_delta = !dumped_full
                && prev_tbl.is_some_and(|prev| {
                    is_empty_table_delta(&bytes, &info)
                        && prev.last_retired_total == info.retired_total
                        && prev.last_dir_free_digest
                            == hash_dir_and_free(&info.chunk_directory, &info.chunk_free_state)
                });
            if !unchanged_delta {
                tbl.mark_delta_baseline(info.image_digest);
            }

            captured_tables.push(CapturedTablePayload {
                table_name: name,
                kind_id: schema.kind_id,
                schema_version: schema.schema_version,
                schema_digest: digest,
                is_full: dumped_full,
                unchanged_delta,
                image_digest: info.image_digest,
                retired_total: info.retired_total,
                dir_free_digest: hash_dir_and_free(&info.chunk_directory, &info.chunk_free_state),
                bytes,
            });
        }
        let table_dump_ns = host().monotonic_nanos().saturating_sub(t_dump_start);

        // 4. Write-protect memory, take frozen extent holds, compute exact lazy-range
        //    survival/invalidation, and drain dirty pages.
        let wp_start = host().monotonic_nanos();
        let mut memory_spaces = Vec::new();
        let mut file_contents = Vec::new();
        let mut surviving_lazy_ranges: HashMap<u64, Vec<LazyBackedRange>> = HashMap::new();
        let mut invalidated_lazy_ranges: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();
        let mut next_shared_anon_id = lineage.next_shared_anon_id.max(1);
        let mut new_shared_anon_fcs: HashMap<Handle<FileContent>, u64> = HashMap::new();
        let mut new_shared_anon_extents: HashMap<ExtentId, (u64, u64)> = HashMap::new();

        let mem_guard = if let Some(mm) = input.mm {
            let mut hold = FrozenExtentHold::new(Arc::clone(mm.pool()));
            let mut frozen_runs = Vec::new();
            let mut pending_live_shared_anon: Vec<PendingSharedAnon> = Vec::new();
            let dirty_pages = if options.parts.contains(SnapshotParts::MEMORY) {
                let mut seen_oids: HashSet<u64> = HashSet::new();
                let mut used_shared_anon_oids: HashSet<u64> = HashSet::new();
                for &oid in lineage.shared_anon_fcs.values() {
                    used_shared_anon_oids.insert(oid);
                }
                for &(oid, _) in lineage.shared_anon_extents.values() {
                    used_shared_anon_oids.insert(oid);
                }
                for &oid in lineage.lazy_backed_ranges.keys() {
                    if is_shared_anon_object_id(oid) {
                        used_shared_anon_oids.insert(oid);
                    }
                }

                // Build map from Handle<FileContent> -> logical file object_id.
                let mut fc_handle_to_oid: HashMap<Handle<FileContent>, u64> = input
                    .file_contents
                    .iter()
                    .map(|&(raw_id, h)| (h, file_content_object_id(raw_id)))
                    .collect();

                // Freeze caller-supplied FileContents first (write-protects all MAP_SHARED mappers too).
                for &(raw_id, fc_handle) in input.file_contents {
                    let oid = file_content_object_id(raw_id);
                    freeze_and_capture_file_content(
                        mm,
                        fc_handle,
                        oid,
                        lineage,
                        &mut seen_oids,
                        &mut file_contents,
                        &mut surviving_lazy_ranges,
                        &mut invalidated_lazy_ranges,
                        &mut hold,
                        &mut frozen_runs,
                    )?;
                }

                // Write-protect every AddressSpace and collect its VMAs up front so shared
                // anonymous MAP_SHARED backings (both live `ExtentSlice`s from `fork_cow` /
                // `map_shared_anon_slice` and post-restore shared `FileContent`s) can be
                // deduplicated across all address spaces before emitting `VmaSnapshotDesc`s.
                let mut space_vmas = Vec::with_capacity(address_spaces.len());
                for &(raw_id, as_handle) in &address_spaces {
                    mm.write_protect_address_space(as_handle)?;
                    let oid = address_space_object_id(raw_id);
                    seen_oids.insert(oid);
                    let vmas = mm.list_vmas(as_handle)?;
                    space_vmas.push((oid, as_handle, vmas));
                }

                // Pass 1a: Discover unlisted `MAP_SHARED` `FileContent`s referenced by VMAs
                // (e.g., restored shared-anon `FileContent`s from `lineage.shared_anon_fcs` or
                // unlisted `MAP_SHARED` `FileContent`s shared across spaces).
                let mut unlisted_shared_fc_order: Vec<Handle<FileContent>> = Vec::new();
                let mut unlisted_shared_fc_spaces: HashMap<Handle<FileContent>, HashSet<u64>> =
                    HashMap::new();
                for (space_oid, _, vmas) in &space_vmas {
                    for vma in vmas {
                        if vma.flags.is_immutable() {
                            continue;
                        }
                        if vma.is_file_backed()
                            && let Some(ino) = image_files.get(&vma.file_content)
                        {
                            let ino = ino.ok_or_else(|| {
                                SnapshotError::InvalidArgument(format!("mapped image inode is no longer linked (VMA {:#x}..{:#x}, offset {:#x})", vma.start, vma.end, vma.file_offset))
                            })?;
                            fc_handle_to_oid.insert(
                                vma.file_content,
                                crate::extent_tree::OBJECT_NS_IMAGE_FILE | u64::from(ino),
                            );
                            continue;
                        }
                        if vma.is_file_backed()
                            && vma.flags.is_shared()
                            && !fc_handle_to_oid.contains_key(&vma.file_content)
                        {
                            let spaces = unlisted_shared_fc_spaces
                                .entry(vma.file_content)
                                .or_insert_with(|| {
                                    unlisted_shared_fc_order.push(vma.file_content);
                                    HashSet::new()
                                });
                            spaces.insert(*space_oid);
                        }
                    }
                }

                for fc_handle in unlisted_shared_fc_order {
                    let referencing_spaces = &unlisted_shared_fc_spaces[&fc_handle];
                    let known_oid = lineage.shared_anon_fcs.get(&fc_handle).copied();
                    // Keep a legacy single-space lazy `FileContent` (restored from a pre-change
                    // manifest where `VmaSnapshotDesc::file_object_id` was `None`) on its
                    // original per-space path unless it is now shared across multiple spaces.
                    let is_single_space_legacy_lazy = known_oid.is_none()
                        && referencing_spaces.len() == 1
                        && referencing_spaces.iter().all(|space_oid| {
                            lineage
                                .lazy_backed_ranges
                                .get(space_oid)
                                .is_some_and(|rs| rs.iter().any(|r| r.file_content == fc_handle))
                        });
                    if is_single_space_legacy_lazy {
                        continue;
                    }

                    let oid = match known_oid {
                        Some(existing) => existing,
                        None => alloc_shared_anon_oid(
                            &mut next_shared_anon_id,
                            &mut used_shared_anon_oids,
                        ),
                    };
                    fc_handle_to_oid.insert(fc_handle, oid);
                    new_shared_anon_fcs.insert(fc_handle, oid);

                    let info = mm.file_content_info(fc_handle)?;
                    if known_oid.is_none() && info.has_backing {
                        // Migrating a lazily-backed `FileContent` that has no prior tree entries
                        // under `oid`: freeze it and materialize non-zero bytes so unfaulted pages
                        // are preserved under `oid`.
                        mm.write_protect_file_content(fc_handle)?;
                        seen_oids.insert(oid);
                        file_contents.push(FileContentDesc {
                            object_id: oid,
                            size: info.size,
                        });
                        capture_migrated_lazy_file_runs(
                            mm,
                            fc_handle,
                            oid,
                            info.size,
                            &mut frozen_runs,
                        )?;
                    } else {
                        freeze_and_capture_file_content(
                            mm,
                            fc_handle,
                            oid,
                            lineage,
                            &mut seen_oids,
                            &mut file_contents,
                            &mut surviving_lazy_ranges,
                            &mut invalidated_lazy_ranges,
                            &mut hold,
                            &mut frozen_runs,
                        )?;
                    }
                }

                // Pass 1b: Discover pure anonymous `MAP_SHARED` resident `ExtentSlice`s across all
                // address spaces and deduplicate them by `ExtentId` into shared-anon objects.
                let mut anon_vma_runs: HashMap<(usize, usize), Vec<(u64, ExtentSlice)>> =
                    HashMap::new();
                let mut anon_extent_order: Vec<ExtentId> = Vec::new();
                let mut anon_extent_seen: HashSet<ExtentId> = HashSet::new();
                let mut anon_extent_ranges: Vec<(ExtentId, u64, u64)> = Vec::new();

                for (space_idx, &(_, as_handle, ref vmas)) in space_vmas.iter().enumerate() {
                    for (vma_idx, vma) in vmas.iter().enumerate() {
                        if vma.flags.is_immutable()
                            || vma.is_file_backed()
                            || !vma.flags.is_shared()
                        {
                            continue;
                        }
                        let raw_runs = mm.resident_runs_in_range(as_handle, vma.start, vma.end)?;
                        let runs = coalesce_vma_runs(&raw_runs);
                        for &(_, slice) in &runs {
                            let start_p = u64::from(slice.start_page);
                            let end_p = start_p + u64::from(slice.page_count);
                            if anon_extent_seen.insert(slice.extent) {
                                anon_extent_order.push(slice.extent);
                            }
                            anon_extent_ranges.push((slice.extent, start_p, end_p));
                        }
                        anon_vma_runs.insert((space_idx, vma_idx), runs);
                    }
                }

                let merged_anon_extents = merge_page_ranges(anon_extent_ranges);
                for extent_id in anon_extent_order {
                    let Some(ranges) = merged_anon_extents.get(&extent_id) else {
                        continue;
                    };
                    let Some(&(min_start, _)) = ranges.first() else {
                        continue;
                    };
                    let Some(&(_, max_end)) = ranges.last() else {
                        continue;
                    };
                    let (oid, base_page) = match lineage.shared_anon_extents.get(&extent_id) {
                        Some(&(prev_oid, prev_base))
                            if prev_base <= min_start && !seen_oids.contains(&prev_oid) =>
                        {
                            (prev_oid, prev_base)
                        }
                        _ => (
                            alloc_shared_anon_oid(
                                &mut next_shared_anon_id,
                                &mut used_shared_anon_oids,
                            ),
                            min_start,
                        ),
                    };
                    let total_pages = max_end.saturating_sub(base_page);
                    let size = total_pages.saturating_mul(PAGE_SIZE_U64);
                    seen_oids.insert(oid);
                    file_contents.push(FileContentDesc {
                        object_id: oid,
                        size,
                    });
                    new_shared_anon_extents.insert(extent_id, (oid, base_page));

                    if options.world_stays_stopped_through_commit {
                        for &(r_start, r_end) in ranges {
                            let page_count = page_u32(r_end - r_start)?;
                            let slice = ExtentSlice::new(extent_id, page_u32(r_start)?, page_count);
                            hold.acquire(slice)?;
                            frozen_runs.push(FrozenPageRun {
                                object_id: oid,
                                page_start: r_start - base_page,
                                page_count,
                                source: FrozenRunSource::Extent(slice),
                                discardable: false,
                            });
                        }
                    } else {
                        pending_live_shared_anon.push(PendingSharedAnon {
                            extent_id,
                            oid,
                            base_page,
                            ranges: ranges.clone(),
                        });
                    }
                }

                // Pass 2: Emit `MemorySpaceDesc`s and capture remaining per-space private/anonymous runs.
                for (space_idx, (oid, as_handle, vmas)) in space_vmas.into_iter().enumerate() {
                    let brk_current = mm.current_brk(as_handle).unwrap_or(0);
                    let mut vma_descs = Vec::with_capacity(vmas.len());
                    let mut active_lazy_vmas: Vec<(u64, u64, Handle<FileContent>, u64)> =
                        Vec::new();

                    for (vma_idx, vma) in vmas.iter().enumerate() {
                        if vma.flags.is_immutable() {
                            continue;
                        }

                        // Pure anonymous `MAP_SHARED` VMAs: emit per-extent shared-anon VMA
                        // descriptors for resident runs and plain anonymous descriptors for any
                        // unbacked demand-zero gaps.
                        if !vma.is_file_backed() && vma.flags.is_shared() {
                            let runs = anon_vma_runs
                                .get(&(space_idx, vma_idx))
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let mut cursor = vma.start;
                            for &(run_va, slice) in runs {
                                if run_va > cursor {
                                    vma_descs.push(VmaSnapshotDesc {
                                        start: cursor,
                                        len: run_va - cursor,
                                        prot: vma.prot.0,
                                        kind: vma.kind as u8,
                                        flags: vma.flags.0,
                                        file_object_id: None,
                                        file_offset: 0,
                                    });
                                }
                                let (shared_oid, base_page) =
                                    new_shared_anon_extents[&slice.extent];
                                let run_len = slice.byte_len();
                                let rel_offset = (u64::from(slice.start_page) - base_page)
                                    .saturating_mul(PAGE_SIZE_U64);
                                vma_descs.push(VmaSnapshotDesc {
                                    start: run_va,
                                    len: run_len,
                                    prot: vma.prot.0,
                                    kind: vma.kind as u8,
                                    flags: vma.flags.0,
                                    file_object_id: Some(shared_oid),
                                    file_offset: rel_offset,
                                });
                                cursor = run_va + run_len;
                            }
                            if cursor < vma.end {
                                vma_descs.push(VmaSnapshotDesc {
                                    start: cursor,
                                    len: vma.end - cursor,
                                    prot: vma.prot.0,
                                    kind: vma.kind as u8,
                                    flags: vma.flags.0,
                                    file_object_id: None,
                                    file_offset: 0,
                                });
                            }
                            continue;
                        }

                        let mut file_offset = vma.file_offset;
                        let file_oid = if !vma.is_file_backed() {
                            None
                        } else if let Some(&oid) = fc_handle_to_oid.get(&vma.file_content) {
                            Some(oid)
                        } else if let Some(&(oid, base_page)) =
                            lineage.lazy_file_links.get(&vma.file_content)
                            && seen_oids.contains(&oid)
                        {
                            file_offset = vma
                                .file_offset
                                .saturating_add(base_page.saturating_mul(PAGE_SIZE_U64));
                            Some(oid)
                        } else {
                            None
                        };
                        vma_descs.push(VmaSnapshotDesc {
                            start: vma.start,
                            len: vma.len(),
                            prot: vma.prot.0,
                            kind: vma.kind as u8,
                            flags: vma.flags.0,
                            file_object_id: file_oid,
                            file_offset,
                        });

                        // Only capture private/anonymous pages per AddressSpace
                        // (MAP_SHARED file-backed and shared-anon pages belong canonically to
                        // their FileContent / shared-anon object).
                        let skip_shared_file =
                            vma.is_file_backed() && vma.flags.is_shared() && file_oid.is_some();
                        if skip_shared_file {
                            continue;
                        }

                        if vma.is_file_backed() {
                            active_lazy_vmas.push((
                                vma.start / PAGE_SIZE_U64,
                                vma.end / PAGE_SIZE_U64,
                                vma.file_content,
                                vma.file_offset / PAGE_SIZE_U64,
                            ));
                        }

                        let is_anon_private = !vma.is_file_backed() && !vma.flags.is_shared();
                        capture_vma_runs(
                            mm,
                            as_handle,
                            oid,
                            vma.start,
                            vma.end,
                            file_oid
                                .and_then(crate::extent_tree::image_file_inode)
                                .is_some(),
                            is_anon_private,
                            &mut hold,
                            &mut frozen_runs,
                        )?;
                    }

                    // Compute exact surviving vs invalidated lazy ranges by matching live VMA
                    // `(file_content, aligned file_offset)` identity against `lineage.lazy_backed_ranges`.
                    if let Some(prev_ranges) = lineage.lazy_backed_ranges.get(&oid) {
                        let mut fc_valid_cache: HashMap<Handle<FileContent>, u64> = HashMap::new();
                        let mut kept = Vec::new();
                        for &prev in prev_ranges {
                            for &(vma_s, vma_e, vma_fc, vma_fp) in &active_lazy_vmas {
                                if vma_fc != prev.file_content {
                                    continue;
                                }
                                let ov_s = prev.page_start.max(vma_s);
                                let ov_e = prev.page_end.min(vma_e);
                                if ov_s >= ov_e {
                                    continue;
                                }
                                let expected_fp =
                                    prev.base_file_page.checked_add(ov_s - prev.page_start);
                                let actual_fp = vma_fp.checked_add(ov_s - vma_s);
                                if expected_fp.is_none() || expected_fp != actual_fp {
                                    continue;
                                }
                                let exp_fp = expected_fp.unwrap();
                                let fc_valid_pages =
                                    *fc_valid_cache.entry(vma_fc).or_insert_with(|| {
                                        mm.file_content_backing_valid_bytes(vma_fc)
                                            .unwrap_or(0)
                                            .div_ceil(PAGE_SIZE_U64)
                                    });
                                let max_valid_end =
                                    ov_s.saturating_add(fc_valid_pages.saturating_sub(exp_fp));
                                let clamped_e = ov_e.min(max_valid_end);
                                if ov_s < clamped_e {
                                    kept.push(LazyBackedRange {
                                        page_start: ov_s,
                                        page_end: clamped_e,
                                        file_content: prev.file_content,
                                        base_file_page: exp_fp,
                                    });
                                }
                            }
                        }
                        let inv = compute_invalidated_intervals(prev_ranges, &kept);
                        if !kept.is_empty() {
                            surviving_lazy_ranges.insert(oid, kept);
                        }
                        if !inv.is_empty() {
                            invalidated_lazy_ranges.insert(oid, inv);
                        }
                    }

                    let brk_start = mm
                        .brk_start(as_handle)
                        .ok()
                        .filter(|&b| b != 0)
                        .or_else(|| {
                            vmas.iter()
                                .filter(|v| v.flags.is_brk())
                                .map(|v| v.start)
                                .min()
                        })
                        .unwrap_or(brk_current);
                    memory_spaces.push(MemorySpaceDesc {
                        object_id: oid,
                        brk_start,
                        brk_current,
                        vmas: vma_descs,
                    });
                }

                // Any lazily-backed object that disappeared entirely since the last snapshot
                // has all of its lazy ranges invalidated.
                for (&oid, prev_ranges) in &lineage.lazy_backed_ranges {
                    if !seen_oids.contains(&oid) {
                        let inv = compute_invalidated_intervals(prev_ranges, &[]);
                        if !inv.is_empty() {
                            invalidated_lazy_ranges.insert(oid, inv);
                        }
                    }
                }

                // Drain hardware (Platform::take_dirty) + software (ExtentPool) dirty sets.
                let platform_dirty = mm.platform().take_dirty();
                mm.pool().drain_dirty_with_platform(platform_dirty.as_ref())
            } else {
                DirtyPageSet::new()
            };
            let mut mem_guard = FrozenMemoryGuard {
                hold,
                frozen_runs,
                dirty_pages,
                committed: false,
            };
            if !pending_live_shared_anon.is_empty() {
                capture_live_shared_anon_runs(
                    mm.pool(),
                    options.mode,
                    lineage,
                    &invalidated_lazy_ranges,
                    &pending_live_shared_anon,
                    &mut mem_guard,
                )?;
            }
            mem_guard
        } else {
            FrozenMemoryGuard {
                hold: FrozenExtentHold::new(Arc::new(ExtentPool::new())),
                frozen_runs: Vec::new(),
                dirty_pages: DirtyPageSet::new(),
                committed: false,
            }
        };
        let write_protect_ns = host().monotonic_nanos().saturating_sub(wp_start);

        // 4b. Capture parked live task execution contexts (GPRs, FP/FXSAVE, restart record,
        //     private state) while every task is safely parked under STW.
        let mut live_tasks = Vec::new();
        if options.parts.contains(SnapshotParts::MEMORY) {
            let as_handle_to_oid: HashMap<Handle<AddressSpace>, u64> = address_spaces
                .iter()
                .map(|&(raw_id, h)| (h, address_space_object_id(raw_id)))
                .collect();
            for (task_h, process) in process_states {
                let Some(claim) = input.tasks.try_claim_task(task_h) else {
                    continue;
                };
                let meta = input.tasks.task_meta(&reg_thread, task_h);
                let handles = input.tasks.task_handles(&reg_thread, task_h);
                let as_oid = handles
                    .and_then(|h| as_handle_to_oid.get(&h.address_space).copied())
                    .unwrap_or_else(|| {
                        address_spaces
                            .first()
                            .map(|&(raw_id, _)| address_space_object_id(raw_id))
                            .unwrap_or(0)
                    });
                live_tasks.push(CapturedTaskState {
                    tid: meta.map_or(1, |m| m.tid),
                    tgid: meta.map_or(1, |m| m.tgid),
                    address_space_object_id: as_oid,
                    general_regs: *input.tasks.general_regs_claimed(&claim),
                    fp_state: *input.tasks.fp_state_claimed(&claim),
                    fp_ext: input.tasks.fp_ext_state_claimed(&claim),
                    restart_record: *input.tasks.restart_record_claimed(&claim),
                    private_state: *input.tasks.private_state_claimed(&claim),
                    process,
                });
            }
        }

        let stw_pause_ns = host().monotonic_nanos().saturating_sub(pause_start_ns);

        let frozen = FrozenSnapshot {
            options,
            captured_parts,
            lineage: lineage.clone(),
            saved_clocks,
            sandbox_epoch,
            tables: captured_tables,
            raw_table_blobs: Vec::new(),
            fs_root_blobs: Vec::new(),
            memory_spaces,
            file_contents,
            surviving_lazy_ranges,
            invalidated_lazy_ranges,
            next_shared_anon_id,
            shared_anon_fcs: new_shared_anon_fcs,
            shared_anon_extents: new_shared_anon_extents,
            mem_guard,
            transient_secrets,
            live_tasks,
            stw_pause_ns,
            table_dump_ns,
            write_protect_ns,
        };
        Ok((frozen, stw_guard))
    }

    /// Convenience helper: execute STW capture (resuming the world immediately)
    /// and then commit the frozen snapshot into `store`.
    pub fn capture_snapshot<P: Platform>(
        input: &CaptureInput<'_, P>,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        lineage: &mut SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<CommittedSnapshot, SnapshotError> {
        let frozen = Self::prepare_snapshot_stw(input, options, lineage, kick_vcpu)?;
        let committed = frozen.commit_to_store(store)?;
        *lineage = committed.lineage.clone();
        Ok(committed)
    }

    /// Same-host in-memory fork fast path (Issue #100):
    /// forks parent address spaces and file contents directly via frozen
    /// copy-on-write extent holds in [`ExtentPool`] with **ZERO blob hashing
    /// and ZERO blob uploads**, then applies clone RNG reseed, clock rebase,
    /// identity rewrite, and clone reset hooks.
    #[allow(clippy::too_many_arguments)]
    pub fn fork_in_memory<P: Platform>(
        mm: &MmManager<P>,
        tasks: &TaskTables,
        stw: &StopTheWorldCoordinator,
        quiescence: &QuiescenceDomain,
        thread: &RegisteredThread,
        clock_rebase: Option<&ClockRebase>,
        parent_spaces: &[(u64, Handle<AddressSpace>)],
        parent_files: &[(u64, Handle<FileContent>)],
        new_job_id: JobId,
        new_network_identity: Option<String>,
        stw_timeout: Duration,
        identity_hook: Option<&dyn IdentityRewriteHook>,
        clone_hooks: &[&dyn CloneResetHook],
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<InMemoryForkResult, SnapshotError> {
        let stw_guard = stw.stop_the_world(tasks, quiescence, stw_timeout, kick_vcpu)?;
        refuse_device_mappings(mm, parent_spaces)?;
        let pause_start_ns = host().monotonic_nanos();

        let saved_clocks = match clock_rebase {
            Some(rebase) => SavedClocks::from(rebase.capture_snapshot_clocks()),
            None => {
                let h = host();
                SavedClocks {
                    monotonic_ns: h.monotonic_nanos(),
                    realtime_ns: h.realtime_nanos(),
                    boottime_ns: h.boottime_nanos(),
                }
            }
        };

        struct ForkCleanupGuard<'a, P: Platform> {
            mm: &'a MmManager<P>,
            thread: &'a RegisteredThread,
            child_spaces: Vec<(u64, Handle<AddressSpace>)>,
            child_files: Vec<(u64, Handle<FileContent>)>,
            owned_slices: Vec<ExtentSlice>,
            armed: bool,
        }

        impl<P: Platform> Drop for ForkCleanupGuard<'_, P> {
            fn drop(&mut self) {
                for slice in self.owned_slices.drain(..) {
                    let _ = self.mm.pool().release_range(slice);
                }
                if !self.armed {
                    return;
                }
                // Destroy AddressSpaces before FileContents so all rmap entries detach cleanly.
                for (_, as_h) in self.child_spaces.drain(..) {
                    let _ = self.mm.destroy_address_space(self.thread, as_h);
                }
                for (_, fc_h) in self.child_files.drain(..) {
                    let _ = self.mm.destroy_file_content(self.thread, fc_h);
                }
            }
        }

        let mut guard = ForkCleanupGuard {
            mm,
            thread,
            child_spaces: Vec::with_capacity(parent_spaces.len()),
            child_files: Vec::with_capacity(parent_files.len()),
            owned_slices: Vec::new(),
            armed: true,
        };
        let mut parent_fc_to_child_fc: HashMap<Handle<FileContent>, Handle<FileContent>> =
            HashMap::with_capacity(parent_files.len());
        let mut shared_pages = 0usize;

        for &(raw_id, fc) in parent_files {
            let info = mm.file_content_info(fc)?;
            shared_pages += info.cached_pages as usize;
            let cloned = mm.clone_file_content(thread, fc)?;
            parent_fc_to_child_fc.insert(fc, cloned);
            guard.child_files.push((raw_id, cloned));
        }

        // Read every parent space BEFORE `fork_cow` materializes shared gaps, so each parent
        // backing gets exactly one child copy that every child space shares.
        let mut parent_vmas = Vec::with_capacity(parent_spaces.len());
        let mut anon_shared_runs: Vec<Vec<(u64, ExtentSlice)>> =
            Vec::with_capacity(parent_spaces.len());
        let mut anon_ranges = Vec::new();
        let mut file_ranges = Vec::new();
        for &(_, as_h) in parent_spaces {
            let vmas = mm.list_vmas(as_h)?;
            let mut runs = Vec::new();
            for vma in &vmas {
                if vma.flags.is_immutable() || !vma.flags.is_shared() {
                    continue;
                }
                if !vma.is_file_backed() {
                    for (va, slice) in mm.resident_runs_in_range(as_h, vma.start, vma.end)? {
                        let start = u64::from(slice.start_page);
                        anon_ranges.push((
                            slice.extent,
                            start,
                            start + u64::from(slice.page_count),
                        ));
                        runs.push((va, slice));
                    }
                } else if !parent_fc_to_child_fc.contains_key(&vma.file_content) {
                    let start = vma.file_offset / PAGE_SIZE_U64;
                    file_ranges.push((vma.file_content, start, start + vma.len() / PAGE_SIZE_U64));
                }
            }
            parent_vmas.push(vmas);
            anon_shared_runs.push(runs);
        }

        let mut anon_backing: HashMap<ExtentId, Vec<(u64, ExtentSlice)>> = HashMap::new();
        for (extent, ranges) in merge_page_ranges(anon_ranges) {
            let copies = anon_backing.entry(extent).or_default();
            for (start, end) in ranges {
                let parent = ExtentSlice::new(extent, page_u32(start)?, page_u32(end - start)?);
                let child = mm.pool().duplicate_slice(parent)?;
                guard.owned_slices.push(child);
                copies.push((start, child));
            }
        }

        // Unlisted shared files become one anonymous shared copy per parent FileContent, so
        // mutations never reach the parent and no FileContent handle is orphaned.
        let mut file_backing: HashMap<Handle<FileContent>, Vec<(u64, ExtentSlice)>> =
            HashMap::new();
        for (fc, ranges) in merge_page_ranges(file_ranges) {
            let copies = file_backing.entry(fc).or_default();
            for (start, end) in ranges {
                let child = mm.pool().alloc_extent(page_u32(end - start)?)?;
                guard.owned_slices.push(child);
                let runs = read_file_pages_for_isolation(
                    mm,
                    fc,
                    start * PAGE_SIZE_U64,
                    (end - start) * PAGE_SIZE_U64,
                )?;
                for (rel, bytes) in runs {
                    mm.pool()
                        .copy_to_guest(child.extent, child.byte_offset() + rel, &bytes)
                        .map_err(|_| {
                            SnapshotError::InvalidArgument(
                                "failed writing isolated MAP_SHARED file copy".into(),
                            )
                        })?;
                }
                copies.push((start, child));
            }
        }

        let rw_prot = Prot::READ.union(Prot::WRITE);
        for (space_idx, &(raw_id, as_h)) in parent_spaces.iter().enumerate() {
            let child_as = mm.fork_cow(thread, as_h)?;
            guard.child_spaces.push((raw_id, child_as));

            for vma in &parent_vmas[space_idx] {
                if vma.flags.is_immutable() {
                    continue;
                }

                if vma.is_file_backed() && vma.flags.is_shared() {
                    if let Some(&child_fc) = parent_fc_to_child_fc.get(&vma.file_content) {
                        // Rebind child's file-backed MAP_SHARED VMA to the CoW-cloned child FileContent
                        // so parent and child sandboxes never mutate each other's file cache.
                        mm.mmap_file(
                            thread,
                            child_as,
                            vma.start,
                            vma.len(),
                            vma.prot,
                            MAP_SHARED | MAP_FIXED,
                            child_fc,
                            vma.file_offset,
                        )?;
                    } else {
                        mm.mmap_anonymous(
                            thread,
                            child_as,
                            vma.start,
                            vma.len(),
                            vma.prot,
                            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
                        )?;
                        let child = child_backing_slice(
                            &file_backing,
                            &vma.file_content,
                            vma.file_offset / PAGE_SIZE_U64,
                            page_u32(vma.len() / PAGE_SIZE_U64)?,
                        )?;
                        mm.map_shared_anon_slice(child_as, vma.start, child)?;
                    }
                } else if vma.is_file_backed() && !vma.flags.is_shared() {
                    if let Some(&child_fc) = parent_fc_to_child_fc.get(&vma.file_content) {
                        // Rebind child's MAP_PRIVATE file VMA to `child_fc` while preserving
                        // any CoW-broken private pages inherited from `parent_as`.
                        let cow_runs = mm.resident_runs_in_range(child_as, vma.start, vma.end)?;
                        let mut cow_bytes = Vec::with_capacity(cow_runs.len());
                        for (run_va, slice) in cow_runs {
                            let byte_len = (slice.page_count as usize) * PAGE_SIZE;
                            let mut buf = vec![0u8; byte_len];
                            mm.pool()
                                .copy_from_guest(slice.extent, slice.byte_offset(), &mut buf)
                                .map_err(|_| {
                                    SnapshotError::InvalidArgument(
                                        "failed reading CoW-broken MAP_PRIVATE extent".into(),
                                    )
                                })?;
                            cow_bytes.push((run_va, buf));
                        }
                        let install_prot = if cow_bytes.is_empty() {
                            vma.prot
                        } else {
                            rw_prot
                        };
                        mm.mmap_file(
                            thread,
                            child_as,
                            vma.start,
                            vma.len(),
                            install_prot,
                            MAP_PRIVATE | MAP_FIXED,
                            child_fc,
                            vma.file_offset,
                        )?;
                        for (va, bytes) in cow_bytes {
                            mm.copy_out(child_as, va, &bytes)?;
                        }
                        if install_prot != vma.prot {
                            mm.mprotect(thread, child_as, vma.start, vma.len(), vma.prot)?;
                        }
                    } else {
                        for (_, slice) in mm.resident_runs_in_range(child_as, vma.start, vma.end)? {
                            shared_pages += slice.page_count as usize;
                        }
                    }
                } else if !vma.is_file_backed() && vma.flags.is_shared() {
                    // Replace the parent-shared backing with the one child copy of each parent
                    // extent, so child spaces keep sharing with each other but not the parent.
                    mm.mmap_anonymous(
                        thread,
                        child_as,
                        vma.start,
                        vma.len(),
                        vma.prot,
                        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
                    )?;
                    for &(va, parent) in &anon_shared_runs[space_idx] {
                        if va < vma.start || va >= vma.end {
                            continue;
                        }
                        let child = child_backing_slice(
                            &anon_backing,
                            &parent.extent,
                            u64::from(parent.start_page),
                            parent.page_count,
                        )?;
                        mm.map_shared_anon_slice(child_as, va, child)?;
                    }
                } else {
                    // Anonymous MAP_PRIVATE VMA: already 100% CoW-shared and isolated by `fork_cow`.
                    for (_, slice) in mm.resident_runs_in_range(child_as, vma.start, vma.end)? {
                        shared_pages += slice.page_count as usize;
                    }
                }
            }
        }

        let stw_pause_ns = host().monotonic_nanos().saturating_sub(pause_start_ns);
        let _ = stw_guard.resume();

        // Post-STW clone specialization (zero blob hashing/upload!).
        // `guard` remains armed until all hooks succeed so any error releases all child resources!
        let mut reseeded_rng_seed = [0u8; 32];
        host().fill_random(&mut reseeded_rng_seed)?;

        let host_mono = host().monotonic_nanos();
        let clock_offsets = ClockOffsets::for_restore(
            saved_clocks.monotonic_ns,
            saved_clocks.boottime_ns,
            host_mono,
            0,
        );
        let child_sandbox_epoch = tasks.sandbox_epoch().saturating_add(1);

        if let Some(hook) = identity_hook {
            hook.rewrite_identity(new_job_id, new_network_identity.as_deref())?;
        }
        let clone_ctx = CloneContext {
            new_job_id,
            new_network_identity: new_network_identity.as_deref(),
            sandbox_epoch: child_sandbox_epoch,
            reseeded_rng_seed,
            clock_offsets,
        };
        for hook in clone_hooks {
            hook.on_clone_reset(&clone_ctx)?;
        }

        guard.armed = false;
        let child_spaces = core::mem::take(&mut guard.child_spaces);
        let child_files = core::mem::take(&mut guard.child_files);

        Ok(InMemoryForkResult {
            new_job_id,
            child_spaces,
            child_files,
            clock_offsets,
            saved_clocks,
            reseeded_rng_seed,
            child_sandbox_epoch,
            stw_pause_ns,
            shared_pages,
            blobs_written: 0,
            bytes_hashed: 0,
        })
    }
}

/// Sort and merge overlapping `[start, end)` page ranges per backing key.
fn merge_page_ranges<K: std::hash::Hash + Eq>(
    ranges: Vec<(K, u64, u64)>,
) -> HashMap<K, Vec<(u64, u64)>> {
    let mut by_key: HashMap<K, Vec<(u64, u64)>> = HashMap::new();
    for (key, start, end) in ranges {
        by_key.entry(key).or_default().push((start, end));
    }
    for ranges in by_key.values_mut() {
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for &(start, end) in ranges.iter() {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        *ranges = merged;
    }
    by_key
}

/// Child slice standing in for parent pages `[start, start + count)` of backing `key`.
fn child_backing_slice<K: std::hash::Hash + Eq>(
    backing: &HashMap<K, Vec<(u64, ExtentSlice)>>,
    key: &K,
    start: u64,
    count: u32,
) -> Result<ExtentSlice, SnapshotError> {
    let missing =
        || SnapshotError::InvalidArgument("fork_in_memory: unmapped shared backing".into());
    let copies = backing.get(key).ok_or_else(missing)?;
    let idx = copies.partition_point(|&(s, _)| s <= start);
    let &(copy_start, child) = idx
        .checked_sub(1)
        .and_then(|i| copies.get(i))
        .ok_or_else(missing)?;
    Ok(child.subrange(page_u32(start - copy_start)?, count)?)
}

/// A device mapping is host device memory, not guest RAM the format can carry: restoring
/// it as anything else would hand the guest wrong memory at a device address.
fn refuse_device_mappings<P: Platform>(
    mm: &MmManager<P>,
    spaces: &[(u64, Handle<AddressSpace>)],
) -> Result<(), SnapshotError> {
    for &(_, space) in spaces {
        if mm.has_device_mappings(space)? {
            return Err(SnapshotError::InvalidArgument(
                "address space has a live device mapping (GPU memory); snapshot and clone \
                 of it are not supported"
                    .into(),
            ));
        }
    }
    Ok(())
}

fn page_u32(pages: u64) -> Result<u32, SnapshotError> {
    u32::try_from(pages)
        .map_err(|_| SnapshotError::InvalidArgument("fork_in_memory: page range overflow".into()))
}

/// Read the non-zero bytes of `[file_offset, file_offset + vma_len)` of an unenumerated
/// `MAP_SHARED` file as `(offset relative to file_offset, bytes)` runs for `fork_in_memory`.
fn read_file_pages_for_isolation<P: Platform>(
    mm: &MmManager<P>,
    fc: Handle<FileContent>,
    file_offset: u64,
    vma_len: u64,
) -> Result<Vec<(u64, Vec<u8>)>, SnapshotError> {
    let info = mm.file_content_info(fc)?;
    let start_file_page = file_offset / PAGE_SIZE_U64;
    let vma_pages = vma_len / PAGE_SIZE_U64;
    let end_file_page = start_file_page.saturating_add(vma_pages);
    let mut out = Vec::new();

    if info.has_backing {
        // Lazily-backed file: read up to EOF so unfaulted pages are preserved too.
        let eof_end = info.size.min(file_offset.saturating_add(vma_len));
        if eof_end > file_offset {
            let mut cursor = file_offset;
            while cursor < eof_end {
                let chunk_len = ((eof_end - cursor) as usize).min(64 * PAGE_SIZE);
                let mut buf = vec![0u8; chunk_len];
                let n = mm.read_file(fc, cursor, &mut buf)?;
                if n == 0 {
                    break;
                }
                buf.truncate(n);
                if !is_all_zero(&buf) {
                    let va = cursor - file_offset;
                    out.push((va, buf));
                }
                cursor += n as u64;
            }
        }
        return Ok(out);
    }

    // Pure in-memory FileContent: iterate ONLY cached resident extents in O(resident)!
    for (ext_fp, slice, _cow) in mm.file_content_resident_extents(fc)? {
        let ext_end = ext_fp.saturating_add(u64::from(slice.page_count));
        let ov_start = ext_fp.max(start_file_page);
        let ov_end = ext_end.min(end_file_page);
        if ov_start >= ov_end {
            continue;
        }
        let rel_page = (ov_start - ext_fp) as u32;
        let count = (ov_end - ov_start) as u32;
        let sub = slice.subrange(rel_page, count)?;
        let byte_len = (count as usize) * PAGE_SIZE;
        let mut buf = vec![0u8; byte_len];
        mm.pool()
            .copy_from_guest(sub.extent, sub.byte_offset(), &mut buf)
            .map_err(|_| {
                SnapshotError::InvalidArgument(
                    "failed reading MAP_SHARED FileContent extent".into(),
                )
            })?;
        let va = (ov_start - start_file_page) * PAGE_SIZE_U64;
        out.push((va, buf));
    }
    Ok(out)
}

// ===========================================================================
// STW O(resident) extent enumeration helpers (coalescing contiguous slices)
// ===========================================================================

fn alloc_shared_anon_oid(next_id: &mut u64, used_oids: &mut HashSet<u64>) -> u64 {
    loop {
        let raw = *next_id;
        *next_id = raw.wrapping_add(1).max(1);
        let oid = shared_anon_object_id(raw);
        if used_oids.insert(oid) {
            return oid;
        }
    }
}

fn coalesce_vma_runs(runs: &[(u64, ExtentSlice)]) -> Vec<(u64, ExtentSlice)> {
    let mut out: Vec<(u64, ExtentSlice)> = Vec::with_capacity(runs.len());
    for &(run_va, slice) in runs {
        if let Some((prev_va, prev_slice)) = out.last_mut()
            && prev_va.checked_add(prev_slice.byte_len()) == Some(run_va)
            && prev_slice.extent == slice.extent
            && prev_slice.start_page.checked_add(prev_slice.page_count) == Some(slice.start_page)
            && let Some(new_cnt) = prev_slice.page_count.checked_add(slice.page_count)
        {
            prev_slice.page_count = new_cnt;
        } else {
            out.push((run_va, slice));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn freeze_and_capture_file_content<P: Platform>(
    mm: &MmManager<P>,
    fc_handle: Handle<FileContent>,
    oid: u64,
    lineage: &SnapshotLineage,
    seen_oids: &mut HashSet<u64>,
    file_contents: &mut Vec<FileContentDesc>,
    surviving_lazy_ranges: &mut HashMap<u64, Vec<LazyBackedRange>>,
    invalidated_lazy_ranges: &mut HashMap<u64, Vec<(u64, u64)>>,
    hold: &mut FrozenExtentHold,
    frozen_runs: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    mm.write_protect_file_content(fc_handle)?;
    let info = mm.file_content_info(fc_handle)?;
    seen_oids.insert(oid);
    file_contents.push(FileContentDesc {
        object_id: oid,
        size: info.size,
    });
    let total_pages = info.size.div_ceil(PAGE_SIZE_U64);

    // Compute exact lazy backing survival & invalidation for this FileContent
    // (including `truncate_file` shrink + regrow via `backing_valid_bytes`).
    if let Some(prev_ranges) = lineage.lazy_backed_ranges.get(&oid) {
        let valid_bytes = mm.file_content_backing_valid_bytes(fc_handle)?;
        let valid_lazy_pages = valid_bytes.min(info.size).div_ceil(PAGE_SIZE_U64);
        let mut kept = Vec::new();
        for &prev in prev_ranges {
            if prev.file_content == fc_handle && prev.base_file_page == 0 {
                let end = prev.page_end.min(valid_lazy_pages);
                if prev.page_start < end {
                    kept.push(LazyBackedRange {
                        page_start: prev.page_start,
                        page_end: end,
                        file_content: prev.file_content,
                        base_file_page: prev.base_file_page,
                    });
                }
            }
        }
        let inv = compute_invalidated_intervals(prev_ranges, &kept);
        if !kept.is_empty() {
            surviving_lazy_ranges.insert(oid, kept);
        }
        if !inv.is_empty() {
            invalidated_lazy_ranges.insert(oid, inv);
        }
    }

    if info.cached_pages > 0 {
        capture_file_content_runs(mm, fc_handle, oid, total_pages, hold, frozen_runs)?;
    }
    Ok(())
}

struct PendingSharedAnon {
    extent_id: ExtentId,
    oid: u64,
    base_page: u64,
    ranges: Vec<(u64, u64)>,
}

fn capture_live_shared_anon_runs(
    pool: &ExtentPool,
    mode: SnapshotMode,
    lineage: &SnapshotLineage,
    invalidated_lazy_ranges: &HashMap<u64, Vec<(u64, u64)>>,
    pending: &[PendingSharedAnon],
    mem_guard: &mut FrozenMemoryGuard,
) -> Result<(), SnapshotError> {
    let copy_subrange = |extent_id: ExtentId,
                         oid: u64,
                         base_page: u64,
                         sub_start: u64,
                         sub_end: u64,
                         out: &mut Vec<FrozenPageRun>|
     -> Result<(), SnapshotError> {
        let page_count = page_u32(sub_end - sub_start)?;
        let slice = ExtentSlice::new(extent_id, page_u32(sub_start)?, page_count);
        let mut buf = vec![0u8; (page_count as usize) * PAGE_SIZE];
        pool.copy_from_guest(slice.extent, slice.byte_offset(), &mut buf)
            .map_err(|_| {
                SnapshotError::InvalidArgument("failed reading shared anonymous run".into())
            })?;
        out.push(FrozenPageRun {
            object_id: oid,
            page_start: sub_start - base_page,
            page_count,
            source: FrozenRunSource::CopiedBytes {
                slice: Some(slice),
                bytes: buf,
            },
            discardable: false,
        });
        Ok(())
    };

    let rollback_remaining = |mem_guard: &FrozenMemoryGuard, start_idx: usize| {
        for item in &pending[start_idx..] {
            for &(r_start, r_end) in &item.ranges {
                if let (Ok(start), Ok(count)) = (page_u32(r_start), page_u32(r_end - r_start)) {
                    rollback_slice_dirty(
                        pool,
                        &mem_guard.dirty_pages,
                        ExtentSlice::new(item.extent_id, start, count),
                    );
                }
            }
        }
    };

    for (idx, item) in pending.iter().enumerate() {
        let extent_id = item.extent_id;
        let oid = item.oid;
        let base_page = item.base_page;
        let ranges = &item.ranges;

        if mode == SnapshotMode::Full {
            for &(r_start, r_end) in ranges {
                if let Err(err) = copy_subrange(
                    extent_id,
                    oid,
                    base_page,
                    r_start,
                    r_end,
                    &mut mem_guard.frozen_runs,
                ) {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            }
            continue;
        }

        let obj_clean = lineage.clean_pages.get(&oid);
        let inv_ranges = invalidated_lazy_ranges.get(&oid);
        for &(r_start, r_end) in ranges {
            let start_u32 = match page_u32(r_start) {
                Ok(v) => v,
                Err(err) => {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            };
            let page_count = match page_u32(r_end - r_start) {
                Ok(v) => v,
                Err(err) => {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            };
            let dirty_base = pool.dirty_page_for(extent_id, start_u32).ok();

            let mut run_start = r_start;
            let mut run_is_clean: Option<bool> = None;

            for rel in 0..page_count {
                let p = r_start + u64::from(rel);
                let logical_page = p - base_page;
                let ext_page = start_u32 + rel;
                let prev_rec = obj_clean.and_then(|m| m.get(&logical_page).copied());
                let in_inv = is_in_ranges(inv_ranges, logical_page);
                let is_clean = is_provably_clean_page(
                    &mem_guard.dirty_pages,
                    prev_rec,
                    in_inv,
                    extent_id,
                    ext_page,
                    dirty_page_at(dirty_base, rel),
                );
                match run_is_clean {
                    None => {
                        run_start = p;
                        run_is_clean = Some(is_clean);
                    }
                    Some(prev_clean) if prev_clean == is_clean => {}
                    Some(prev_clean) => {
                        if prev_clean {
                            let cnt = (p - run_start) as u32;
                            mem_guard.frozen_runs.push(FrozenPageRun {
                                object_id: oid,
                                page_start: run_start - base_page,
                                page_count: cnt,
                                source: FrozenRunSource::CleanSharedAnon,
                                discardable: false,
                            });
                        } else if let Err(err) = copy_subrange(
                            extent_id,
                            oid,
                            base_page,
                            run_start,
                            p,
                            &mut mem_guard.frozen_runs,
                        ) {
                            rollback_remaining(mem_guard, idx);
                            return Err(err);
                        }
                        run_start = p;
                        run_is_clean = Some(is_clean);
                    }
                }
            }

            if let Some(prev_clean) = run_is_clean {
                if prev_clean {
                    let cnt = (r_end - run_start) as u32;
                    mem_guard.frozen_runs.push(FrozenPageRun {
                        object_id: oid,
                        page_start: run_start - base_page,
                        page_count: cnt,
                        source: FrozenRunSource::CleanSharedAnon,
                        discardable: false,
                    });
                } else if let Err(err) = copy_subrange(
                    extent_id,
                    oid,
                    base_page,
                    run_start,
                    r_end,
                    &mut mem_guard.frozen_runs,
                ) {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

fn capture_migrated_lazy_file_runs<P: Platform>(
    mm: &MmManager<P>,
    fc_handle: Handle<FileContent>,
    oid: u64,
    size: u64,
    out: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    if size == 0 {
        return Ok(());
    }
    let aligned_len = size.div_ceil(PAGE_SIZE_U64).saturating_mul(PAGE_SIZE_U64);
    let runs = read_file_pages_for_isolation(mm, fc_handle, 0, aligned_len)?;
    for (byte_off, mut bytes) in runs {
        let page_start = byte_off / PAGE_SIZE_U64;
        let rem = bytes.len() % PAGE_SIZE;
        if rem != 0 {
            bytes.resize(bytes.len() + (PAGE_SIZE - rem), 0);
        }
        let page_count = page_u32((bytes.len() / PAGE_SIZE) as u64)?;
        if page_count > 0 {
            out.push(FrozenPageRun {
                object_id: oid,
                page_start,
                page_count,
                source: FrozenRunSource::CopiedBytes { slice: None, bytes },
                discardable: false,
            });
        }
    }
    Ok(())
}

fn capture_file_content_runs<P: Platform>(
    mm: &MmManager<P>,
    fc: Handle<FileContent>,
    oid: u64,
    total_pages: u64,
    hold: &mut FrozenExtentHold,
    out: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    let extents = mm.file_content_resident_extents(fc)?;
    let mut cur: Option<(u64, ExtentSlice)> = None;

    for (file_page, slice, _cow) in extents {
        if file_page >= total_pages {
            break;
        }
        let avail = (total_pages - file_page).min(u64::from(slice.page_count)) as u32;
        if avail == 0 {
            continue;
        }
        let clipped = if avail < slice.page_count {
            slice.subrange(0, avail)?
        } else {
            slice
        };
        if let Some((run_start, ref mut run_slice)) = cur
            && run_start.checked_add(u64::from(run_slice.page_count)) == Some(file_page)
            && run_slice.extent == clipped.extent
            && run_slice.start_page.checked_add(run_slice.page_count) == Some(clipped.start_page)
            && let Some(new_cnt) = run_slice.page_count.checked_add(clipped.page_count)
        {
            run_slice.page_count = new_cnt;
            continue;
        }
        if let Some((run_start, run_slice)) = cur.take() {
            hold.acquire(run_slice)?;
            out.push(FrozenPageRun {
                object_id: oid,
                page_start: run_start,
                page_count: run_slice.page_count,
                source: FrozenRunSource::Extent(run_slice),
                discardable: false,
            });
        }
        cur = Some((file_page, clipped));
    }

    if let Some((run_start, run_slice)) = cur {
        hold.acquire(run_slice)?;
        out.push(FrozenPageRun {
            object_id: oid,
            page_start: run_start,
            page_count: run_slice.page_count,
            source: FrozenRunSource::Extent(run_slice),
            discardable: false,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn capture_vma_runs<P: Platform>(
    mm: &MmManager<P>,
    as_handle: Handle<AddressSpace>,
    oid: u64,
    vma_start: u64,
    vma_end: u64,
    image_file: bool,
    discardable: bool,
    hold: &mut FrozenExtentHold,
    out: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    let resident_runs = if image_file {
        mm.private_file_overrides(as_handle, vma_start, vma_end)?
    } else {
        mm.resident_runs_in_range(as_handle, vma_start, vma_end)?
    };
    let mut cur: Option<(u64, ExtentSlice)> = None;

    let flush_run = |run_start: u64,
                     run_slice: ExtentSlice,
                     hold: &mut FrozenExtentHold,
                     out: &mut Vec<FrozenPageRun>|
     -> Result<(), SnapshotError> {
        hold.acquire(run_slice)?;
        out.push(FrozenPageRun {
            object_id: oid,
            page_start: run_start,
            page_count: run_slice.page_count,
            source: FrozenRunSource::Extent(run_slice),
            discardable,
        });
        Ok(())
    };

    for (run_va, slice) in resident_runs {
        let page = run_va / PAGE_SIZE_U64;
        if let Some((run_start, ref mut run_slice)) = cur
            && run_start.checked_add(u64::from(run_slice.page_count)) == Some(page)
            && run_slice.extent == slice.extent
            && run_slice.start_page.checked_add(run_slice.page_count) == Some(slice.start_page)
            && let Some(new_cnt) = run_slice.page_count.checked_add(slice.page_count)
        {
            run_slice.page_count = new_cnt;
            continue;
        }
        if let Some((run_start, run_slice)) = cur.take() {
            flush_run(run_start, run_slice, hold, out)?;
        }
        cur = Some((page, slice));
    }

    if let Some((run_start, run_slice)) = cur {
        flush_run(run_start, run_slice, hold, out)?;
    }
    Ok(())
}

// ===========================================================================
// Background commit: Delta vs Full memory packing + ExtentTree update
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn commit_memory_delta(
    store: &Arc<dyn BlobStore>,
    pool: &ExtentPool,
    options: &CaptureOptions,
    lineage: &mut SnapshotLineage,
    frozen_runs: &[FrozenPageRun],
    surviving_lazy_ranges: &HashMap<u64, Vec<LazyBackedRange>>,
    invalidated_lazy_ranges: &HashMap<u64, Vec<(u64, u64)>>,
    dirty_pages: &DirtyPageSet,
    stats: &mut SnapshotCommitStats,
) -> Result<BlobId, SnapshotError> {
    // Pending true-dirty contiguous runs to pack into ExtentPacker.
    struct PendingPackRun {
        object_id: u64,
        page_start: u64,
        extents: Vec<(Option<ExtentId>, u32)>,
        bytes: Vec<u8>,
    }

    // Lazily open the prior tree ONLY for on-demand lookup of faulted/dirty pages
    // that have no local `CleanPageRecord` yet (never calling `collect_all()`).
    let prev_tree = lineage
        .last_memory_tree_root
        .map(|root| ExtentTreeReader::new(Arc::clone(store), root));

    let mut updates: Vec<ExtentUpdate> = Vec::new();

    // Emit removals for invalidated lazy ranges FIRST (chronological order in
    // `normalize_updates` ensures any newly allocated/faulted pages at the same VA
    // cleanly override these removals below).
    for (&oid, ranges) in invalidated_lazy_ranges {
        for &(s, e) in ranges {
            push_remove_range(&mut updates, oid, s, e);
        }
    }

    let mut pending_packs: Vec<PendingPackRun> = Vec::new();
    let mut zero_updates: Vec<(u64, u64, Option<ExtentId>, u32)> = Vec::new();
    let mut preserved_reused_updates: Vec<(u64, u64, ExtentBacking)> = Vec::new();
    let mut visited_pages: HashMap<u64, HashSet<u64>> = HashMap::new();
    let mut page_buf = [0u8; PAGE_SIZE];
    let mut discard = ZeroDiscard::new(pool, options);

    for run in frozen_runs {
        let visited = visited_pages.entry(run.object_id).or_default();
        if matches!(run.source, FrozenRunSource::CleanSharedAnon) {
            for rel in 0..run.page_count {
                let logical_page = run.page_start.checked_add(u64::from(rel)).ok_or_else(|| {
                    SnapshotError::InvalidExtentTree("logical page overflow".into())
                })?;
                visited.insert(logical_page);
            }
            stats.clean_pages_reused += u64::from(run.page_count);
            continue;
        }

        let obj_clean = lineage.clean_pages.entry(run.object_id).or_default();
        let inv_ranges = invalidated_lazy_ranges.get(&run.object_id);
        let dirty_base = match &run.source {
            FrozenRunSource::Extent(slice) => {
                pool.dirty_page_for(slice.extent, slice.start_page).ok()
            }
            FrozenRunSource::CopiedBytes { .. } | FrozenRunSource::CleanSharedAnon => None,
        };

        for rel in 0..run.page_count {
            let logical_page = run
                .page_start
                .checked_add(u64::from(rel))
                .ok_or_else(|| SnapshotError::InvalidExtentTree("logical page overflow".into()))?;
            visited.insert(logical_page);

            let prev_rec = obj_clean.get(&logical_page).copied();
            let in_invalidated = is_in_ranges(inv_ranges, logical_page);

            let (cur_ext_id, cur_ext_page) = match &run.source {
                FrozenRunSource::Extent(slice) => {
                    let ext_page = slice.start_page + rel;
                    if is_provably_clean_page(
                        dirty_pages,
                        prev_rec,
                        in_invalidated,
                        slice.extent,
                        ext_page,
                        dirty_page_at(dirty_base, rel),
                    ) {
                        stats.clean_pages_reused += 1;
                        continue;
                    }
                    (Some(slice.extent), ext_page)
                }
                FrozenRunSource::CopiedBytes { slice, .. } => match slice {
                    Some(s) => (Some(s.extent), s.start_page + rel),
                    None => (None, 0),
                },
                FrozenRunSource::CleanSharedAnon => unreachable!(),
            };

            // Candidate dirty page: read frozen bytes.
            stats.dirty_pages_scanned += 1;
            read_frozen_page(pool, &run.source, rel, &mut page_buf)?;

            // False-dirt filtering (Issue #100): resolve base backing from `clean_pages`
            // or on-demand from `prev_tree` (O(log N), zero eager full-tree scan!).
            if options.filter_false_dirty {
                let base_backing = if let Some(prev) = prev_rec {
                    Some(prev.backing)
                } else if let Some(ref tree) = prev_tree {
                    lookup_single_page_backing(tree, run.object_id, logical_page)?
                } else {
                    None
                };
                if let Some(base_b) = base_backing
                    && page_matches_backing(store.as_ref(), &page_buf, base_b)?
                {
                    stats.false_dirty_pages += 1;
                    if matches!(base_b, ExtentBacking::Zero { .. }) {
                        discard.push(run.discardable, cur_ext_id, cur_ext_page);
                    }
                    // Update clean tracking to current (ExtentId, extent_page) keeping old blob pointer!
                    obj_clean.insert(
                        logical_page,
                        CleanPageRecord {
                            extent_id: cur_ext_id,
                            extent_page: cur_ext_page,
                            backing: base_b,
                        },
                    );
                    if in_invalidated {
                        // Override the earlier invalidated-range removal while still uploading 0 data bytes!
                        preserved_reused_updates.push((run.object_id, logical_page, base_b));
                    }
                    continue;
                }
            }

            // Zero-page folding: avoid packing 4 KiB of zeros.
            if options.fold_zero_pages && is_all_zero(&page_buf) {
                stats.dirty_pages_committed += 1;
                stats.zero_pages_folded += 1;
                discard.push(run.discardable, cur_ext_id, cur_ext_page);
                zero_updates.push((run.object_id, logical_page, cur_ext_id, cur_ext_page));
                continue;
            }

            // True dirty non-zero page: coalesce into contiguous PendingPackRun.
            stats.dirty_pages_committed += 1;
            if let Some(last) = pending_packs.last_mut()
                && last.object_id == run.object_id
                && last.page_start.checked_add(last.extents.len() as u64) == Some(logical_page)
            {
                last.extents.push((cur_ext_id, cur_ext_page));
                last.bytes.extend_from_slice(&page_buf);
            } else {
                let mut bytes = Vec::with_capacity(PAGE_SIZE);
                bytes.extend_from_slice(&page_buf);
                pending_packs.push(PendingPackRun {
                    object_id: run.object_id,
                    page_start: logical_page,
                    extents: vec![(cur_ext_id, cur_ext_page)],
                    bytes,
                });
            }
        }
    }
    stats.zero_pages_discarded += discard.finish();

    // Pack all true-dirty runs into ExtentPacker.
    let mut packer = ExtentPacker::new(store.as_ref(), options.blob_cap)?;
    for run in &pending_packs {
        let _ = packer.push(&run.bytes)?;
    }
    let data_blobs_written = packer.blobs_written() as u64;
    let packed_slices = packer.finish()?;
    let mut unique_blobs_written: HashSet<BlobId> = HashSet::new();

    for (run, slices) in pending_packs.into_iter().zip(packed_slices) {
        let obj_clean = lineage.clean_pages.entry(run.object_id).or_default();
        let mut rel_page = 0usize;
        for slice in slices {
            unique_blobs_written.insert(slice.blob_id);
            stats.data_bytes_written += slice.len as u64;
            stats.memory_data_bytes_written += slice.len as u64;
            let count = (slice.len as usize) / PAGE_SIZE;
            let backing = ExtentBacking::Blob {
                blob_id: slice.blob_id,
                blob_offset: slice.offset,
                len: slice.len,
            };
            updates.push(ExtentUpdate::set(
                run.object_id,
                run.page_start + (rel_page as u64),
                count as u32,
                backing,
            ));
            for i in 0..count {
                let (ext_id, ext_page) = run.extents[rel_page + i];
                let p_backing = ExtentBacking::Blob {
                    blob_id: slice.blob_id,
                    blob_offset: slice.offset + ((i * PAGE_SIZE) as u32),
                    len: PAGE_SIZE as u32,
                };
                obj_clean.insert(
                    run.page_start + ((rel_page + i) as u64),
                    CleanPageRecord {
                        extent_id: ext_id,
                        extent_page: ext_page,
                        backing: p_backing,
                    },
                );
            }
            rel_page += count;
        }
    }
    stats.memory_data_blobs_written =
        unique_blobs_written.len().max(data_blobs_written as usize) as u64;

    // Emit preserved-backing overrides for pages inside invalidated ranges whose new
    // bytes matched prior backing (0 new data bytes uploaded).
    for (oid, page, backing) in preserved_reused_updates {
        updates.push(ExtentUpdate::set(oid, page, 1, backing));
    }

    // Emit zero-folded updates.
    for (oid, page, ext_id, ext_page) in zero_updates {
        let backing = ExtentBacking::Zero {
            len: PAGE_SIZE as u32,
        };
        updates.push(ExtentUpdate::set(oid, page, 1, backing));
        lineage.clean_pages.entry(oid).or_default().insert(
            page,
            CleanPageRecord {
                extent_id: ext_id,
                extent_page: ext_page,
                backing,
            },
        );
    }

    // Detect pages that were previously in `clean_pages` and are now unmapped or zapped
    // (preserving only pages covered by a surviving exact-identity lazy range).
    let mut removed_keys: Vec<(u64, u64)> = Vec::new();
    for (&oid, pages_map) in &lineage.clean_pages {
        let visited = visited_pages.get(&oid);
        let lazy_ranges = surviving_lazy_ranges.get(&oid);
        for &page in pages_map.keys() {
            if visited.is_some_and(|v| v.contains(&page)) {
                continue;
            }
            if lazy_ranges
                .is_some_and(|rs| rs.iter().any(|r| page >= r.page_start && page < r.page_end))
            {
                stats.clean_pages_reused += 1;
                continue;
            }
            removed_keys.push((oid, page));
        }
    }
    for (oid, page) in removed_keys {
        if let Some(m) = lineage.clean_pages.get_mut(&oid) {
            m.remove(&page);
        }
        updates.push(ExtentUpdate::remove(oid, page, 1));
    }

    // Update `lineage.lazy_backed_ranges` to strictly the surviving unfaulted intervals
    // (promoting all visited/faulted runs into `clean_pages` so the two sets stay disjoint).
    update_lineage_lazy_ranges(lineage, surviving_lazy_ranges, frozen_runs);

    let writer = ExtentTreeWriter::new(store.as_ref(), options.tree_config)?;
    let (new_root, tree_stats) = writer.apply_updates(lineage.last_memory_tree_root, &updates)?;
    stats.index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_nodes_written += tree_stats.index_nodes_written;
    stats.extent_tree_subtrees_reused += tree_stats.subtrees_reused;

    Ok(new_root)
}

#[derive(Default)]
struct FullMemoryChunk {
    object_id: u64,
    page_start: u64,
    extents: Vec<(Option<ExtentId>, u32, bool)>,
    bytes: Vec<u8>,
}

impl FullMemoryChunk {
    fn flush(
        &mut self,
        store: &dyn BlobStore,
        entries: &mut Vec<ExtentEntry>,
        clean: &mut HashMap<u64, HashMap<u64, CleanPageRecord>>,
        written: &mut HashSet<BlobId>,
        stats: &mut SnapshotCommitStats,
    ) -> Result<(), SnapshotError> {
        if self.bytes.is_empty() {
            return Ok(());
        }
        let (blob_id, _) = store.put_data(&self.bytes)?;
        let len = self.bytes.len() as u32;
        written.insert(blob_id);
        stats.data_bytes_written += u64::from(len);
        stats.memory_data_bytes_written += u64::from(len);
        entries.push(ExtentEntry::new(
            self.object_id,
            self.page_start,
            self.extents.len() as u32,
            ExtentBacking::Blob {
                blob_id,
                blob_offset: 0,
                len,
            },
        ));
        let clean = clean.entry(self.object_id).or_default();
        for (i, (extent_id, extent_page, is_resident)) in self.extents.drain(..).enumerate() {
            if is_resident {
                clean.insert(
                    self.page_start + i as u64,
                    CleanPageRecord {
                        extent_id,
                        extent_page,
                        backing: ExtentBacking::Blob {
                            blob_id,
                            blob_offset: (i * PAGE_SIZE) as u32,
                            len: PAGE_SIZE as u32,
                        },
                    },
                );
            }
        }
        self.bytes.clear();
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_memory_full(
    store: &Arc<dyn BlobStore>,
    pool: &ExtentPool,
    options: &CaptureOptions,
    lineage: &mut SnapshotLineage,
    frozen_runs: &[FrozenPageRun],
    surviving_lazy_ranges: &HashMap<u64, Vec<LazyBackedRange>>,
    stats: &mut SnapshotCommitStats,
) -> Result<BlobId, SnapshotError> {
    // Hold page locations only. The frozen extent (or the prior tree's immutable
    // blob) already owns the bytes until commit completes.
    enum PageSource<'a> {
        Resident(&'a FrozenRunSource, u32),
        Blob(BlobId, u32, u32),
    }

    impl PageSource<'_> {
        fn read(
            &self,
            pool: &ExtentPool,
            store: &dyn BlobStore,
            buf: &mut [u8; PAGE_SIZE],
        ) -> Result<(), SnapshotError> {
            match self {
                Self::Resident(source, rel) => read_frozen_page(pool, source, *rel, buf),
                Self::Blob(id, offset, len) => {
                    let (data, padding) = buf.split_at_mut(*len as usize);
                    store.get_range_into(id, u64::from(*offset), data)?;
                    padding.fill(0);
                    Ok(())
                }
            }
        }
    }

    struct LivePageData<'a> {
        extent_id: Option<ExtentId>,
        extent_page: u32,
        is_resident: bool,
        discardable: bool,
        source: PageSource<'a>,
    }

    let mut live_pages = BTreeMap::new();
    let mut page_buf = [0u8; PAGE_SIZE];

    for run in frozen_runs {
        for rel in 0..run.page_count {
            let logical_page = run
                .page_start
                .checked_add(u64::from(rel))
                .ok_or_else(|| SnapshotError::InvalidExtentTree("logical page overflow".into()))?;
            let (extent_id, extent_page) = match &run.source {
                FrozenRunSource::Extent(slice)
                | FrozenRunSource::CopiedBytes {
                    slice: Some(slice), ..
                } => (Some(slice.extent), slice.start_page + rel),
                FrozenRunSource::CopiedBytes { slice: None, .. } => (None, 0),
                FrozenRunSource::CleanSharedAnon => {
                    return Err(SnapshotError::InvalidArgument(
                        "clean shared-anon placeholder cannot be committed as a full snapshot"
                            .into(),
                    ));
                }
            };
            stats.dirty_pages_scanned += 1;
            stats.dirty_pages_committed += 1;
            live_pages.insert(
                (run.object_id, logical_page),
                LivePageData {
                    extent_id,
                    extent_page,
                    is_resident: true,
                    discardable: run.discardable,
                    source: PageSource::Resident(&run.source, rel),
                },
            );
        }
    }

    // Materialize untouched lazy pages strictly from `surviving_lazy_ranges` so Full
    // snapshots have ZERO dependency on any earlier family AND never resurrect
    // unmapped / replaced / truncated lazy ranges!
    if !surviving_lazy_ranges.is_empty()
        && let Some(prev_root) = lineage.last_memory_tree_root
    {
        let reader = ExtentTreeReader::new(Arc::clone(store), prev_root);
        for (&oid, ranges) in surviving_lazy_ranges {
            for r in ranges {
                let mut cursor = r.page_start;
                while cursor < r.page_end {
                    let span = (r.page_end - cursor).min(u64::from(u32::MAX)) as u32;
                    for ext in reader.lookup_range(oid, cursor, span)? {
                        for rel in 0..ext.page_count {
                            let Some(p) = ext.page_start.checked_add(u64::from(rel)) else {
                                break;
                            };
                            if live_pages.contains_key(&(oid, p)) {
                                continue;
                            }
                            let source = match ext.backing.subslice_pages(rel, 1)? {
                                ExtentBacking::Zero { .. } => continue,
                                ExtentBacking::Blob {
                                    blob_id,
                                    blob_offset,
                                    len,
                                } => PageSource::Blob(blob_id, blob_offset, len),
                                ExtentBacking::Peer { .. } => {
                                    return Err(SnapshotError::InvalidExtentTree(
                                        "cannot read unhashed peer extent directly from BlobStore"
                                            .into(),
                                    ));
                                }
                            };
                            stats.dirty_pages_scanned += 1;
                            stats.dirty_pages_committed += 1;
                            live_pages.insert(
                                (oid, p),
                                LivePageData {
                                    extent_id: None,
                                    extent_page: 0,
                                    is_resident: false,
                                    discardable: false,
                                    source,
                                },
                            );
                        }
                    }
                    cursor = cursor.saturating_add(u64::from(span));
                }
            }
        }
    }

    let mut entries: Vec<ExtentEntry> = Vec::with_capacity(live_pages.len());
    let mut new_clean: HashMap<u64, HashMap<u64, CleanPageRecord>> = HashMap::new();
    let mut written_blobs: HashSet<BlobId> = HashSet::new();
    let mut discard = ZeroDiscard::new(pool, options);

    // Step 1 (optional BlobProfile hot-first layout): pack hot profile ranges
    // contiguously at the front of fresh data blobs in exact first-touch order!
    if let Some(ref profile) = options.layout_profile {
        let mut packer = ExtentPacker::new(store.as_ref(), options.blob_cap)?;
        let mut hot_order: Vec<(u64, u64, Option<ExtentId>, u32, bool)> = Vec::new();

        for &range in &profile.entries {
            for rel in 0..range.page_count {
                let Some(p) = range.page_start.checked_add(rel as u64) else {
                    break;
                };
                let key = (range.object_id, p);
                let Some(page_data) = live_pages.remove(&key) else {
                    continue;
                };
                page_data.source.read(pool, store.as_ref(), &mut page_buf)?;
                if options.fold_zero_pages && is_all_zero(&page_buf) {
                    stats.zero_pages_folded += 1;
                    discard.push(
                        page_data.discardable,
                        page_data.extent_id,
                        page_data.extent_page,
                    );
                    let backing = ExtentBacking::Zero {
                        len: PAGE_SIZE as u32,
                    };
                    entries.push(ExtentEntry::new(key.0, key.1, 1, backing));
                    if page_data.is_resident {
                        new_clean.entry(key.0).or_default().insert(
                            key.1,
                            CleanPageRecord {
                                extent_id: page_data.extent_id,
                                extent_page: page_data.extent_page,
                                backing,
                            },
                        );
                    }
                    continue;
                }
                let _ = packer.push(&page_buf)?;
                hot_order.push((
                    key.0,
                    key.1,
                    page_data.extent_id,
                    page_data.extent_page,
                    page_data.is_resident,
                ));
            }
        }

        let packed_hot = packer.finish()?;
        for ((oid, page, ext_id, ext_page, is_resident), slices) in
            hot_order.into_iter().zip(packed_hot)
        {
            if let Some(slice) = slices.into_iter().next() {
                written_blobs.insert(slice.blob_id);
                stats.data_bytes_written += slice.len as u64;
                stats.memory_data_bytes_written += slice.len as u64;
                let backing = ExtentBacking::Blob {
                    blob_id: slice.blob_id,
                    blob_offset: slice.offset,
                    len: slice.len,
                };
                entries.push(ExtentEntry::new(oid, page, 1, backing));
                if is_resident {
                    new_clean.entry(oid).or_default().insert(
                        page,
                        CleanPageRecord {
                            extent_id: ext_id,
                            extent_page: ext_page,
                            backing,
                        },
                    );
                }
            }
        }
    }

    // Preserve fixed-offset cuts within each logical run, writing a chunk as
    // soon as it reaches the blob cap or the next page is discontinuous.
    let mut chunk = FullMemoryChunk::default();
    for ((oid, page), page_data) in live_pages {
        page_data.source.read(pool, store.as_ref(), &mut page_buf)?;
        if options.fold_zero_pages && is_all_zero(&page_buf) {
            stats.zero_pages_folded += 1;
            discard.push(
                page_data.discardable,
                page_data.extent_id,
                page_data.extent_page,
            );
            let backing = ExtentBacking::Zero {
                len: PAGE_SIZE as u32,
            };
            entries.push(ExtentEntry::new(oid, page, 1, backing));
            if page_data.is_resident {
                new_clean.entry(oid).or_default().insert(
                    page,
                    CleanPageRecord {
                        extent_id: page_data.extent_id,
                        extent_page: page_data.extent_page,
                        backing,
                    },
                );
            }
            continue;
        }
        if chunk.object_id != oid
            || chunk.page_start.checked_add(chunk.extents.len() as u64) != Some(page)
            || chunk.bytes.len() == options.blob_cap
        {
            chunk.flush(
                store.as_ref(),
                &mut entries,
                &mut new_clean,
                &mut written_blobs,
                stats,
            )?;
        }
        if chunk.bytes.is_empty() {
            chunk.object_id = oid;
            chunk.page_start = page;
        }
        chunk.bytes.extend_from_slice(&page_buf);
        chunk.extents.push((
            page_data.extent_id,
            page_data.extent_page,
            page_data.is_resident,
        ));
    }
    chunk.flush(
        store.as_ref(),
        &mut entries,
        &mut new_clean,
        &mut written_blobs,
        stats,
    )?;
    stats.zero_pages_discarded += discard.finish();

    entries.sort_by_key(|e| (e.object_id, e.page_start));
    stats.memory_data_blobs_written = written_blobs.len() as u64;
    lineage.clean_pages = new_clean;
    update_lineage_lazy_ranges(lineage, surviving_lazy_ranges, frozen_runs);

    let writer = ExtentTreeWriter::new(store.as_ref(), options.tree_config)?;
    let (root, tree_stats) = writer.build_from_sorted(&entries)?;
    stats.index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_nodes_written += tree_stats.index_nodes_written;

    Ok(root)
}

fn lookup_single_page_backing(
    tree: &ExtentTreeReader,
    object_id: u64,
    page: u64,
) -> Result<Option<ExtentBacking>, SnapshotError> {
    let Some(entry) = tree.lookup_page(object_id, page)? else {
        return Ok(None);
    };
    let next_page = page
        .checked_add(1)
        .ok_or_else(|| SnapshotError::InvalidExtentTree("page index u64::MAX overflow".into()))?;
    Ok(Some(entry.slice_pages(page, next_page)?.backing))
}

fn push_remove_range(updates: &mut Vec<ExtentUpdate>, oid: u64, start: u64, end: u64) {
    let mut cur = start;
    while cur < end {
        let len = (end - cur).min(u64::from(u32::MAX)) as u32;
        updates.push(ExtentUpdate::remove(oid, cur, len));
        cur = cur.saturating_add(u64::from(len));
    }
}

/// Compute exact sorted disjoint page intervals present in `prev` that are NOT
/// covered by `kept`.
fn compute_invalidated_intervals(
    prev: &[LazyBackedRange],
    kept: &[LazyBackedRange],
) -> Vec<(u64, u64)> {
    let mut orig: Vec<(u64, u64)> = prev
        .iter()
        .filter(|r| r.page_start < r.page_end)
        .map(|r| (r.page_start, r.page_end))
        .collect();
    let mut keep: Vec<(u64, u64)> = kept
        .iter()
        .filter(|r| r.page_start < r.page_end)
        .map(|r| (r.page_start, r.page_end))
        .collect();
    merge_intervals(&mut orig);
    merge_intervals(&mut keep);

    let mut out = Vec::new();
    let mut ki = 0usize;
    for (mut os, oe) in orig {
        while ki < keep.len() && keep[ki].1 <= os {
            ki += 1;
        }
        let mut j = ki;
        while j < keep.len() && keep[j].0 < oe {
            let (ks, ke) = keep[j];
            if ks > os {
                out.push((os, ks.min(oe)));
            }
            if ke >= oe {
                os = oe;
                break;
            }
            os = ke;
            j += 1;
        }
        if os < oe {
            out.push((os, oe));
        }
    }
    out
}

fn merge_intervals(intervals: &mut Vec<(u64, u64)>) {
    if intervals.len() < 2 {
        return;
    }
    intervals.sort_unstable();
    let mut write = 0usize;
    for i in 1..intervals.len() {
        let (s, e) = intervals[i];
        if s <= intervals[write].1 {
            intervals[write].1 = intervals[write].1.max(e);
        } else {
            write += 1;
            intervals[write] = (s, e);
        }
    }
    intervals.truncate(write + 1);
}

/// Update `lineage.lazy_backed_ranges` and `lineage.lazy_backed_objects` to hold
/// strictly the surviving unfaulted intervals (subtracting all resident `frozen_runs`
/// that have now been promoted into `lineage.clean_pages`).
fn update_lineage_lazy_ranges(
    lineage: &mut SnapshotLineage,
    surviving: &HashMap<u64, Vec<LazyBackedRange>>,
    frozen_runs: &[FrozenPageRun],
) {
    let mut visited_by_oid: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();
    for run in frozen_runs {
        if let Some(end) = run.page_start.checked_add(u64::from(run.page_count))
            && run.page_start < end
        {
            visited_by_oid
                .entry(run.object_id)
                .or_default()
                .push((run.page_start, end));
        }
    }
    for v in visited_by_oid.values_mut() {
        merge_intervals(v);
    }

    let mut next_ranges: HashMap<u64, Vec<LazyBackedRange>> = HashMap::new();
    for (&oid, ranges) in surviving {
        let visited = visited_by_oid.get(&oid).map(Vec::as_slice).unwrap_or(&[]);
        let mut remaining = Vec::new();
        for &r in ranges {
            if visited.is_empty() {
                remaining.push(r);
                continue;
            }
            let mut cur_s = r.page_start;
            let cur_e = r.page_end;
            let start_idx = visited.partition_point(|&(_, ve)| ve <= cur_s);
            for &(vs, ve) in &visited[start_idx..] {
                if vs >= cur_e {
                    break;
                }
                if vs > cur_s {
                    let sub_e = vs.min(cur_e);
                    remaining.push(LazyBackedRange {
                        page_start: cur_s,
                        page_end: sub_e,
                        file_content: r.file_content,
                        base_file_page: r.base_file_page + (cur_s - r.page_start),
                    });
                }
                if ve >= cur_e {
                    cur_s = cur_e;
                    break;
                }
                cur_s = ve;
            }
            if cur_s < cur_e {
                remaining.push(LazyBackedRange {
                    page_start: cur_s,
                    page_end: cur_e,
                    file_content: r.file_content,
                    base_file_page: r.base_file_page + (cur_s - r.page_start),
                });
            }
        }
        if !remaining.is_empty() {
            next_ranges.insert(oid, remaining);
        }
    }

    lineage.lazy_backed_objects = next_ranges.keys().copied().collect();
    lineage.lazy_backed_ranges = next_ranges;
}

fn read_frozen_page(
    pool: &ExtentPool,
    source: &FrozenRunSource,
    rel_page: u32,
    dst: &mut [u8; PAGE_SIZE],
) -> Result<(), SnapshotError> {
    match source {
        FrozenRunSource::Extent(slice) => {
            let off = ((slice.start_page + rel_page) as u64) * PAGE_SIZE_U64;
            pool.copy_from_guest(slice.extent, off, dst).map_err(|_| {
                SnapshotError::InvalidArgument("failed reading frozen guest extent".into())
            })?;
            Ok(())
        }
        FrozenRunSource::CopiedBytes { bytes, .. } => {
            let start = (rel_page as usize) * PAGE_SIZE;
            dst.copy_from_slice(&bytes[start..start + PAGE_SIZE]);
            Ok(())
        }
        FrozenRunSource::CleanSharedAnon => Err(SnapshotError::InvalidArgument(
            "attempted to read uncopied clean shared-anon run".into(),
        )),
    }
}

/// Returns zero-folded pages of private anonymous VMAs to the host, coalesced into runs.
/// Reading a never-written page through the warden mapping commits it. Only those pages
/// are immutable until commit ends (every writer breaks CoW on the held extent), so only
/// they keep their (zero) content when punched. Clean file pages are not frozen: a
/// `pwrite` lands in place (see `FrozenPageRun::discardable`).
struct ZeroDiscard<'a> {
    pool: &'a ExtentPool,
    enabled: bool,
    run: Option<ExtentSlice>,
    discarded: u64,
}

impl<'a> ZeroDiscard<'a> {
    fn new(pool: &'a ExtentPool, options: &CaptureOptions) -> Self {
        Self {
            pool,
            enabled: options.discard_zero_pages,
            run: None,
            discarded: 0,
        }
    }

    /// Flushes the open run and returns the number of pages discarded.
    fn finish(mut self) -> u64 {
        self.flush();
        self.discarded
    }

    fn push(&mut self, discardable: bool, extent: Option<ExtentId>, page: u32) {
        let Some(extent) = extent.filter(|_| self.enabled && discardable) else {
            return;
        };
        if let Some(run) = &mut self.run
            && run.extent == extent
            && run.start_page + run.page_count == page
        {
            run.page_count += 1;
            return;
        }
        self.flush();
        self.run = Some(ExtentSlice::new(extent, page, 1));
    }

    fn flush(&mut self) {
        if let Some(run) = self.run.take()
            && self.pool.discard_zero_pages(run).is_ok()
        {
            self.discarded += u64::from(run.page_count);
        }
    }
}

impl Drop for ZeroDiscard<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

fn page_matches_backing(
    store: &dyn BlobStore,
    page_bytes: &[u8; PAGE_SIZE],
    backing: ExtentBacking,
) -> Result<bool, SnapshotError> {
    match backing {
        ExtentBacking::Zero { .. } => Ok(is_all_zero(page_bytes)),
        ExtentBacking::Blob {
            blob_id,
            blob_offset,
            len,
        } => {
            let base = store.get_range(&blob_id, blob_offset as u64, len as usize)?;
            if base.len() == PAGE_SIZE {
                Ok(base.as_slice() == page_bytes)
            } else {
                let n = base.len().min(PAGE_SIZE);
                Ok(base[..n] == page_bytes[..n] && is_all_zero(&page_bytes[n..]))
            }
        }
        ExtentBacking::Peer { .. } => Ok(false),
    }
}

#[inline]
fn is_all_zero(bytes: &[u8]) -> bool {
    // Fast word-sized scan in 100% safe Rust.
    let (chunks, rem) = bytes.as_chunks::<8>();
    chunks.iter().all(|c| *c == [0u8; 8]) && rem.iter().all(|&b| b == 0)
}

/// Returns `true` if a `DirtyDelta` table image contains zero dirty chunk records.
fn is_empty_table_delta(bytes: &[u8], info: &rvisor_kernel_table::TableSnapshotInfo) -> bool {
    let meta_len = info.metadata_len as usize;
    if bytes.len() != meta_len.saturating_add(4) {
        return false;
    }
    let chunk_record_count =
        u32::from_le_bytes(bytes[meta_len..meta_len + 4].try_into().expect("4 bytes"));
    chunk_record_count == 0
}

/// Deterministic FNV-1a digest over a table's chunk directory + free-slot state.
pub(crate) fn hash_dir_and_free(
    dir: &[rvisor_kernel_table::ChunkDirEntry],
    free_states: &[rvisor_kernel_table::ChunkFreeState],
) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(PRIME);
        }
    };
    feed(&(dir.len() as u32).to_le_bytes());
    for e in dir {
        feed(&[e.state as u8]);
        feed(&e.gen_floor.to_le_bytes());
        feed(&e.live_count.to_le_bytes());
        feed(&e.retired_count.to_le_bytes());
    }
    feed(&(free_states.len() as u32).to_le_bytes());
    for fs in free_states {
        feed(&(fs.chunk_idx as u32).to_le_bytes());
        feed(&fs.live_count.to_le_bytes());
        feed(&fs.retired_count.to_le_bytes());
        feed(&fs.free_count.to_le_bytes());
        for &w in &fs.free_bitmap {
            feed(&w.to_le_bytes());
        }
    }
    if h == 0 { 1 } else { h }
}
