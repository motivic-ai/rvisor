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

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_blob::{BlobId, DEFAULT_BLOB_CAP};
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{ObjectKind, Platform};
use rvisor_kernel_frames::{ExtentId, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_table::{Handle, PersistError, QuiescenceDomain, Table, TableSchemaDescriptor};
use rvisor_kernel_task::{ClockOffsets, ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};

use crate::cpu_compat::GuestCpuFeatures;
use crate::error::SnapshotError;
use crate::extent_tree::{ExtentBacking, ExtentTreeConfig};
use crate::manifest::{
    FsRootRef, GpuSnapshotMeta, SavedClocks, SnapshotManifest, SnapshotMode, SnapshotParts,
    TableImageIndex, VolumeMountManifestEntry,
};
use crate::profile::BlobProfile;

mod commit;
mod fork;
mod freeze_runs;
mod frozen;
mod prepare;

pub(crate) use commit::hash_dir_and_free;
pub use frozen::{BackgroundCommitHandle, FrozenExtentHold, FrozenSnapshot};

pub(super) const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

static NEXT_FAMILY_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a globally unique non-zero family arena identifier (Issue #100).
pub fn alloc_family_id() -> u64 {
    NEXT_FAMILY_ID.fetch_add(1, Ordering::Relaxed)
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
pub(super) struct CapturedTablePayload {
    pub(super) table_name: String,
    pub(super) kind_id: u16,
    pub(super) schema_version: u32,
    pub(super) schema_digest: u64,
    pub(super) is_full: bool,
    pub(super) unchanged_delta: bool,
    pub(super) image_digest: u64,
    pub(super) retired_total: u64,
    pub(super) dir_free_digest: u64,
    pub(super) bytes: Vec<u8>,
}

/// One frozen resident memory run captured during STW.
#[derive(Clone)]
pub(super) struct FrozenPageRun {
    pub(super) object_id: u64,
    pub(super) page_start: u64,
    pub(super) page_count: u32,
    pub(super) source: FrozenRunSource,
    /// Pages of a private anonymous VMA: every writer breaks CoW while frozen, so a
    /// zero page may be returned to the host. Clean file pages are written in place.
    pub(super) discardable: bool,
}

#[derive(Clone)]
pub(super) enum FrozenRunSource {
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
