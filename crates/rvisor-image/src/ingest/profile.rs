use std::collections::HashMap;
use std::fs;

use rvisor_blob::{BlobId, BlobSlice, PackedRuns};

use crate::format::{ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageXattr};
use crate::reader::ResolvedExtent;

use super::dedup::{DirSlot, FileContent, Node};

// ---------------------------------------------------------------------------
// Memory Attribution Profiling Diagnostics
// ---------------------------------------------------------------------------

/// Point-in-time process memory readings from Linux `/proc/self/status` and
/// `/proc/self/smaps_rollup` (all values in KiB).
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcMemSnapshot {
    /// `VmRSS` from `/proc/self/status` (KiB).
    pub vm_rss_kib: u64,
    /// `VmHWM` (peak RSS) from `/proc/self/status` (KiB).
    pub vm_hwm_kib: u64,
    /// `VmData` from `/proc/self/status` (KiB).
    pub vm_data_kib: u64,
    /// `RssAnon` from `/proc/self/status` (KiB).
    pub rss_anon_kib: u64,
    /// `VmSize` from `/proc/self/status` (KiB).
    pub vm_size_kib: u64,
    /// `Rss` from `/proc/self/smaps_rollup` (KiB), if readable.
    pub smaps_rss_kib: Option<u64>,
    /// `Anonymous` from `/proc/self/smaps_rollup` (KiB), if readable.
    pub smaps_anon_kib: Option<u64>,
    /// `Private_Dirty` from `/proc/self/smaps_rollup` (KiB), if readable.
    pub smaps_private_dirty_kib: Option<u64>,
}

#[cfg(target_os = "linux")]
fn parse_proc_kib(text: &str, prefix: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

impl ProcMemSnapshot {
    /// Capture current process memory counters on Linux; returns `None` on non-Linux hosts or if
    /// `/proc/self/status` cannot be read.
    #[cfg(target_os = "linux")]
    pub fn capture() -> Option<Self> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        let smaps = fs::read_to_string("/proc/self/smaps_rollup").ok();
        Some(Self {
            vm_rss_kib: parse_proc_kib(&status, "VmRSS:").unwrap_or(0),
            vm_hwm_kib: parse_proc_kib(&status, "VmHWM:").unwrap_or(0),
            vm_data_kib: parse_proc_kib(&status, "VmData:").unwrap_or(0),
            rss_anon_kib: parse_proc_kib(&status, "RssAnon:").unwrap_or(0),
            vm_size_kib: parse_proc_kib(&status, "VmSize:").unwrap_or(0),
            smaps_rss_kib: smaps.as_deref().and_then(|s| parse_proc_kib(s, "Rss:")),
            smaps_anon_kib: smaps
                .as_deref()
                .and_then(|s| parse_proc_kib(s, "Anonymous:")),
            smaps_private_dirty_kib: smaps
                .as_deref()
                .and_then(|s| parse_proc_kib(s, "Private_Dirty:")),
        })
    }

    /// Capture current process memory counters on Linux; returns `None` on non-Linux hosts.
    #[cfg(not(target_os = "linux"))]
    pub fn capture() -> Option<Self> {
        None
    }
}

/// Structural heap memory attribution across live ingest data structures at a checkpoint.
///
/// Exact backing-buffer capacities (`Vec::capacity() * size_of::<T>()`) are reported for all
/// `Vec`s and string buffers. Container node overhead for `std::collections::BTreeMap` and
/// `std::collections::HashMap` is estimated from `len()` / `capacity()` using documented formulas:
///
/// - **`BTreeMap<K, V>`** (`dir_btree_est_bytes` and the map portion of `index_xattrs_bytes`):
///   Rust's `BTreeMap` uses `B = 6` (`CAPACITY = 11` entries per node). An empty map allocates `0`
///   bytes. Each leaf node occupies `16 + 11 * (size_of::<K>() + size_of::<V>())` bytes (16-byte
///   header for `parent`, `parent_idx`, `len`, and padding); each internal node adds `12 *
///   size_of::<usize>()` bytes of child pointers. For `len <= 11`, there is `1` leaf and `0`
///   internal nodes; for `len > 11`, we estimate `leaves = len.div_ceil(8)` (average fill of 8,
///   the midpoint of `[5, 11]`) and `internals = (leaves - 1).div_ceil(8)`.
/// - **`HashMap<K, V>`** (`dfs_node_to_ino_bytes`, `small_dedupe_bytes`,
///   `small_blob_dedupe_bytes`, `split_blob_dedupe_bytes`, `index_string_intern_bytes`,
///   `index_ref_map_bytes`): hashbrown backs `capacity()` with `buckets =
///   (capacity * 8).div_ceil(7).next_power_of_two().max(4)` slots (0 when `capacity == 0`), each
///   holding `(K, V)` plus 1 control byte, plus 16 trailing SIMD group control bytes:
///   `buckets * (size_of::<(K, V)>() + 1) + 16`.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct IngestMemoryBreakdown {
    pub nodes_vec_bytes: u64,
    pub nodes_len: u64,
    pub nodes_cap: u64,
    pub dir_count: u64,
    pub dirent_count: u64,
    pub dir_name_heap_bytes: u64,
    pub dir_btree_est_bytes: u64,
    pub in_memory_files: u64,
    pub in_memory_payload_bytes: u64,
    pub in_memory_arc_overhead_bytes: u64,
    pub spooled_files: u64,
    /// Logical bytes written to the anonymous on-disk spool (not process heap RAM; excluded from
    /// [`Self::total_accounted_bytes`]).
    pub spooled_logical_bytes: u64,
    pub stored_files: u64,
    pub stored_slices_bytes: u64,
    pub symlink_bytes: u64,
    pub xattr_bytes: u64,
    pub spool_buf_bytes: u64,
    pub dfs_node_to_ino_bytes: u64,
    pub dfs_ordered_nodes_bytes: u64,
    pub dfs_nlinks_bytes: u64,
    pub small_dedupe_entries: u64,
    pub small_dedupe_bytes: u64,
    pub small_file_runs_bytes: u64,
    pub packed_runs_outer_bytes: u64,
    pub packed_runs_inner_bytes: u64,
    pub packed_runs_count: u64,
    pub file_extents_outer_bytes: u64,
    pub file_extents_inner_bytes: u64,
    pub file_extents_count: u64,
    pub small_blob_dedupe_bytes: u64,
    pub split_blob_dedupe_bytes: u64,
    pub index_inodes_bytes: u64,
    pub index_dirents_bytes: u64,
    pub index_extents_bytes: u64,
    pub index_string_pool_bytes: u64,
    pub index_string_intern_bytes: u64,
    pub index_refs_bytes: u64,
    pub index_ref_map_bytes: u64,
    pub index_xattrs_bytes: u64,
    pub envelope_bytes: u64,
}

impl IngestMemoryBreakdown {
    /// Sum of all live heap byte fields in this breakdown (excluding count fields and on-disk
    /// `spooled_logical_bytes`).
    pub fn total_accounted_bytes(&self) -> u64 {
        self.nodes_vec_bytes
            + self.dir_name_heap_bytes
            + self.dir_btree_est_bytes
            + self.in_memory_payload_bytes
            + self.in_memory_arc_overhead_bytes
            + self.stored_slices_bytes
            + self.symlink_bytes
            + self.xattr_bytes
            + self.spool_buf_bytes
            + self.dfs_node_to_ino_bytes
            + self.dfs_ordered_nodes_bytes
            + self.dfs_nlinks_bytes
            + self.small_dedupe_bytes
            + self.small_file_runs_bytes
            + self.packed_runs_outer_bytes
            + self.packed_runs_inner_bytes
            + self.file_extents_outer_bytes
            + self.file_extents_inner_bytes
            + self.small_blob_dedupe_bytes
            + self.split_blob_dedupe_bytes
            + self.index_inodes_bytes
            + self.index_dirents_bytes
            + self.index_extents_bytes
            + self.index_string_pool_bytes
            + self.index_string_intern_bytes
            + self.index_refs_bytes
            + self.index_ref_map_bytes
            + self.index_xattrs_bytes
            + self.envelope_bytes
    }

    pub(super) fn fill_dfs(
        &mut self,
        node_to_ino: &HashMap<usize, ImageInodeId>,
        ordered_nodes_cap: usize,
        nlinks_cap: usize,
    ) {
        self.dfs_node_to_ino_bytes =
            estimate_hashmap_bytes::<usize, ImageInodeId>(node_to_ino.capacity());
        self.dfs_ordered_nodes_bytes = (ordered_nodes_cap * std::mem::size_of::<usize>()) as u64;
        self.dfs_nlinks_bytes = (nlinks_cap * std::mem::size_of::<u32>()) as u64;
    }

    pub(super) fn fill_pack(
        &mut self,
        small_run_by_ino_cap: usize,
        packed_runs: &PackedRuns,
        split_extents: &HashMap<usize, Vec<BlobSlice>>,
    ) {
        self.small_file_runs_bytes = (small_run_by_ino_cap * std::mem::size_of::<u32>()) as u64;
        self.packed_runs_outer_bytes = packed_runs.heap_bytes() as u64;
        self.packed_runs_inner_bytes = 0;
        self.packed_runs_count = packed_runs.len() as u64;
        self.file_extents_outer_bytes =
            estimate_hashmap_bytes::<usize, Vec<BlobSlice>>(split_extents.capacity());
        self.file_extents_inner_bytes = split_extents
            .values()
            .map(|v| (v.capacity() * std::mem::size_of::<BlobSlice>()) as u64)
            .sum();
        self.file_extents_count = split_extents.values().map(|v| v.len() as u64).sum();
    }

    pub(super) fn fill_index(
        &mut self,
        index: &ImageIndex,
        string_intern: Option<&HashMap<&[u8], u32>>,
        ref_map: Option<&HashMap<BlobId, u32>>,
    ) {
        self.index_inodes_bytes =
            (index.inodes.capacity() * std::mem::size_of::<ImageInode>()) as u64;
        self.index_dirents_bytes =
            (index.dirents.capacity() * std::mem::size_of::<ImageDirent>()) as u64;
        self.index_extents_bytes =
            (index.extents.capacity() * std::mem::size_of::<ImageExtent>()) as u64;
        self.index_string_pool_bytes = index.string_pool.capacity() as u64;
        self.index_string_intern_bytes =
            string_intern.map_or(0, |m| estimate_hashmap_bytes::<&[u8], u32>(m.capacity()));
        self.index_refs_bytes = (index.refs.capacity() * std::mem::size_of::<BlobId>()) as u64;
        self.index_ref_map_bytes =
            ref_map.map_or(0, |m| estimate_hashmap_bytes::<BlobId, u32>(m.capacity()));
        let xattr_entries_bytes: u64 = index
            .xattrs
            .values()
            .map(|list| {
                (list.capacity() * std::mem::size_of::<ImageXattr>()) as u64
                    + list
                        .iter()
                        .map(|x| (x.name.capacity() + x.value.capacity()) as u64)
                        .sum::<u64>()
            })
            .sum();
        self.index_xattrs_bytes =
            estimate_btree_bytes::<ImageInodeId, Vec<ImageXattr>>(index.xattrs.len())
                + xattr_entries_bytes;
    }
}

/// Conservative heap byte estimate for a `std::collections::BTreeMap<K, V>` (`B = 6`, `CAPACITY = 11`).
pub(super) fn estimate_btree_bytes<K, V>(len: usize) -> u64 {
    if len == 0 {
        return 0;
    }
    let leaf_node_bytes = (16 + 11 * (std::mem::size_of::<K>() + std::mem::size_of::<V>())) as u64;
    let internal_node_bytes = leaf_node_bytes + (12 * std::mem::size_of::<usize>()) as u64;
    let leaves = if len <= 11 { 1 } else { len.div_ceil(8) as u64 };
    let internals = if leaves <= 1 {
        0
    } else {
        (leaves - 1).div_ceil(8)
    };
    leaves * leaf_node_bytes + internals * internal_node_bytes
}

/// Heap byte estimate for a hashbrown-backed `std::collections::HashMap<K, V>` of `cap` capacity.
pub(super) fn estimate_hashmap_bytes<K, V>(cap: usize) -> u64 {
    if cap == 0 {
        return 0;
    }
    let buckets = (cap * 8).div_ceil(7).next_power_of_two().max(4);
    (buckets * (std::mem::size_of::<(K, V)>() + 1) + 16) as u64
}

/// Memory snapshot captured at a named phase of [`ingest_rootfs_tar_profiled`].
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct IngestPhaseSample {
    pub phase: &'static str,
    pub elapsed_ms: f64,
    pub proc_mem: Option<ProcMemSnapshot>,
    pub breakdown: IngestMemoryBreakdown,
}

/// Full phase-by-phase memory profile returned by [`ingest_rootfs_tar_profiled`].
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct IngestMemoryProfile {
    pub phases: Vec<IngestPhaseSample>,
    pub size_of_node: usize,
    pub size_of_dir_slot: usize,
    pub size_of_file_content: usize,
    pub size_of_blob_slice: usize,
    pub size_of_resolved_extent: usize,
    pub size_of_image_inode: usize,
    pub size_of_image_dirent: usize,
    pub size_of_image_extent: usize,
}

impl IngestMemoryProfile {
    /// Construct a profile carrying the compile-time struct sizes of this build.
    pub fn new(phases: Vec<IngestPhaseSample>) -> Self {
        Self {
            phases,
            size_of_node: std::mem::size_of::<Node>(),
            size_of_dir_slot: std::mem::size_of::<DirSlot>(),
            size_of_file_content: std::mem::size_of::<FileContent>(),
            size_of_blob_slice: std::mem::size_of::<BlobSlice>(),
            size_of_resolved_extent: std::mem::size_of::<ResolvedExtent>(),
            size_of_image_inode: std::mem::size_of::<ImageInode>(),
            size_of_image_dirent: std::mem::size_of::<ImageDirent>(),
            size_of_image_extent: std::mem::size_of::<ImageExtent>(),
        }
    }
}
