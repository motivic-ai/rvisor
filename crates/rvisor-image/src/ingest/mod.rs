//! Image ingestors converting `docker save` tarballs, OCI image layouts (tarballs or
//! directories), host directories, and single binaries into content-addressed `RVIM`
//! [`ImageIndex`] blobs plus deduplicated data blobs in a [`BlobStore`].

mod budget;
mod dedup;
mod host_dir;
mod oci;
mod pack;
mod profile;
mod tar;
#[cfg(test)]
mod tests;
mod tree;

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use flate2::read::GzDecoder;
use rvisor_blob::{BlobError, BlobId, BlobStore, DEFAULT_BLOB_CAP, DEFAULT_LEAF_SIZE};

use crate::dockerfile::DockerIgnore;
use crate::error::ImageError;
use crate::format::{ImageConfig, InodeKind};
use crate::json::JsonValue;
use crate::registry::TargetPlatform;

pub(crate) use budget::{IngestBudget, StoreRef, count_entry};
pub(crate) use dedup::{FileContent, Node, NodeBody, ROOT_NODE_IDX};
pub(crate) use host_dir::{os_str_to_bytes, read_host_dir_sorted, read_host_file_content};
pub(crate) use oci::parse_image_config_json;
pub use profile::{IngestMemoryBreakdown, IngestMemoryProfile, IngestPhaseSample, ProcMemSnapshot};
pub(crate) use tar::{
    LayerDelta, LayerExtractLimits, check_image_path, check_symlink_target, extract_layer_delta,
    normalize_path_components, parse_pax_timestamp_strict, read_full_chunk,
};
pub(crate) use tree::TreeState;

use budget::LimitedReader;
#[cfg(not(unix))]
use host_dir::{apply_host_meta, walk_host_dir};
#[cfg(unix)]
use host_dir::{apply_host_stat, open_host_root_dir, stat_dev_ino, walk_host_dir_fd};
use oci::{
    ArchiveSource, DirSource, StagedArchive, ingest_oci_source, open_bounded_layer_file,
    select_docker_manifest_entry,
};

/// Default file-size threshold below which regular files are packed via [`ExtentPacker`] when
/// [`IngestOptions::pack_small_files`] is enabled (`64 KiB`, matching [`DEFAULT_LEAF_SIZE`]).
///
/// Files larger than this threshold (or `>= blob_cap`) are split deterministically via
/// [`split_fixed`] so large shared binaries and libraries deduplicate across distinct images
/// even when small configuration files differ.
pub const DEFAULT_SMALL_FILE_THRESHOLD: usize = DEFAULT_LEAF_SIZE as usize;

/// Tar and host files advertised above 64 MiB have always used fixed splitting, including
/// when a caller configures a larger packing limit. Preserve their on-disk representation.
pub(super) const STREAM_SPILL_THRESHOLD: u64 = 64 * 1024 * 1024;

/// Maximum depth when resolving nested OCI image indexes.
pub(super) const MAX_OCI_INDEX_DEPTH: usize = 4;

/// Maximum symlink / hardlink alias hops in a staged outer archive.
pub(super) const MAX_ARCHIVE_ALIAS_HOPS: usize = 16;

/// Largest `manifest.json`, `oci-layout`, `index.json`, manifest or config file read whole into
/// memory (16 MiB, the registry pull's manifest and config bound).
pub(super) const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;

/// Default [`IngestOptions::max_archive_bytes`] (4 GiB).
pub const DEFAULT_MAX_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Default [`IngestOptions::max_layer_uncompressed_bytes`] (2 GiB), also the registry pull's
/// [`PullOptions::max_layer_uncompressed_bytes`](crate::PullOptions::max_layer_uncompressed_bytes).
pub const DEFAULT_MAX_LAYER_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Default [`IngestOptions::max_layer_entries`] (200,000), also the registry pull's
/// [`PullOptions::max_layer_entries`](crate::PullOptions::max_layer_entries).
pub const DEFAULT_MAX_LAYER_ENTRIES: u64 = 200_000;

/// Default [`IngestOptions::max_total_uncompressed_bytes`] (8 GiB).
pub const DEFAULT_MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Default [`IngestOptions::max_total_inodes`] (500,000).
pub const DEFAULT_MAX_TOTAL_INODES: u32 = 500_000;

/// Configuration options controlling image ingestion.
///
/// The `max_*` fields are budgets every ingestor enforces while it streams its input, before it
/// has buffered or decompressed more than the budget allows; going over one fails the ingest
/// with [`ImageError::InvalidArchive`] naming the budget. A registry pull applies them too,
/// alongside the per-layer limits of [`PullOptions`](crate::PullOptions) (the smaller wins).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngestOptions {
    /// Maximum data blob size in bytes (defaults to [`DEFAULT_BLOB_CAP`], 8 MiB).
    pub blob_cap: usize,
    /// When `true` (default), regular files up to [`Self::small_file_threshold`] (and smaller
    /// than `blob_cap`) are deduplicated by content and packed into cap-sized data blobs via
    /// [`ExtentPacker`]. When `false`, every non-empty file is stored independently via
    /// [`split_fixed`].
    pub pack_small_files: bool,
    /// Maximum regular file size (bytes) eligible for small-file packing when
    /// [`Self::pack_small_files`] is `true` (defaults to [`DEFAULT_SMALL_FILE_THRESHOLD`]).
    pub small_file_threshold: usize,
    /// Bytes of packable file content to keep in memory per ingest (default 256 MiB).
    pub small_file_memory_budget: usize,
    /// Directory for the anonymous overflow file (defaults to the system temporary directory).
    pub spool_dir: PathBuf,
    /// Optional repository tag selector for multi-image `docker save` archives (`RepoTags`) or
    /// OCI `index.json` (`org.opencontainers.image.ref.name`). When `None`, selects the first
    /// image entry.
    pub repo_tag: Option<String>,
    /// Platform to pick from a multi-platform OCI layout (defaults to the host's). A registry
    /// pull picks by [`PullOptions::platform`](crate::PullOptions::platform) instead.
    pub platform: TargetPlatform,
    /// Most bytes read from one archive file: an outer `docker save` or OCI layout tarball (both
    /// as stored and, when gzip-compressed, decompressed), a root filesystem tarball, or one
    /// layer blob of an image (also checked against the file's length before it is opened).
    pub max_archive_bytes: u64,
    /// Most decompressed tar bytes one layer may hold (a host directory is one layer).
    pub max_layer_uncompressed_bytes: u64,
    /// Most tar entries one layer may hold, or entries one outer archive or host directory tree
    /// may list.
    pub max_layer_entries: u64,
    /// Most decompressed tar bytes all the layers of one image may hold together (for a host
    /// directory, the bytes of all its files).
    pub max_total_uncompressed_bytes: u64,
    /// Most inodes the image's tree may hold at any point while its layers are applied, root
    /// included, and most names (directory entries) it may hold, so neither hardlinks nor files a
    /// later layer deletes can grow it past this budget. At least `1`.
    pub max_total_inodes: u32,
    /// Optional `(dev, ino)` directory identities (such as a local blob store's write
    /// directories) that [`ingest_dir`] refuses to descend into, even if reached via a symlink
    /// or move during the walk.
    pub excluded_dir_ids: BTreeSet<(u64, u64)>,
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            blob_cap: DEFAULT_BLOB_CAP,
            pack_small_files: true,
            small_file_threshold: DEFAULT_SMALL_FILE_THRESHOLD,
            small_file_memory_budget: 256 * 1024 * 1024,
            spool_dir: std::env::temp_dir(),
            repo_tag: None,
            platform: TargetPlatform::host_linux(),
            max_archive_bytes: DEFAULT_MAX_ARCHIVE_BYTES,
            max_layer_uncompressed_bytes: DEFAULT_MAX_LAYER_UNCOMPRESSED_BYTES,
            max_layer_entries: DEFAULT_MAX_LAYER_ENTRIES,
            max_total_uncompressed_bytes: DEFAULT_MAX_TOTAL_UNCOMPRESSED_BYTES,
            max_total_inodes: DEFAULT_MAX_TOTAL_INODES,
            excluded_dir_ids: BTreeSet::new(),
        }
    }
}

impl IngestOptions {
    /// Override `blob_cap`.
    pub const fn with_blob_cap(mut self, blob_cap: usize) -> Self {
        self.blob_cap = blob_cap;
        self
    }

    /// Enable or disable small-file packing.
    pub const fn with_pack_small_files(mut self, pack_small_files: bool) -> Self {
        self.pack_small_files = pack_small_files;
        self
    }

    /// Override the small-file packing size threshold.
    pub const fn with_small_file_threshold(mut self, small_file_threshold: usize) -> Self {
        self.small_file_threshold = small_file_threshold;
        self
    }

    /// Override the memory available for retaining packable file contents.
    pub const fn with_small_file_memory_budget(mut self, bytes: usize) -> Self {
        self.small_file_memory_budget = bytes;
        self
    }

    /// Select the directory for spooling packable file contents past the memory budget.
    pub fn with_spool_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.spool_dir = dir.into();
        self
    }

    pub(crate) fn pack_limit(&self) -> usize {
        if self.pack_small_files {
            self.small_file_threshold
                .min(self.blob_cap.saturating_sub(1))
        } else {
            0
        }
    }

    /// Select a specific image by repository tag or OCI reference name.
    pub fn with_repo_tag(mut self, repo_tag: impl Into<String>) -> Self {
        self.repo_tag = Some(repo_tag.into());
        self
    }

    /// Select the platform taken from a multi-platform OCI layout.
    pub fn with_platform(mut self, platform: TargetPlatform) -> Self {
        self.platform = platform;
        self
    }

    /// Override [`Self::max_archive_bytes`].
    pub const fn with_max_archive_bytes(mut self, bytes: u64) -> Self {
        self.max_archive_bytes = bytes;
        self
    }

    /// Override [`Self::max_layer_uncompressed_bytes`].
    pub const fn with_max_layer_uncompressed_bytes(mut self, bytes: u64) -> Self {
        self.max_layer_uncompressed_bytes = bytes;
        self
    }

    /// Override [`Self::max_layer_entries`].
    pub const fn with_max_layer_entries(mut self, entries: u64) -> Self {
        self.max_layer_entries = entries;
        self
    }

    /// Override [`Self::max_total_uncompressed_bytes`].
    pub const fn with_max_total_uncompressed_bytes(mut self, bytes: u64) -> Self {
        self.max_total_uncompressed_bytes = bytes;
        self
    }

    /// Override [`Self::max_total_inodes`].
    pub const fn with_max_total_inodes(mut self, inodes: u32) -> Self {
        self.max_total_inodes = inodes;
        self
    }

    /// Add `(dev, ino)` directory identities that [`ingest_dir`] must never descend into.
    pub fn with_excluded_dir_ids(mut self, ids: impl IntoIterator<Item = (u64, u64)>) -> Self {
        self.excluded_dir_ids.extend(ids);
        self
    }

    pub(crate) fn validate(&self) -> Result<(), ImageError> {
        if self.blob_cap == 0 || self.blob_cap > u32::MAX as usize {
            return Err(ImageError::Blob(BlobError::InvalidBlobCap(self.blob_cap)));
        }
        let budgets = [
            ("max_archive_bytes", self.max_archive_bytes),
            (
                "max_layer_uncompressed_bytes",
                self.max_layer_uncompressed_bytes,
            ),
            ("max_layer_entries", self.max_layer_entries),
            (
                "max_total_uncompressed_bytes",
                self.max_total_uncompressed_bytes,
            ),
            ("max_total_inodes", u64::from(self.max_total_inodes)),
        ];
        if let Some((name, _)) = budgets.iter().find(|(_, value)| *value == 0) {
            return Err(ImageError::InvalidArchive(format!(
                "ingest budget {name} must be at least 1"
            )));
        }
        Ok(())
    }
}

/// Summary statistics returned from image ingestion.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct IngestStats {
    /// Total number of inodes in the resulting image (including root directory).
    pub inode_count: u32,
    /// Number of regular file inodes in the resulting image.
    pub file_count: u32,
    /// Sum of logical file sizes (bytes) across all regular file inodes.
    pub logical_bytes: u64,
    /// Sum of raw bytes across unique data blobs referenced by the image.
    pub unique_blob_bytes: u64,
    /// Number of unique data blobs referenced in the image's `IndexEnvelope.refs`.
    pub blob_count: u32,
    /// Number of filesystem layers applied.
    pub layers_applied: u32,
}

/// Result of ingesting an image into a [`BlobStore`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IngestResult {
    /// Content-addressed [`BlobId`] of the stored `IndexKind::ImageIndex` blob.
    pub image_id: BlobId,
    /// Summary ingestion statistics.
    pub stats: IngestStats,
}

/// Ingest a `docker save` archive (raw `.tar` or gzip-compressed `.tar.gz`) into `store`.
///
/// Reads `manifest.json`, selects the requested `opts.repo_tag` (or the first image entry),
/// extracts optional image runtime config JSON, and applies all `Layers` in exact order
/// (auto-detecting raw `.tar` vs gzip `.tar.gz` layers by magic bytes `0x1f 0x8b`).
pub fn ingest_docker_save<S: BlobStore + ?Sized>(
    store: &S,
    tar_reader: impl Read,
    opts: &IngestOptions,
) -> Result<IngestResult, ImageError> {
    opts.validate()?;
    let budget = IngestBudget::new(opts);
    let staged = StagedArchive::from_tar(tar_reader, opts, &budget)?;

    let manifest_bytes = staged.read_metadata_bytes(
        "manifest.json",
        MAX_METADATA_BYTES.min(opts.max_archive_bytes),
        "docker save archive missing manifest.json",
    )?;
    let manifest_json = JsonValue::parse_bytes(&manifest_bytes)?;
    let entries = manifest_json.as_array().ok_or_else(|| {
        ImageError::InvalidArchive("docker save manifest.json must be a JSON array".into())
    })?;
    if entries.is_empty() {
        return Err(ImageError::InvalidArchive(
            "docker save manifest.json contains no image entries".into(),
        ));
    }

    let selected = select_docker_manifest_entry(entries, opts.repo_tag.as_deref())?;

    let config = match selected.get("Config") {
        Some(v) if !v.is_null() => {
            let cfg_path = v.as_str().ok_or_else(|| {
                ImageError::InvalidArchive("manifest.json Config field must be a string".into())
            })?;
            if cfg_path.is_empty() {
                ImageConfig::default()
            } else {
                let cfg_bytes = staged.read_metadata_bytes(
                    cfg_path,
                    MAX_METADATA_BYTES.min(opts.max_archive_bytes),
                    &format!("docker save archive missing config file {cfg_path:?}"),
                )?;
                parse_image_config_json(&cfg_bytes)?
            }
        }
        _ => ImageConfig::default(),
    };

    let layers = selected.get_array("Layers").ok_or_else(|| {
        ImageError::InvalidArchive("manifest.json entry missing Layers array".into())
    })?;

    let mut tree = TreeState::new(opts.max_total_inodes);
    let mut layers_applied = 0u32;

    for (idx, layer_val) in layers.iter().enumerate() {
        let layer_path = layer_val.as_str().ok_or_else(|| {
            ImageError::InvalidArchive(format!("manifest.json Layers[{idx}] is not a string"))
        })?;
        let layer_file = staged.open_file(layer_path).map_err(|_| {
            ImageError::InvalidArchive(format!("docker save archive missing layer {layer_path:?}"))
        })?;
        let bounded = open_bounded_layer_file(layer_file, "docker save layer", opts, &budget)?;
        layers_applied += 1;
        tree.apply_tar_layer(store, bounded, layers_applied, opts, &budget)?;
    }

    tree.finalize(store, config, layers_applied, opts)
}

/// The kind of archive `head` (the start of a file) holds, if it is one `ADD` would unpack:
/// a tar, a gzip-compressed tar, or a bzip2 / xz / zstd stream.
pub(crate) fn sniff_archive(head: &[u8]) -> Option<&'static str> {
    let is_tar = |b: &[u8]| b.get(257..262) == Some(b"ustar".as_slice());
    if head.starts_with(&[0x1f, 0x8b]) {
        let mut block = [0u8; 512];
        let tar = GzDecoder::new(head).read_exact(&mut block).is_ok() && is_tar(&block);
        return tar.then_some("gzip-compressed tar");
    }
    if is_tar(head) {
        return Some("tar");
    }
    let compressed: [(&[u8], &str); 3] = [
        (b"BZh", "bzip2"),
        (&[0xfd, b'7', b'z', b'X', b'Z', 0], "xz"),
        (&[0x28, 0xb5, 0x2f, 0xfd], "zstd"),
    ];
    compressed
        .iter()
        .find(|(magic, _)| head.starts_with(magic))
        .map(|(_, name)| *name)
}

/// Ingest an OCI Image Layout tarball (raw `.tar` or gzip-compressed `.tar.gz`) into `store`.
pub fn ingest_oci_tar<S: BlobStore + ?Sized>(
    store: &S,
    tar_reader: impl Read,
    opts: &IngestOptions,
) -> Result<IngestResult, ImageError> {
    opts.validate()?;
    let budget = IngestBudget::new(opts);
    let staged = StagedArchive::from_tar(tar_reader, opts, &budget)?;
    ingest_oci_source(store, &staged, opts, &budget)
}

/// Ingest an unpacked OCI Image Layout directory (`oci-layout`, `index.json`, `blobs/...`)
/// into `store`.
pub fn ingest_oci_dir<S: BlobStore + ?Sized>(
    store: &S,
    dir: &Path,
    opts: &IngestOptions,
) -> Result<IngestResult, ImageError> {
    opts.validate()?;
    let meta = fs::metadata(dir).map_err(|err| {
        ImageError::InvalidArchive(format!(
            "cannot access OCI directory {}: {err}",
            dir.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(ImageError::InvalidArchive(format!(
            "OCI layout path {} is not a directory",
            dir.display()
        )));
    }
    let budget = IngestBudget::new(opts);
    let source = DirSource {
        root: dir.to_path_buf(),
    };
    ingest_oci_source(store, &source, opts, &budget)
}

/// Ingest one root filesystem tarball (raw `.tar` or gzip-compressed) as a single-layer image
/// into `store`, keeping the owners, modes and device nodes the archive records. Names of the
/// form `.wh.<name>` are read as whiteouts, as in an image layer.
pub fn ingest_rootfs_tar<S: BlobStore + ?Sized>(
    store: &S,
    tar_reader: impl Read,
    config: ImageConfig,
    opts: &IngestOptions,
) -> Result<IngestResult, ImageError> {
    opts.validate()?;
    let budget = IngestBudget::new(opts);
    let bounded = LimitedReader::archive(tar_reader, "rootfs archive", opts, &budget);
    let mut tree = TreeState::new(opts.max_total_inodes);
    tree.apply_tar_layer(store, bounded, 1, opts, &budget)?;
    tree.finalize(store, config, 1, opts)
}

/// Profiled variant of [`ingest_rootfs_tar`] reading from `tar_path` and recording structural
/// memory attribution and `/proc/self/{status,smaps_rollup}` snapshots at each ingest phase.
///
/// Shares the exact same `TreeState`, `apply_tar_layer`, and `finalize_with_profile` code path as
/// [`ingest_rootfs_tar`] and produces byte-identical images and statistics.
#[doc(hidden)]
pub fn ingest_rootfs_tar_profiled<S: BlobStore + ?Sized>(
    store: &S,
    tar_path: &Path,
    config: ImageConfig,
    opts: &IngestOptions,
) -> Result<(IngestResult, IngestMemoryProfile), ImageError> {
    opts.validate()?;
    let started = Instant::now();
    let mut phases = Vec::with_capacity(6);
    phases.push(IngestPhaseSample {
        phase: "before_walk",
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        proc_mem: ProcMemSnapshot::capture(),
        breakdown: IngestMemoryBreakdown::default(),
    });

    let budget = IngestBudget::new(opts);
    let file = File::open(tar_path)?;
    let reader = io::BufReader::with_capacity(1024 * 1024, file);
    let bounded = LimitedReader::archive(reader, "rootfs archive", opts, &budget);
    let mut tree = TreeState::new(opts.max_total_inodes);
    tree.apply_tar_layer(store, bounded, 1, opts, &budget)?;

    phases.push(IngestPhaseSample {
        phase: "after_walk",
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        proc_mem: ProcMemSnapshot::capture(),
        breakdown: tree.memory_breakdown(),
    });

    let result =
        tree.finalize_with_profile(store, config, 1, opts, Some((&mut phases, started)))?;
    Ok((result, IngestMemoryProfile::new(phases)))
}

/// Ingest a local host directory tree as a single-layer image into `store`.
/// The caller must place a filesystem-backed store and its write directories outside `root`.
/// If content spills to disk, the spool directory must also resolve outside `root`.
pub fn ingest_dir<S: BlobStore + ?Sized>(
    store: &S,
    root: &Path,
    config: ImageConfig,
    opts: &IngestOptions,
) -> Result<IngestResult, ImageError> {
    let (res, _) = ingest_dir_filtered(store, root, config, None, false, opts)?;
    Ok(res)
}

/// Ingest a local host directory tree applying optional `.dockerignore` rules, returning
/// `(IngestResult, ignored_entries)`. When `normalize_owner` is `true`, host `uid`/`gid` are
/// normalized to `0:0` so build contexts and step cache keys stay deterministic across hosts.
/// The caller must place a filesystem-backed store and its write directories outside `root`.
/// If content spills to disk, the spool directory must also resolve outside `root`.
pub(crate) fn ingest_dir_filtered<S: BlobStore + ?Sized>(
    store: &S,
    root: &Path,
    config: ImageConfig,
    ignore: Option<&DockerIgnore>,
    normalize_owner: bool,
    opts: &IngestOptions,
) -> Result<(IngestResult, u64), ImageError> {
    opts.validate()?;
    let store_ref = StoreRef(store);
    let budget = IngestBudget::new(opts);
    let mut hardlinks: HashMap<(u64, u64), usize> = HashMap::new();
    let mut ignored_entries = 0u64;

    #[cfg(unix)]
    let tree = {
        let (root_fd, root_stat) = open_host_root_dir(root)?;
        let root_dev_ino = stat_dev_ino(&root_stat);
        let mut tree = TreeState::for_directory_id(
            opts.max_total_inodes,
            root_dev_ino,
            opts.excluded_dir_ids.iter().copied(),
        );
        apply_host_stat(&mut tree.nodes[ROOT_NODE_IDX], &root_stat);
        if normalize_owner {
            tree.nodes[ROOT_NODE_IDX].uid = 0;
            tree.nodes[ROOT_NODE_IDX].gid = 0;
        }
        walk_host_dir_fd(
            &store_ref,
            root_fd,
            root_dev_ino,
            &mut tree,
            &mut hardlinks,
            ignore,
            normalize_owner,
            &mut ignored_entries,
            opts,
            &budget,
        )?;
        tree
    };

    #[cfg(not(unix))]
    let tree = {
        let root_meta = fs::symlink_metadata(root)?;
        if !root_meta.is_dir() {
            return Err(ImageError::InvalidPath(format!(
                "ingest_dir path {} is not a directory",
                root.display()
            )));
        }
        let mut tree = TreeState::for_directory(opts.max_total_inodes, root)?;
        apply_host_meta(&mut tree.nodes[ROOT_NODE_IDX], &root_meta);
        if normalize_owner {
            tree.nodes[ROOT_NODE_IDX].uid = 0;
            tree.nodes[ROOT_NODE_IDX].gid = 0;
        }
        walk_host_dir(
            &store_ref,
            root,
            &mut tree,
            &mut hardlinks,
            ignore,
            normalize_owner,
            &mut ignored_entries,
            opts,
            &budget,
        )?;
        tree
    };

    let res = tree.finalize(&store_ref, config, 1, opts)?;
    Ok((res, ignored_entries))
}

/// Build a minimal rootfs image containing a single executable binary at `bin_path_in_guest`
/// (creating any intermediate directories with mode `0o755`, binary mode `0o755`).
pub fn ingest_single_binary<S: BlobStore + ?Sized>(
    store: &S,
    bin_path_in_guest: &str,
    bytes: &[u8],
    config: ImageConfig,
    opts: &IngestOptions,
) -> Result<IngestResult, ImageError> {
    opts.validate()?;
    let len = bytes.len() as u64;
    if len > opts.max_layer_uncompressed_bytes {
        return Err(ImageError::InvalidArchive(format!(
            "single binary ({len} bytes) is larger than the max_layer_uncompressed_bytes budget of {} bytes",
            opts.max_layer_uncompressed_bytes
        )));
    }
    let budget = IngestBudget::new(opts);
    budget.charge(len)?;
    let components = normalize_path_components(bin_path_in_guest.as_bytes())?;
    let Some((file_name, parent_components)) = components.split_last() else {
        return Err(ImageError::InvalidPath(
            "bin_path_in_guest must name a file, not root".into(),
        ));
    };

    let mut tree = TreeState::new(opts.max_total_inodes);
    let parent_id = tree.ensure_parent_dir(parent_components, 1)?;
    let content = tree.file_from_bytes(store, bytes, opts)?;
    let node_id = tree.alloc_node(Node {
        kind: InodeKind::Regular,
        mode: 0o755,
        uid: 0,
        gid: 0,
        mtime_sec: 0,
        mtime_nsec: 0,
        rdev_major: 0,
        rdev_minor: 0,
        body: NodeBody::Regular(content),
        xattrs: Vec::new(),
    })?;
    tree.insert_entry(parent_id, file_name.clone(), node_id, 1)?;

    tree.finalize(store, config, 1, opts)
}
