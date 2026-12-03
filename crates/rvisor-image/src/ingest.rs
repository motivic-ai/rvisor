//! Image ingestors converting `docker save` tarballs, OCI image layouts (tarballs or
//! directories), host directories, and single binaries into content-addressed `RVIM`
//! [`ImageIndex`] blobs plus deduplicated data blobs in a [`BlobStore`].

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use flate2::read::GzDecoder;
use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobSlice, BlobStore, DEFAULT_BLOB_CAP,
    DEFAULT_LEAF_SIZE, ExtentPacker, PackedRuns, split_fixed,
};
use sha2::{Digest as _, Sha256};
use tar::{Archive, EntryType};

use crate::dockerfile::DockerIgnore;
use crate::error::ImageError;
use crate::format::{
    ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageXattr,
    InodeKind, MAX_NAME_LEN, MAX_PATH_LEN, MAX_TOTAL_XATTR_BYTES_PER_IMAGE, MAX_XATTRS_PER_INODE,
    MODE_PERM_MASK, ROOT_INODE_ID, validate_xattr_name, validate_xattr_value,
};
use crate::json::JsonValue;
use crate::reader::{MAX_SYMLINK_DEPTH, ResolvedExtent};
use crate::registry::TargetPlatform;

/// Default file-size threshold below which regular files are packed via [`ExtentPacker`] when
/// [`IngestOptions::pack_small_files`] is enabled (`64 KiB`, matching [`DEFAULT_LEAF_SIZE`]).
///
/// Files larger than this threshold (or `>= blob_cap`) are split deterministically via
/// [`split_fixed`] so large shared binaries and libraries deduplicate across distinct images
/// even when small configuration files differ.
pub const DEFAULT_SMALL_FILE_THRESHOLD: usize = DEFAULT_LEAF_SIZE as usize;

/// Tar and host files advertised above 64 MiB have always used fixed splitting, including
/// when a caller configures a larger packing limit. Preserve their on-disk representation.
const STREAM_SPILL_THRESHOLD: u64 = 64 * 1024 * 1024;

/// Maximum depth when resolving nested OCI image indexes.
const MAX_OCI_INDEX_DEPTH: usize = 4;

/// Maximum symlink / hardlink alias hops in a staged outer archive.
const MAX_ARCHIVE_ALIAS_HOPS: usize = 16;

/// Largest `manifest.json`, `oci-layout`, `index.json`, manifest or config file read whole into
/// memory (16 MiB, the registry pull's manifest and config bound).
const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;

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

// ---------------------------------------------------------------------------
// Streaming Budgets
// ---------------------------------------------------------------------------

/// The byte budgets of one ingest as its readers spend them: the decompressed bytes all the
/// layers of the image have read so far, and the first budget a [`LimitedReader`] refused. The
/// `tar` crate hands that reader's `io::Error` back as an [`ImageError::Io`], which
/// [`Self::map_err`] turns back into the budget it broke.
pub(crate) struct IngestBudget {
    max_total_bytes: u64,
    total_bytes: Cell<u64>,
    tripped: RefCell<Option<String>>,
}

impl IngestBudget {
    pub(crate) fn new(opts: &IngestOptions) -> Self {
        Self {
            max_total_bytes: opts.max_total_uncompressed_bytes,
            total_bytes: Cell::new(0),
            tripped: RefCell::new(None),
        }
    }

    fn total_message(&self) -> String {
        format!(
            "the image's layers are larger than the max_total_uncompressed_bytes budget of {} bytes",
            self.max_total_bytes
        )
    }

    /// Charge `bytes` the image took in without streaming them through a [`LimitedReader`] (a
    /// layer a registry pull had extracted before, a file handed over in memory).
    pub(crate) fn charge(&self, bytes: u64) -> Result<(), ImageError> {
        let total = self.total_bytes.get().saturating_add(bytes);
        if total > self.max_total_bytes {
            return Err(ImageError::InvalidArchive(self.total_message()));
        }
        self.total_bytes.set(total);
        Ok(())
    }

    fn trip(&self, message: String) -> io::Error {
        self.tripped
            .borrow_mut()
            .get_or_insert_with(|| message.clone());
        io::Error::new(io::ErrorKind::InvalidData, message)
    }

    /// The error to return for `err`: the budget a reader refused, if one did and `err` is the
    /// I/O error that refusal surfaced as.
    pub(crate) fn map_err(&self, err: ImageError) -> ImageError {
        match (err, self.tripped.borrow().as_ref()) {
            (ImageError::Io(_), Some(message)) => ImageError::InvalidArchive(message.clone()),
            (err, _) => err,
        }
    }

    fn map_io(&self, err: io::Error) -> ImageError {
        self.map_err(ImageError::Io(err))
    }

    fn total_bytes(&self) -> u64 {
        self.total_bytes.get()
    }
}

/// A `Read` adapter that fails as soon as its stream goes past `limit` bytes, and (when it
/// `counts_total`) past what is left of the image's [`IngestBudget`] total, so nothing behind it
/// buffers or decompresses more than the budget allows. A stream ending exactly at a budget fits.
struct LimitedReader<'a, R> {
    inner: R,
    read: u64,
    limit: u64,
    /// What the stream is and the budget `limit` comes from, for the error.
    what: &'static str,
    budget_name: &'static str,
    counts_total: bool,
    budget: &'a IngestBudget,
}

impl<'a, R: Read> LimitedReader<'a, R> {
    /// The bytes of one archive file as stored, bounded by [`IngestOptions::max_archive_bytes`].
    fn archive(
        inner: R,
        what: &'static str,
        opts: &IngestOptions,
        budget: &'a IngestBudget,
    ) -> Self {
        Self {
            inner,
            read: 0,
            limit: opts.max_archive_bytes,
            what,
            budget_name: "max_archive_bytes",
            counts_total: false,
            budget,
        }
    }

    /// The decompressed tar stream of one layer, bounded by
    /// [`IngestOptions::max_layer_uncompressed_bytes`] and the image's total.
    fn layer(inner: R, limit: u64, budget: &'a IngestBudget) -> Self {
        Self::layer_at(inner, 0, limit, "a decompressed layer", budget)
    }

    /// Like [`Self::layer`], starting with `read` bytes already consumed in the same layer.
    fn layer_at(
        inner: R,
        read: u64,
        limit: u64,
        what: &'static str,
        budget: &'a IngestBudget,
    ) -> Self {
        Self {
            inner,
            read,
            limit,
            what,
            budget_name: "max_layer_uncompressed_bytes",
            counts_total: true,
            budget,
        }
    }

    /// How many bytes `read` has consumed.
    fn bytes_read(&self) -> u64 {
        self.read
    }
}

impl<R: Read> Read for LimitedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut allowed = self.limit.saturating_sub(self.read);
        let total_left = self
            .budget
            .max_total_bytes
            .saturating_sub(self.budget.total_bytes.get());
        if self.counts_total {
            allowed = allowed.min(total_left);
        }
        if allowed == 0 {
            // At a budget: one more byte is a stream over it, none is one that fits exactly.
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            let message = if self.read >= self.limit {
                format!(
                    "{} is larger than the {} budget of {} bytes",
                    self.what, self.budget_name, self.limit
                )
            } else {
                self.budget.total_message()
            };
            return Err(self.budget.trip(message));
        }
        let want = buf
            .len()
            .min(usize::try_from(allowed).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        self.read += n as u64;
        if self.counts_total {
            self.budget
                .total_bytes
                .set(self.budget.total_bytes.get() + n as u64);
        }
        Ok(n)
    }
}

/// Count one more tar entry against `max`, refusing the one that goes over it.
pub(crate) fn count_entry(count: &mut u64, max: u64, what: &str) -> Result<(), ImageError> {
    *count += 1;
    if *count > max {
        return Err(ImageError::InvalidArchive(format!(
            "{what} has more entries than the max_layer_entries budget of {max}"
        )));
    }
    Ok(())
}

/// Sized adapter forwarding [`BlobStore`] calls to an arbitrary `S: BlobStore + ?Sized`
/// (allowing `split_fixed` and `ExtentPacker` to work over `&dyn BlobStore`).
pub(crate) struct StoreRef<'a, S: BlobStore + ?Sized>(pub &'a S);

impl<S: BlobStore + ?Sized> BlobStore for StoreRef<'_, S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.0.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.0.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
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

    fn fill_dfs(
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

    fn fill_pack(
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

    fn fill_index(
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
fn estimate_btree_bytes<K, V>(len: usize) -> u64 {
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
fn estimate_hashmap_bytes<K, V>(cap: usize) -> u64 {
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
    let root_meta = fs::symlink_metadata(root)?;
    if !root_meta.is_dir() {
        return Err(ImageError::InvalidPath(format!(
            "ingest_dir path {} is not a directory",
            root.display()
        )));
    }

    let store_ref = StoreRef(store);
    let budget = IngestBudget::new(opts);
    let mut tree = TreeState::for_directory(opts.max_total_inodes, root)?;
    apply_host_meta(&mut tree.nodes[ROOT_NODE_IDX], &root_meta);
    if normalize_owner {
        tree.nodes[ROOT_NODE_IDX].uid = 0;
        tree.nodes[ROOT_NODE_IDX].gid = 0;
    }

    let mut hardlinks: HashMap<(u64, u64), usize> = HashMap::new();
    let mut ignored_entries = 0u64;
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

// ---------------------------------------------------------------------------
// OCI Layout & Docker Manifest Helpers
// ---------------------------------------------------------------------------

fn open_bounded_layer_file<'a>(
    file: File,
    what: &'static str,
    opts: &IngestOptions,
    budget: &'a IngestBudget,
) -> Result<LimitedReader<'a, File>, ImageError> {
    if let Ok(meta) = file.metadata()
        && meta.is_file()
        && meta.len() > opts.max_archive_bytes
    {
        return Err(ImageError::InvalidArchive(format!(
            "{what} ({} bytes) is larger than the max_archive_bytes budget of {} bytes",
            meta.len(),
            opts.max_archive_bytes
        )));
    }
    Ok(LimitedReader::archive(file, what, opts, budget))
}

trait ArchiveSource {
    fn open_file(&self, rel_path: &str) -> Result<File, ImageError>;

    fn read_metadata_bytes(
        &self,
        rel_path: &str,
        limit: u64,
        missing_msg: &str,
    ) -> Result<Vec<u8>, ImageError> {
        let file = self
            .open_file(rel_path)
            .map_err(|_| ImageError::InvalidArchive(missing_msg.to_owned()))?;
        if let Ok(meta) = file.metadata()
            && meta.is_file()
            && meta.len() > limit
        {
            return Err(ImageError::InvalidArchive(format!(
                "metadata file {rel_path:?} ({} bytes) is larger than the metadata budget of {limit} bytes",
                meta.len()
            )));
        }
        let mut buf = Vec::new();
        file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
        if buf.len() as u64 > limit {
            return Err(ImageError::InvalidArchive(format!(
                "metadata file {rel_path:?} is larger than the metadata budget of {limit} bytes"
            )));
        }
        Ok(buf)
    }
}

fn ingest_oci_source<S: BlobStore + ?Sized, A: ArchiveSource>(
    store: &S,
    source: &A,
    opts: &IngestOptions,
    budget: &IngestBudget,
) -> Result<IngestResult, ImageError> {
    let meta_limit = MAX_METADATA_BYTES.min(opts.max_archive_bytes);

    // Validate `oci-layout`.
    let layout_bytes = source.read_metadata_bytes(
        "oci-layout",
        meta_limit,
        "OCI layout missing oci-layout file",
    )?;
    let layout_json = JsonValue::parse_bytes(&layout_bytes)?;
    let layout_version = layout_json.get_str("imageLayoutVersion").ok_or_else(|| {
        ImageError::InvalidArchive("oci-layout missing imageLayoutVersion string".into())
    })?;
    if layout_version != "1.0.0" {
        return Err(ImageError::InvalidArchive(format!(
            "unsupported OCI imageLayoutVersion {layout_version:?} (expected \"1.0.0\")"
        )));
    }

    // Load `index.json`.
    let index_bytes =
        source.read_metadata_bytes("index.json", meta_limit, "OCI layout missing index.json")?;
    let index_json = JsonValue::parse_bytes(&index_bytes)?;

    let manifest_json = resolve_oci_image_manifest(
        source,
        &index_json,
        opts.repo_tag.as_deref(),
        &opts.platform,
        meta_limit,
        0,
    )?;

    let config = match manifest_json.get("config") {
        Some(cfg_desc) if !cfg_desc.is_null() => {
            let digest = cfg_desc.get_str("digest").ok_or_else(|| {
                ImageError::InvalidArchive("OCI manifest config missing digest".into())
            })?;
            let blob_path = oci_digest_to_blob_path(digest)?;
            let cfg_bytes = source.read_metadata_bytes(
                &blob_path,
                meta_limit,
                &format!("OCI layout missing config blob {blob_path:?}"),
            )?;
            parse_image_config_json(&cfg_bytes)?
        }
        _ => ImageConfig::default(),
    };

    let layers = manifest_json.get_array("layers").ok_or_else(|| {
        ImageError::InvalidArchive("OCI image manifest missing layers array".into())
    })?;

    let mut tree = TreeState::new(opts.max_total_inodes);
    let mut layers_applied = 0u32;

    for (idx, layer_desc) in layers.iter().enumerate() {
        let digest = layer_desc.get_str("digest").ok_or_else(|| {
            ImageError::InvalidArchive(format!("OCI manifest layers[{idx}] missing digest"))
        })?;
        let blob_path = oci_digest_to_blob_path(digest)?;
        let layer_file = source.open_file(&blob_path).map_err(|_| {
            ImageError::InvalidArchive(format!("OCI layout missing layer blob {blob_path:?}"))
        })?;
        let bounded = open_bounded_layer_file(layer_file, "OCI layer blob", opts, budget)?;
        layers_applied += 1;
        tree.apply_tar_layer(store, bounded, layers_applied, opts, budget)?;
    }

    tree.finalize(store, config, layers_applied, opts)
}

fn resolve_oci_image_manifest<A: ArchiveSource>(
    source: &A,
    index_json: &JsonValue,
    repo_tag: Option<&str>,
    platform: &TargetPlatform,
    meta_limit: u64,
    depth: usize,
) -> Result<JsonValue, ImageError> {
    if depth > MAX_OCI_INDEX_DEPTH {
        return Err(ImageError::InvalidArchive(
            "OCI image index nesting depth exceeded".into(),
        ));
    }

    let manifests = index_json.get_array("manifests").ok_or_else(|| {
        ImageError::InvalidArchive("OCI index.json missing manifests array".into())
    })?;
    if manifests.is_empty() {
        return Err(ImageError::InvalidArchive(
            "OCI index.json contains no manifest descriptors".into(),
        ));
    }

    let selected = select_oci_descriptor(manifests, repo_tag, platform)?;
    let digest = selected.get_str("digest").ok_or_else(|| {
        ImageError::InvalidArchive("OCI manifest descriptor missing digest".into())
    })?;
    let blob_path = oci_digest_to_blob_path(digest)?;
    let blob_bytes = source.read_metadata_bytes(
        &blob_path,
        meta_limit,
        &format!("OCI layout missing manifest blob {blob_path:?}"),
    )?;
    let doc = JsonValue::parse_bytes(&blob_bytes)?;

    // Support nested OCI image indexes / Docker manifest lists.
    if doc.get_array("manifests").is_some() && doc.get_array("layers").is_none() {
        return resolve_oci_image_manifest(source, &doc, None, platform, meta_limit, depth + 1);
    }

    Ok(doc)
}

/// Pick the descriptor carrying `repo_tag` (when given) that best matches `platform`, ahead of
/// one that names no platform at all; attestations and other platforms are never picked.
fn select_oci_descriptor<'a>(
    manifests: &'a [JsonValue],
    repo_tag: Option<&str>,
    platform: &TargetPlatform,
) -> Result<&'a JsonValue, ImageError> {
    fn annotation<'a>(desc: &'a JsonValue, key: &str) -> Option<&'a str> {
        desc.get_object("annotations")?.get(key)?.as_str()
    }
    let mut tagged = false;
    let mut best: Option<(u8, &JsonValue)> = None;
    let mut available = Vec::new();
    for desc in manifests {
        if let Some(tag) = repo_tag
            && annotation(desc, "org.opencontainers.image.ref.name") != Some(tag)
            && annotation(desc, "io.containerd.image.name") != Some(tag)
        {
            continue;
        }
        tagged = true;
        if annotation(desc, "vnd.docker.reference.type") == Some("attestation-manifest") {
            continue;
        }
        let score = match desc.get("platform") {
            None => 1,
            Some(plat) => {
                let os = plat.get_str("os").unwrap_or_default();
                let arch = plat.get_str("architecture").unwrap_or_default();
                let variant = plat.get_str("variant").filter(|v| !v.is_empty());
                if os == "unknown" || arch == "unknown" {
                    continue;
                }
                available.push(match variant {
                    Some(v) => format!("{os}/{arch}/{v}"),
                    None => format!("{os}/{arch}"),
                });
                match platform.match_score(os, arch, variant) {
                    Some(score) => 1 + score,
                    None => continue,
                }
            }
        };
        if best.is_none_or(|(b, _)| score > b) {
            best = Some((score, desc));
        }
    }
    if let Some(tag) = repo_tag
        && !tagged
    {
        return Err(ImageError::TagNotFound(tag.to_owned()));
    }
    best.map(|(_, desc)| desc)
        .ok_or_else(|| ImageError::PlatformNotFound {
            platform: platform.to_string(),
            available,
        })
}

fn select_docker_manifest_entry<'a>(
    entries: &'a [JsonValue],
    repo_tag: Option<&str>,
) -> Result<&'a JsonValue, ImageError> {
    let Some(tag) = repo_tag else {
        return Ok(&entries[0]);
    };
    for entry in entries {
        if let Some(tags) = entry.get_array("RepoTags")
            && tags.iter().any(|t| t.as_str() == Some(tag))
        {
            return Ok(entry);
        }
    }
    Err(ImageError::TagNotFound(tag.to_owned()))
}

fn oci_digest_to_blob_path(digest: &str) -> Result<String, ImageError> {
    let Some((alg, hex)) = digest.split_once(':') else {
        return Err(ImageError::InvalidArchive(format!(
            "invalid OCI digest {digest:?}: missing ':'"
        )));
    };
    if alg.is_empty()
        || hex.is_empty()
        || !alg.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'_' | b'-')
        })
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ImageError::InvalidArchive(format!(
            "invalid OCI digest {digest:?}"
        )));
    }
    Ok(format!("blobs/{alg}/{hex}"))
}

pub(crate) fn parse_image_config_json(bytes: &[u8]) -> Result<ImageConfig, ImageError> {
    let doc = JsonValue::parse_bytes(bytes)?;
    let cfg_val = doc.get("config").or_else(|| doc.get("Config"));
    let Some(cfg_val) = cfg_val else {
        return Ok(ImageConfig::default());
    };
    if cfg_val.is_null() {
        return Ok(ImageConfig::default());
    }
    if cfg_val.as_object().is_none() {
        return Err(ImageError::InvalidJson(
            "image config \"config\" field must be an object or null".into(),
        ));
    }

    Ok(ImageConfig {
        entrypoint: parse_optional_string_list(cfg_val, "Entrypoint")?,
        cmd: parse_optional_string_list(cfg_val, "Cmd")?,
        env: parse_optional_string_list(cfg_val, "Env")?,
        working_dir: parse_optional_string(cfg_val, "WorkingDir")?,
        user: parse_optional_string(cfg_val, "User")?,
    })
}

fn parse_optional_string_list(obj: &JsonValue, key: &str) -> Result<Vec<String>, ImageError> {
    let Some(val) = obj.get(key) else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val.as_array().ok_or_else(|| {
        ImageError::InvalidJson(format!("image config.{key} must be an array of strings"))
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().ok_or_else(|| {
            ImageError::InvalidJson(format!("image config.{key} contains non-string element"))
        })?;
        out.push(s.to_owned());
    }
    Ok(out)
}

fn parse_optional_string(obj: &JsonValue, key: &str) -> Result<String, ImageError> {
    let Some(val) = obj.get(key) else {
        return Ok(String::new());
    };
    if val.is_null() {
        return Ok(String::new());
    }
    val.as_str()
        .map(str::to_owned)
        .ok_or_else(|| ImageError::InvalidJson(format!("image config.{key} must be a string")))
}

// ---------------------------------------------------------------------------
// Outer Archive Staging & Directory Source
// ---------------------------------------------------------------------------

enum StagedEntry {
    File(PathBuf),
    Alias(String),
}

struct StagedArchive {
    dir: PathBuf,
    entries: HashMap<String, StagedEntry>,
}

impl Drop for StagedArchive {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl StagedArchive {
    fn from_tar(
        reader: impl Read,
        opts: &IngestOptions,
        budget: &IngestBudget,
    ) -> Result<Self, ImageError> {
        static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rvisor-image-stage-{pid}-{seq}"));
        fs::create_dir_all(&dir)?;

        let mut staged = Self {
            dir,
            entries: HashMap::new(),
        };

        let bounded_raw = LimitedReader::archive(reader, "outer archive", opts, budget);
        let stream = MaybeGzipReader::new(bounded_raw).map_err(|e| budget.map_err(e))?;
        if stream.is_empty() {
            return Err(ImageError::InvalidArchive("archive stream is empty".into()));
        }
        let bounded_stream =
            LimitedReader::archive(stream, "decompressed outer archive", opts, budget);

        let mut archive = Archive::new(bounded_stream);
        let mut file_seq = 0u64;
        let mut entry_count = 0u64;

        for entry_res in archive.entries().map_err(|e| budget.map_io(e))? {
            let mut entry = entry_res.map_err(|e| budget.map_io(e))?;
            count_entry(&mut entry_count, opts.max_layer_entries, "outer archive")?;
            let entry_type = entry.header().entry_type();
            if matches!(
                entry_type,
                EntryType::Directory
                    | EntryType::XHeader
                    | EntryType::XGlobalHeader
                    | EntryType::GNULongName
                    | EntryType::GNULongLink
            ) {
                continue;
            }

            let raw_path = entry.path_bytes().into_owned();
            let norm_path = normalize_utf8_archive_path(&raw_path)?;
            if norm_path.is_empty() {
                continue;
            }

            match entry_type {
                EntryType::Regular | EntryType::Continuous => {
                    let file_path = staged.dir.join(format!("f{file_seq}"));
                    file_seq += 1;
                    let mut out = File::create(&file_path)?;
                    io::copy(&mut entry, &mut out).map_err(|e| budget.map_io(e))?;
                    staged
                        .entries
                        .insert(norm_path, StagedEntry::File(file_path));
                }
                EntryType::Link => {
                    let target_raw = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("outer tar hardlink missing target".into())
                        })?
                        .into_owned();
                    let target = normalize_utf8_archive_path(&target_raw)?;
                    staged.entries.insert(norm_path, StagedEntry::Alias(target));
                }
                EntryType::Symlink => {
                    let target_raw = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("outer tar symlink missing target".into())
                        })?
                        .into_owned();
                    let target_str = std::str::from_utf8(&target_raw).map_err(|_| {
                        ImageError::InvalidArchive("non-UTF-8 symlink target in outer tar".into())
                    })?;
                    let resolved = if target_str.starts_with('/') {
                        normalize_utf8_archive_path(&target_raw)?
                    } else {
                        let parent = norm_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                        let combined = if parent.is_empty() {
                            target_str.to_owned()
                        } else {
                            format!("{parent}/{target_str}")
                        };
                        normalize_utf8_archive_path(combined.as_bytes())?
                    };
                    staged
                        .entries
                        .insert(norm_path, StagedEntry::Alias(resolved));
                }
                _ => {}
            }
        }

        Ok(staged)
    }
}

impl ArchiveSource for StagedArchive {
    fn open_file(&self, rel_path: &str) -> Result<File, ImageError> {
        let mut current = normalize_utf8_archive_path(rel_path.as_bytes())?;
        for _ in 0..=MAX_ARCHIVE_ALIAS_HOPS {
            match self.entries.get(&current) {
                Some(StagedEntry::File(path)) => return Ok(File::open(path)?),
                Some(StagedEntry::Alias(next)) => current = next.clone(),
                None => {
                    return Err(ImageError::InvalidArchive(format!(
                        "archive entry {rel_path:?} not found"
                    )));
                }
            }
        }
        Err(ImageError::InvalidArchive(format!(
            "archive alias loop resolving {rel_path:?}"
        )))
    }
}

struct DirSource {
    root: PathBuf,
}

impl ArchiveSource for DirSource {
    fn open_file(&self, rel_path: &str) -> Result<File, ImageError> {
        let norm = normalize_utf8_archive_path(rel_path.as_bytes())?;
        if norm.is_empty() {
            return Err(ImageError::InvalidPath("empty relative path".into()));
        }
        let mut full = self.root.clone();
        for comp in norm.split('/') {
            full.push(comp);
        }
        Ok(File::open(full)?)
    }
}

fn normalize_utf8_archive_path(raw: &[u8]) -> Result<String, ImageError> {
    let parts = normalize_path_components(raw)?;
    let mut out = String::new();
    for (idx, part) in parts.iter().enumerate() {
        let s = std::str::from_utf8(part)
            .map_err(|_| ImageError::InvalidArchive("non-UTF-8 outer archive path".into()))?;
        if idx > 0 {
            out.push('/');
        }
        out.push_str(s);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Auto-detecting Gzip / Plain Tar Reader
// ---------------------------------------------------------------------------

enum MaybeGzipReader<R: Read> {
    Empty,
    OneByte(io::Chain<io::Cursor<[u8; 1]>, R>),
    Plain(io::Chain<io::Cursor<[u8; 2]>, R>),
    Gzip(Box<GzDecoder<io::Chain<io::Cursor<[u8; 2]>, R>>>),
}

impl<R: Read> MaybeGzipReader<R> {
    fn new(mut inner: R) -> Result<Self, ImageError> {
        let mut magic = [0u8; 2];
        let mut n = 0usize;
        while n < 2 {
            match inner.read(&mut magic[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ImageError::Io(e)),
            }
        }
        match n {
            0 => Ok(Self::Empty),
            1 => Ok(Self::OneByte(io::Cursor::new([magic[0]]).chain(inner))),
            _ => {
                let chained = io::Cursor::new(magic).chain(inner);
                if magic == [0x1f, 0x8b] {
                    Ok(Self::Gzip(Box::new(GzDecoder::new(chained))))
                } else {
                    Ok(Self::Plain(chained))
                }
            }
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

impl<R: Read> Read for MaybeGzipReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Empty => Ok(0),
            Self::OneByte(r) => r.read(buf),
            Self::Plain(r) => r.read(buf),
            Self::Gzip(r) => r.read(buf),
        }
    }
}

// ---------------------------------------------------------------------------
// Mutable Filesystem Tree State (Multi-Layer OCI Semantics)
// ---------------------------------------------------------------------------

pub(crate) const ROOT_NODE_IDX: usize = 0;

#[derive(Clone)]
pub(crate) enum FileContent {
    InMemory(Arc<Vec<u8>>),
    /// Region of the owning tree's anonymous spool, shared when context hard links expand.
    Spooled {
        offset: u64,
        len: usize,
    },
    Stored {
        size: u64,
        slices: Vec<BlobSlice>,
    },
    /// Whole file already stored as a single `BlobClass::Data` blob in the store.
    DataBlob {
        size: u64,
        blob_id: BlobId,
    },
    /// Regular file whose payload was packed (or dropped because it was empty) during finalize
    /// Phase 2; only its logical byte size is retained for Phase 3.
    Packed {
        size: u64,
    },
}

impl FileContent {
    pub(crate) fn size(&self) -> u64 {
        match self {
            Self::InMemory(bytes) => bytes.len() as u64,
            Self::Spooled { len, .. } => *len as u64,
            Self::Stored { size, .. } | Self::DataBlob { size, .. } | Self::Packed { size } => {
                *size
            }
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct DirSlot {
    node: usize,
    created_layer: u32,
    touched_layer: u32,
}

pub(crate) enum NodeBody {
    Directory(BTreeMap<Vec<u8>, DirSlot>),
    Regular(FileContent),
    Symlink(Vec<u8>),
    Special,
}

pub(crate) struct Node {
    pub(crate) kind: InodeKind,
    pub(crate) mode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: u32,
    pub(crate) rdev_major: u32,
    pub(crate) rdev_minor: u32,
    pub(crate) body: NodeBody,
    pub(crate) xattrs: Vec<ImageXattr>,
}

fn anonymous_spool(dir: &Path) -> io::Result<File> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut opts = File::options();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("rvisor-image-spool-{}-{seq}", std::process::id()));
        match opts.open(&path) {
            Ok(file) => {
                fs::remove_file(path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("create ingest spool in {}: {e}", dir.display()),
                ));
            }
        }
    }
}

/// Maximum number of distinct payloads tracked per `(fxhash64, len)` bucket during small-file
/// deduplication.
///
/// Bounding the chain keeps worst-case byte-for-byte verification work strictly
/// `O(total_input_bytes)` (`<= 4 * file_len` per file) even under adversarially crafted hash
/// collisions. Any 5th+ distinct colliding payload is packed as its own run without growing the
/// bucket.
const SMALL_DEDUPE_MAX_BUCKET_CHAIN: usize = 4;

/// Maximum number of overflow entries beyond the primary slot in a `(fxhash64, len)` bucket.
const SMALL_DEDUPE_MAX_OVERFLOW: usize = SMALL_DEDUPE_MAX_BUCKET_CHAIN - 1;

/// High-bit tag in `SmallFileDeduper` source descriptors: when set, the low 63 bits index
/// `SmallFileDeduper::in_mem`; when clear, the value is a byte offset in the anonymous spool file.
const SMALL_DEDUPE_IN_MEM_TAG: u64 = 1 << 63;

/// Fast word-at-a-time 64-bit non-cryptographic hash with SplitMix64 finalizer, used for
/// small-file deduplication with exact byte-for-byte verification.
#[inline]
fn fxhash64(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        let word = u64::from_le_bytes(tail);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[cfg(unix)]
fn spool_read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn spool_read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::io::{Seek as _, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

fn push_packed_run<S: BlobStore + ?Sized>(
    packer: &mut ExtentPacker<'_, S>,
    bytes: &[u8],
) -> Result<u32, ImageError> {
    let run = packer.push(bytes)?;
    u32::try_from(run)
        .ok()
        .filter(|&r| r != u32::MAX)
        .ok_or_else(|| ImageError::InvalidFormat("packed run index exceeds u32".into()))
}

enum SmallContentInput<'a> {
    InMemory(Arc<Vec<u8>>),
    Spooled { offset: u64, bytes: &'a [u8] },
}

impl SmallContentInput<'_> {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::InMemory(arc) => arc.as_slice(),
            Self::Spooled { bytes, .. } => bytes,
        }
    }
}

/// Content-deduplication table for Phase 2 small-file packing.
///
/// Keys are `(fxhash64(bytes), len as u32)` with exact byte-for-byte verification against either
/// the retained `in_mem` `Arc<Vec<u8>>` or the on-disk anonymous spool file. Collision chains are
/// capped at [`SMALL_DEDUPE_MAX_BUCKET_CHAIN`] entries so adversarial collisions cannot trigger
/// quadratic verification work.
#[derive(Default)]
struct SmallFileDeduper {
    /// First entry for each `(hash, len)` bucket: `(source_tag, run_idx)`.
    primary: HashMap<(u64, u32), (u64, u32)>,
    /// Up to `SMALL_DEDUPE_MAX_OVERFLOW` additional distinct entries for colliding keys.
    overflow: HashMap<(u64, u32), Vec<(u64, u32)>>,
    /// One `Arc<Vec<u8>>` per unique retained in-memory small file, dropped with this table before
    /// `ExtentPacker::finish_packed`.
    in_mem: Vec<Arc<Vec<u8>>>,
}

impl SmallFileDeduper {
    fn new() -> Self {
        Self::default()
    }

    fn dedupe_or_insert<F>(
        &mut self,
        input: SmallContentInput<'_>,
        spool: Option<&mut File>,
        verify_scratch: &mut Vec<u8>,
        pack: F,
    ) -> Result<u32, ImageError>
    where
        F: FnOnce(&[u8]) -> Result<u32, ImageError>,
    {
        let hash = fxhash64(input.as_bytes());
        self.dedupe_or_insert_with_hash(hash, input, spool, verify_scratch, pack)
    }

    fn dedupe_or_insert_with_hash<F>(
        &mut self,
        hash: u64,
        input: SmallContentInput<'_>,
        mut spool: Option<&mut File>,
        verify_scratch: &mut Vec<u8>,
        pack: F,
    ) -> Result<u32, ImageError>
    where
        F: FnOnce(&[u8]) -> Result<u32, ImageError>,
    {
        let bytes = input.as_bytes();
        let len = u32::try_from(bytes.len()).map_err(|_| {
            ImageError::InvalidFormat("packable small file length exceeds u32".into())
        })?;
        let key = (hash, len);

        if let Some(&(cand_tag, cand_run)) = self.primary.get(&key) {
            if Self::candidate_matches(&self.in_mem, cand_tag, bytes, &mut spool, verify_scratch)? {
                return Ok(cand_run);
            }
            if let Some(chain) = self.overflow.get(&key) {
                for &(cand_tag, cand_run) in chain {
                    if Self::candidate_matches(
                        &self.in_mem,
                        cand_tag,
                        bytes,
                        &mut spool,
                        verify_scratch,
                    )? {
                        return Ok(cand_run);
                    }
                }
            }
        }

        let run = pack(bytes)?;

        match self.primary.entry(key) {
            std::collections::hash_map::Entry::Vacant(e) => {
                let tag = Self::encode_source(&mut self.in_mem, input)?;
                e.insert((tag, run));
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                let chain = self.overflow.entry(key).or_default();
                if chain.len() < SMALL_DEDUPE_MAX_OVERFLOW {
                    let tag = Self::encode_source(&mut self.in_mem, input)?;
                    chain.push((tag, run));
                }
            }
        }

        Ok(run)
    }

    fn candidate_matches(
        in_mem: &[Arc<Vec<u8>>],
        source_tag: u64,
        bytes: &[u8],
        spool: &mut Option<&mut File>,
        verify_scratch: &mut Vec<u8>,
    ) -> io::Result<bool> {
        if source_tag & SMALL_DEDUPE_IN_MEM_TAG != 0 {
            let idx = (source_tag & !SMALL_DEDUPE_IN_MEM_TAG) as usize;
            Ok(in_mem[idx].as_slice() == bytes)
        } else {
            let file = spool.as_mut().expect("spooled dedup entry has a spool");
            verify_scratch.resize(bytes.len(), 0);
            spool_read_exact_at(file, source_tag, verify_scratch)?;
            Ok(verify_scratch.as_slice() == bytes)
        }
    }

    fn encode_source(
        in_mem: &mut Vec<Arc<Vec<u8>>>,
        input: SmallContentInput<'_>,
    ) -> Result<u64, ImageError> {
        match input {
            SmallContentInput::InMemory(arc) => {
                let idx = u64::try_from(in_mem.len())
                    .ok()
                    .filter(|&i| i & SMALL_DEDUPE_IN_MEM_TAG == 0)
                    .ok_or_else(|| {
                        ImageError::InvalidFormat(
                            "in-memory small file count exceeds tag range".into(),
                        )
                    })?;
                in_mem.push(arc);
                Ok(idx | SMALL_DEDUPE_IN_MEM_TAG)
            }
            SmallContentInput::Spooled { offset, .. } => {
                if offset & SMALL_DEDUPE_IN_MEM_TAG != 0 {
                    return Err(ImageError::InvalidFormat(
                        "spool offset exceeds tag range".into(),
                    ));
                }
                Ok(offset)
            }
        }
    }

    #[cfg(test)]
    fn bucket_len(&self, hash: u64, len: u32) -> usize {
        let key = (hash, len);
        usize::from(self.primary.contains_key(&key)) + self.overflow.get(&key).map_or(0, Vec::len)
    }
}

pub(crate) struct TreeState {
    nodes: Vec<Node>,
    max_inodes: u32,
    dirent_allocs: u64,
    retained_bytes: usize,
    source_root: Option<PathBuf>,
    spool: Option<BufWriter<File>>,
    spool_len: u64,
}

impl TreeState {
    pub(crate) fn new(max_inodes: u32) -> Self {
        let root = Node {
            kind: InodeKind::Directory,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            rdev_major: 0,
            rdev_minor: 0,
            body: NodeBody::Directory(BTreeMap::new()),
            xattrs: Vec::new(),
        };
        Self {
            nodes: vec![root],
            max_inodes,
            dirent_allocs: 0,
            retained_bytes: 0,
            source_root: None,
            spool: None,
            spool_len: 0,
        }
    }

    pub(crate) fn for_directory(max_inodes: u32, root: &Path) -> Result<Self, ImageError> {
        Ok(Self {
            source_root: Some(root.canonicalize()?),
            ..Self::new(max_inodes)
        })
    }

    pub(crate) fn file_from_bytes<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        bytes: &[u8],
        opts: &IngestOptions,
    ) -> Result<FileContent, ImageError> {
        if bytes.len() <= opts.pack_limit() {
            self.keep_small(bytes.into(), opts)
        } else {
            Ok(FileContent::Stored {
                size: bytes.len() as u64,
                slices: split_fixed(store, bytes, opts.blob_cap)?,
            })
        }
    }

    pub(crate) fn keep_small(
        &mut self,
        bytes: Cow<'_, [u8]>,
        opts: &IngestOptions,
    ) -> Result<FileContent, ImageError> {
        let len = bytes.len();
        if len
            <= opts
                .small_file_memory_budget
                .saturating_sub(self.retained_bytes)
        {
            self.retained_bytes += len;
            // read_to_end may have reserved more than the file uses.
            let bytes = bytes.into_owned().into_boxed_slice().into_vec();
            return Ok(FileContent::InMemory(Arc::new(bytes)));
        }
        if self.spool.is_none() {
            let resolved;
            let dir = if let Some(root) = &self.source_root {
                resolved = opts.spool_dir.canonicalize()?;
                if resolved.starts_with(root) {
                    return Err(ImageError::InvalidPath(
                        "spool directory must be outside the source directory".into(),
                    ));
                }
                &resolved
            } else {
                &opts.spool_dir
            };
            self.spool = Some(BufWriter::with_capacity(256 * 1024, anonymous_spool(dir)?));
        }
        let offset = self.spool_len;
        self.spool.as_mut().unwrap().write_all(&bytes)?;
        self.spool_len += len as u64;
        Ok(FileContent::Spooled { offset, len })
    }

    fn read_file<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        reader: &mut impl Read,
        size_hint: u64,
        opts: &IngestOptions,
    ) -> Result<FileContent, ImageError> {
        // Historically tar and host files advertised above 64 MiB always used fixed splitting,
        // even if a caller configured a larger packing threshold. For other files use the
        // actual length: a host file can change between stat and read.
        let pack_limit = if size_hint > STREAM_SPILL_THRESHOLD {
            0
        } else {
            opts.pack_limit()
        };
        let mut buf =
            Vec::with_capacity(size_hint.min(64 * 1024).min(opts.blob_cap as u64) as usize);
        let mut slices = Vec::new();
        let mut size = 0;
        loop {
            buf.clear();
            reader.take(opts.blob_cap as u64).read_to_end(&mut buf)?;
            if size == 0 && buf.len() <= pack_limit {
                return self.keep_small(buf.into(), opts);
            }
            if !buf.is_empty() {
                let (blob_id, _) = store.put_data(&buf)?;
                slices.push(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: buf.len() as u32,
                });
                size += buf.len() as u64;
            }
            if buf.len() < opts.blob_cap {
                break;
            }
        }
        Ok(FileContent::Stored { size, slices })
    }

    pub(crate) fn alloc_node(&mut self, node: Node) -> Result<usize, ImageError> {
        if self.nodes.len() >= self.max_inodes as usize {
            return Err(ImageError::InvalidArchive(format!(
                "image exceeds max_total_inodes budget of {}",
                self.max_inodes
            )));
        }
        let idx = self.nodes.len();
        self.nodes.push(node);
        Ok(idx)
    }

    fn alloc_default_dir(&mut self) -> Result<usize, ImageError> {
        self.alloc_node(Node {
            kind: InodeKind::Directory,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            rdev_major: 0,
            rdev_minor: 0,
            body: NodeBody::Directory(BTreeMap::new()),
            xattrs: Vec::new(),
        })
    }

    pub(crate) fn insert_entry(
        &mut self,
        dir_idx: usize,
        name: Vec<u8>,
        node: usize,
        layer: u32,
    ) -> Result<(), ImageError> {
        let NodeBody::Directory(children) = &mut self.nodes[dir_idx].body else {
            unreachable!("insert_entry target must be a directory");
        };
        if !children.contains_key(&name) {
            if self.dirent_allocs >= u64::from(self.max_inodes) {
                return Err(ImageError::InvalidArchive(format!(
                    "image directory entries exceed max_total_inodes budget of {}",
                    self.max_inodes
                )));
            }
            self.dirent_allocs += 1;
        }
        children.insert(
            name,
            DirSlot {
                node,
                created_layer: layer,
                touched_layer: layer,
            },
        );
        Ok(())
    }

    /// Resolve or create intermediate parent directories for a tar entry.
    ///
    /// Follows symlinks when an intermediate component is an existing symlink pointing to a
    /// directory (supporting usrmerge images where `/lib -> usr/lib`), and replaces non-directory
    /// intermediate nodes (e.g. a file overwritten by a directory subtree in a later layer) with
    /// fresh directories.
    pub(crate) fn ensure_parent_dir(
        &mut self,
        components: &[Vec<u8>],
        layer: u32,
    ) -> Result<usize, ImageError> {
        let mut stack: Vec<usize> = vec![ROOT_NODE_IDX];
        for comp in components {
            let cur = *stack.last().expect("stack non-empty");
            let existing = match &self.nodes[cur].body {
                NodeBody::Directory(children) => children.get(comp).copied(),
                _ => unreachable!("parent stack always holds directories"),
            };

            match existing {
                Some(slot) => {
                    let target_kind = self.nodes[slot.node].kind;
                    match target_kind {
                        InodeKind::Directory => {
                            if let NodeBody::Directory(children) = &mut self.nodes[cur].body
                                && let Some(entry) = children.get_mut(comp)
                            {
                                entry.touched_layer = layer;
                            }
                            stack.push(slot.node);
                        }
                        InodeKind::Symlink => {
                            if let Some(resolved_stack) =
                                self.resolve_symlink_dir(&stack, slot.node)?
                            {
                                // Mark all directories along the resolved target as touched
                                // so opaque whiteouts in the same layer preserve them.
                                self.mark_stack_touched(&resolved_stack, layer);
                                stack = resolved_stack;
                            } else {
                                let new_dir = self.alloc_default_dir()?;
                                self.insert_entry(cur, comp.clone(), new_dir, layer)?;
                                stack.push(new_dir);
                            }
                        }
                        _ => {
                            // Overwriting a non-directory with a directory subtree.
                            let new_dir = self.alloc_default_dir()?;
                            self.insert_entry(cur, comp.clone(), new_dir, layer)?;
                            stack.push(new_dir);
                        }
                    }
                }
                None => {
                    let new_dir = self.alloc_default_dir()?;
                    self.insert_entry(cur, comp.clone(), new_dir, layer)?;
                    stack.push(new_dir);
                }
            }
        }
        Ok(*stack.last().expect("stack non-empty"))
    }

    fn mark_stack_touched(&mut self, stack: &[usize], layer: u32) {
        for pair in stack.windows(2) {
            let parent = pair[0];
            let child = pair[1];
            if let NodeBody::Directory(children) = &mut self.nodes[parent].body {
                for slot in children.values_mut() {
                    if slot.node == child {
                        slot.touched_layer = layer;
                    }
                }
            }
        }
    }

    /// Resolve a symlink node relative to `parent_stack`; returns `Some(new_stack)` if it
    /// resolves to an existing directory, or `None` if dangling / non-directory.
    fn resolve_symlink_dir(
        &self,
        parent_stack: &[usize],
        symlink_node: usize,
    ) -> Result<Option<Vec<usize>>, ImageError> {
        let NodeBody::Symlink(initial_target) = &self.nodes[symlink_node].body else {
            return Ok(None);
        };
        let mut stack = parent_stack.to_vec();
        let mut pending: Vec<Vec<u8>> = Vec::new();
        if initial_target.starts_with(b"/") {
            stack.truncate(1);
        }
        for c in initial_target
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .rev()
        {
            pending.push(c.to_vec());
        }

        let mut followed = 1usize;
        while let Some(comp) = pending.pop() {
            if comp == b"." {
                continue;
            }
            if comp == b".." {
                if stack.len() > 1 {
                    stack.pop();
                }
                continue;
            }
            let cur = *stack.last().expect("stack non-empty");
            let NodeBody::Directory(children) = &self.nodes[cur].body else {
                return Ok(None);
            };
            let Some(&slot) = children.get(&comp) else {
                return Ok(None);
            };
            match &self.nodes[slot.node].body {
                NodeBody::Directory(_) => stack.push(slot.node),
                NodeBody::Symlink(next_target) => {
                    followed += 1;
                    if followed > MAX_SYMLINK_DEPTH {
                        return Err(ImageError::SymlinkLoop);
                    }
                    if next_target.starts_with(b"/") {
                        stack.truncate(1);
                    }
                    for c in next_target
                        .split(|&b| b == b'/')
                        .filter(|c| !c.is_empty())
                        .rev()
                    {
                        pending.push(c.to_vec());
                    }
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(stack))
    }

    /// Look up an existing directory along `components` without creating anything (following
    /// intermediate directory symlinks).
    fn lookup_existing_dir(&self, components: &[Vec<u8>]) -> Result<Option<usize>, ImageError> {
        let mut stack = vec![ROOT_NODE_IDX];
        for comp in components {
            let cur = *stack.last().expect("stack non-empty");
            let NodeBody::Directory(children) = &self.nodes[cur].body else {
                return Ok(None);
            };
            let Some(&slot) = children.get(comp) else {
                return Ok(None);
            };
            match self.nodes[slot.node].kind {
                InodeKind::Directory => stack.push(slot.node),
                InodeKind::Symlink => {
                    let Some(resolved) = self.resolve_symlink_dir(&stack, slot.node)? else {
                        return Ok(None);
                    };
                    stack = resolved;
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(*stack.last().expect("stack non-empty")))
    }

    /// Look up a path without following the final symlink (for tar hardlinks).
    fn lookup_node_nofollow(&self, components: &[Vec<u8>]) -> Result<Option<usize>, ImageError> {
        let Some((last, parents)) = components.split_last() else {
            return Ok(Some(ROOT_NODE_IDX));
        };
        let Some(parent_dir) = self.lookup_existing_dir(parents)? else {
            return Ok(None);
        };
        let NodeBody::Directory(children) = &self.nodes[parent_dir].body else {
            return Ok(None);
        };
        Ok(children.get(last).map(|s| s.node))
    }

    /// Apply OCI opaque whiteout (`.wh..wh..opq`) to `dir_idx` for `layer`: removes all lower-
    /// layer entries while preserving any entries added or touched in `layer` itself.
    fn apply_opaque_whiteout(&mut self, dir_idx: usize, layer: u32) {
        let mut dirs_to_prune = vec![dir_idx];
        while let Some(dir) = dirs_to_prune.pop() {
            if let NodeBody::Directory(children) = &mut self.nodes[dir].body {
                children.retain(|_, slot| {
                    if slot.created_layer >= layer {
                        true
                    } else if slot.touched_layer >= layer {
                        dirs_to_prune.push(slot.node);
                        true
                    } else {
                        false
                    }
                });
            }
        }
    }

    /// Apply OCI single-entry whiteout (`.wh.<name>`) inside `dir_idx` for `layer`.
    fn apply_single_whiteout(&mut self, dir_idx: usize, target_name: &[u8], layer: u32) {
        let mut prune_child_dir = None;
        if let NodeBody::Directory(children) = &mut self.nodes[dir_idx].body
            && let Some(&slot) = children.get(target_name)
            && slot.created_layer < layer
        {
            if slot.touched_layer < layer {
                children.remove(target_name);
            } else {
                prune_child_dir = Some(slot.node);
            }
        }
        if let Some(child_dir) = prune_child_dir
            && self.nodes[child_dir].kind.is_dir()
        {
            self.apply_opaque_whiteout(child_dir, layer);
        }
    }

    /// Stream and apply a single tar layer (raw or gzip-compressed) at 1-based `layer_idx`.
    fn apply_tar_layer<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        layer_reader: impl Read,
        layer_idx: u32,
        opts: &IngestOptions,
        budget: &IngestBudget,
    ) -> Result<(), ImageError> {
        let stream = MaybeGzipReader::new(layer_reader).map_err(|e| budget.map_err(e))?;
        if stream.is_empty() {
            return Ok(());
        }

        let bounded = LimitedReader::layer(stream, opts.max_layer_uncompressed_bytes, budget);
        let mut archive = Archive::new(bounded);
        let mut entry_count = 0u64;
        for entry_res in archive.entries().map_err(|e| budget.map_io(e))? {
            let mut entry = entry_res.map_err(|e| budget.map_io(e))?;
            count_entry(&mut entry_count, opts.max_layer_entries, "tar layer")?;
            let entry_type = entry.header().entry_type();

            if matches!(
                entry_type,
                EntryType::XHeader
                    | EntryType::XGlobalHeader
                    | EntryType::GNULongName
                    | EntryType::GNULongLink
            ) {
                continue;
            }

            let raw_path = entry.path_bytes().into_owned();
            let components = normalize_path_components(&raw_path)?;

            // Extract metadata (incorporating PAX extensions if present) before reading payload.
            let meta = extract_tar_meta(&mut entry).map_err(|e| budget.map_err(e))?;

            let Some((name, parents)) = components.split_last() else {
                // Entry refers to root directory itself.
                if entry_type == EntryType::Directory {
                    let root = &mut self.nodes[ROOT_NODE_IDX];
                    root.mode = meta.mode;
                    root.uid = meta.uid;
                    root.gid = meta.gid;
                    root.mtime_sec = meta.mtime_sec;
                    root.mtime_nsec = meta.mtime_nsec;
                    root.xattrs = meta.xattrs;
                    continue;
                }
                return Err(ImageError::InvalidArchive(
                    "tar layer has non-directory entry at root path".into(),
                ));
            };

            // Handle OCI whiteouts.
            let parent_parts = parents.iter().map(Vec::as_slice);
            if name == b".wh..wh..opq" {
                check_image_path(parent_parts)?;
                let parent_dir = self.ensure_parent_dir(parents, layer_idx)?;
                self.apply_opaque_whiteout(parent_dir, layer_idx);
                continue;
            }
            if let Some(target_name) = name.strip_prefix(b".wh.") {
                // Ignore reserved AUFS metadata entries (`.wh..wh.*`).
                if target_name.is_empty() || target_name.starts_with(b".wh.") {
                    continue;
                }
                check_image_path(parent_parts.chain([target_name]))?;
                if let Some(parent_dir) = self.lookup_existing_dir(parents)? {
                    self.apply_single_whiteout(parent_dir, target_name, layer_idx);
                }
                continue;
            }
            check_image_path(parent_parts.chain([name.as_slice()]))?;

            let parent_dir = self.ensure_parent_dir(parents, layer_idx)?;

            match entry_type {
                EntryType::Directory => {
                    let existing_dir = match &self.nodes[parent_dir].body {
                        NodeBody::Directory(children) => children
                            .get(name)
                            .filter(|s| self.nodes[s.node].kind.is_dir())
                            .map(|s| s.node),
                        _ => None,
                    };

                    if let Some(dir_node) = existing_dir {
                        let node = &mut self.nodes[dir_node];
                        node.mode = meta.mode;
                        node.uid = meta.uid;
                        node.gid = meta.gid;
                        node.mtime_sec = meta.mtime_sec;
                        node.mtime_nsec = meta.mtime_nsec;
                        node.xattrs = meta.xattrs;
                        if let NodeBody::Directory(children) = &mut self.nodes[parent_dir].body
                            && let Some(slot) = children.get_mut(name)
                        {
                            slot.touched_layer = layer_idx;
                        }
                    } else {
                        let dir_node = self.alloc_node(Node {
                            kind: InodeKind::Directory,
                            mode: meta.mode,
                            uid: meta.uid,
                            gid: meta.gid,
                            mtime_sec: meta.mtime_sec,
                            mtime_nsec: meta.mtime_nsec,
                            rdev_major: 0,
                            rdev_minor: 0,
                            body: NodeBody::Directory(BTreeMap::new()),
                            xattrs: meta.xattrs,
                        })?;
                        self.insert_entry(parent_dir, name.clone(), dir_node, layer_idx)?;
                    }
                }
                EntryType::Regular | EntryType::Continuous => {
                    let size = entry.size();
                    let content = self
                        .read_file(store, &mut entry, size, opts)
                        .map_err(|e| budget.map_err(e))?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Regular,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Regular(content),
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                EntryType::Symlink => {
                    let target = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("symlink tar entry missing target".into())
                        })?
                        .into_owned();
                    check_symlink_target(&target)?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Symlink,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Symlink(target),
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                EntryType::Link => {
                    let link_raw = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("hardlink tar entry missing target".into())
                        })?
                        .into_owned();
                    let target_components = normalize_path_components(&link_raw)?;
                    let Some(target_node) = self.lookup_node_nofollow(&target_components)? else {
                        return Err(ImageError::InvalidArchive(format!(
                            "hardlink target {:?} does not exist",
                            String::from_utf8_lossy(&link_raw)
                        )));
                    };
                    if self.nodes[target_node].kind.is_dir() {
                        return Err(ImageError::InvalidArchive(
                            "hardlink target cannot be a directory".into(),
                        ));
                    }
                    self.insert_entry(parent_dir, name.clone(), target_node, layer_idx)?;
                }
                EntryType::Char | EntryType::Block => {
                    let kind = if entry_type == EntryType::Char {
                        InodeKind::CharDevice
                    } else {
                        InodeKind::BlockDevice
                    };
                    let major = entry.header().device_major()?.unwrap_or(0);
                    let minor = entry.header().device_minor()?.unwrap_or(0);
                    let node_id = self.alloc_node(Node {
                        kind,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: major,
                        rdev_minor: minor,
                        body: NodeBody::Special,
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                EntryType::Fifo => {
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Fifo,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Special,
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                other => {
                    return Err(ImageError::InvalidArchive(format!(
                        "unsupported tar entry type {other:?}"
                    )));
                }
            }
        }

        Ok(())
    }

    /// Walk live `TreeState` structures to compute exact heap capacities and conservative
    /// container-node estimates.
    fn memory_breakdown(&self) -> IngestMemoryBreakdown {
        let mut b = IngestMemoryBreakdown {
            nodes_vec_bytes: (self.nodes.capacity() * std::mem::size_of::<Node>()) as u64,
            nodes_len: self.nodes.len() as u64,
            nodes_cap: self.nodes.capacity() as u64,
            spool_buf_bytes: self.spool.as_ref().map_or(0, |w| w.capacity() as u64),
            ..IngestMemoryBreakdown::default()
        };

        let arc_overhead = (16 + std::mem::size_of::<Vec<u8>>()) as u64;
        for node in &self.nodes {
            b.xattr_bytes += (node.xattrs.capacity() * std::mem::size_of::<ImageXattr>()) as u64;
            for x in &node.xattrs {
                b.xattr_bytes += (x.name.capacity() + x.value.capacity()) as u64;
            }
            match &node.body {
                NodeBody::Directory(children) => {
                    b.dir_count += 1;
                    b.dirent_count += children.len() as u64;
                    b.dir_name_heap_bytes +=
                        children.keys().map(|k| k.capacity() as u64).sum::<u64>();
                    b.dir_btree_est_bytes +=
                        estimate_btree_bytes::<Vec<u8>, DirSlot>(children.len());
                }
                NodeBody::Regular(content) => match content {
                    FileContent::InMemory(arc) => {
                        b.in_memory_files += 1;
                        b.in_memory_payload_bytes += arc.capacity() as u64;
                        b.in_memory_arc_overhead_bytes += arc_overhead;
                    }
                    FileContent::Spooled { len, .. } => {
                        b.spooled_files += 1;
                        b.spooled_logical_bytes += *len as u64;
                    }
                    FileContent::Stored { slices, .. } => {
                        b.stored_files += 1;
                        b.stored_slices_bytes +=
                            (slices.capacity() * std::mem::size_of::<BlobSlice>()) as u64;
                    }
                    FileContent::DataBlob { .. } | FileContent::Packed { .. } => {}
                },
                NodeBody::Symlink(target) => {
                    b.symlink_bytes += target.capacity() as u64;
                }
                NodeBody::Special => {}
            }
        }

        b
    }

    /// Assign canonical image-local inode IDs, persist deduplicated/packed file data blobs,
    /// encode the `RVIM` [`ImageIndex`] inside an [`IndexEnvelope`], and store it in `store`.
    pub(crate) fn finalize<S: BlobStore + ?Sized>(
        self,
        store: &S,
        config: ImageConfig,
        layers_applied: u32,
        opts: &IngestOptions,
    ) -> Result<IngestResult, ImageError> {
        self.finalize_with_profile(store, config, layers_applied, opts, None)
    }

    fn finalize_with_profile<S: BlobStore + ?Sized>(
        mut self,
        store: &S,
        config: ImageConfig,
        layers_applied: u32,
        opts: &IngestOptions,
        mut profile: Option<(&mut Vec<IngestPhaseSample>, Instant)>,
    ) -> Result<IngestResult, ImageError> {
        // Phase 1: Deterministic DFS from root to assign image-local inode IDs (`1..=N`)
        // and compute exact POSIX `nlink` counts over the surviving reachable graph.
        let mut node_to_ino: HashMap<usize, ImageInodeId> = HashMap::new();
        let mut ordered_nodes: Vec<usize> = Vec::new();
        let mut nlinks: Vec<u32> = Vec::new();

        node_to_ino.insert(ROOT_NODE_IDX, ROOT_INODE_ID);
        ordered_nodes.push(ROOT_NODE_IDX);
        nlinks.push(2); // '.' and '..'

        self.assign_inodes_dfs(&mut node_to_ino, &mut ordered_nodes, &mut nlinks)?;

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = self.memory_breakdown();
            breakdown.fill_dfs(&node_to_ino, ordered_nodes.capacity(), nlinks.capacity());
            phases.push(IngestPhaseSample {
                phase: "after_dfs",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        // Phase 2: Pack surviving small files in canonical order and resolve stored extents.
        let mut small_run_by_ino: Vec<u32> = vec![u32::MAX; ordered_nodes.len()];
        let mut split_extents: HashMap<usize, Vec<BlobSlice>> = HashMap::new();
        let mut small_dedupe = SmallFileDeduper::new();
        let mut spool = self
            .spool
            .take()
            .map(BufWriter::into_inner)
            .transpose()
            .map_err(|e| e.into_error())?;
        let mut scratch = Vec::new();
        let mut verify_scratch = Vec::new();
        let mut small_blob_dedupe: HashMap<BlobId, u32> = HashMap::new();
        let mut split_blob_dedupe: HashMap<BlobId, Vec<BlobSlice>> = HashMap::new();
        let mut packer = ExtentPacker::new(store, opts.blob_cap)?;
        let effective_pack_limit = opts.pack_limit();

        let mut file_count = 0u32;
        let mut logical_bytes = 0u64;

        for (ino_idx, &node_idx) in ordered_nodes.iter().enumerate() {
            let node = &mut self.nodes[node_idx];
            let NodeBody::Regular(content) = &mut node.body else {
                continue;
            };
            let size = content.size();
            file_count = file_count
                .checked_add(1)
                .ok_or_else(|| ImageError::InvalidFormat("file count exceeds u32".into()))?;
            logical_bytes = logical_bytes
                .checked_add(size)
                .ok_or_else(|| ImageError::InvalidFormat("logical_bytes exceeds u64".into()))?;

            match content {
                FileContent::InMemory(_) | FileContent::Spooled { .. } => {
                    // Replace the node body immediately so duplicate `Arc<Vec<u8>>` payloads are
                    // released right away and unique in-memory payloads live only inside
                    // `small_dedupe` until it is dropped before `packer.finish_packed()`.
                    let prev = std::mem::replace(content, FileContent::Packed { size });
                    match prev {
                        FileContent::InMemory(arc) => {
                            if !arc.is_empty() {
                                let run = small_dedupe.dedupe_or_insert(
                                    SmallContentInput::InMemory(arc),
                                    spool.as_mut(),
                                    &mut verify_scratch,
                                    |bytes| push_packed_run(&mut packer, bytes),
                                )?;
                                small_run_by_ino[ino_idx] = run;
                            }
                        }
                        FileContent::Spooled { offset, len } => {
                            if len > 0 {
                                let file = spool.as_mut().expect("spooled content has a spool");
                                scratch.resize(len, 0);
                                spool_read_exact_at(file, offset, &mut scratch)?;
                                let run = small_dedupe.dedupe_or_insert(
                                    SmallContentInput::Spooled {
                                        offset,
                                        bytes: &scratch,
                                    },
                                    spool.as_mut(),
                                    &mut verify_scratch,
                                    |bytes| push_packed_run(&mut packer, bytes),
                                )?;
                                small_run_by_ino[ino_idx] = run;
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                FileContent::Stored { .. } => {}
                FileContent::DataBlob { size, blob_id } => {
                    let size = *size;
                    let blob_id = *blob_id;
                    if size == 0 {
                        continue;
                    }
                    if size <= effective_pack_limit as u64 {
                        let run_idx = match small_blob_dedupe.get(&blob_id) {
                            Some(&existing) => existing,
                            None => {
                                let bytes = store.get(&blob_id)?;
                                if bytes.len() as u64 != size {
                                    return Err(ImageError::Blob(BlobError::LengthMismatch {
                                        expected: size,
                                        actual: bytes.len() as u64,
                                    }));
                                }
                                let run_u32 = push_packed_run(&mut packer, &bytes)?;
                                small_blob_dedupe.insert(blob_id, run_u32);
                                run_u32
                            }
                        };
                        small_run_by_ino[ino_idx] = run_idx;
                    } else if let Some(existing_slices) = split_blob_dedupe.get(&blob_id) {
                        split_extents.insert(ino_idx, existing_slices.clone());
                    } else if size <= opts.blob_cap as u64 {
                        let slices = vec![BlobSlice {
                            blob_id,
                            offset: 0,
                            len: size as u32,
                        }];
                        split_extents.insert(ino_idx, slices.clone());
                        split_blob_dedupe.insert(blob_id, slices);
                    } else {
                        let cap_u64 = opts.blob_cap as u64;
                        let chunk_count = usize::try_from(size.div_ceil(cap_u64)).unwrap_or(0);
                        let mut slices = Vec::with_capacity(chunk_count);
                        let mut offset = 0u64;
                        while offset < size {
                            let chunk_len = (size - offset).min(opts.blob_cap as u64) as usize;
                            let chunk = store.get_range(&blob_id, offset, chunk_len)?;
                            let (chunk_id, _) = store.put_data(&chunk)?;
                            slices.push(BlobSlice {
                                blob_id: chunk_id,
                                offset: 0,
                                len: chunk_len as u32,
                            });
                            offset += chunk_len as u64;
                        }
                        split_extents.insert(ino_idx, slices.clone());
                        split_blob_dedupe.insert(blob_id, slices);
                    }
                }
                FileContent::Packed { .. } => {
                    unreachable!("finalize visits each reachable node at most once");
                }
            }
        }

        // Release Phase 2 dedupe maps and spool scratch before finalizing the packer and entering
        // Phase 3.
        drop(small_dedupe);
        drop(small_blob_dedupe);
        drop(split_blob_dedupe);
        drop(spool);
        drop(scratch);
        drop(verify_scratch);

        let packed_runs = packer.finish_packed()?;

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = self.memory_breakdown();
            breakdown.fill_dfs(&node_to_ino, ordered_nodes.capacity(), nlinks.capacity());
            breakdown.fill_pack(small_run_by_ino.capacity(), &packed_runs, &split_extents);
            phases.push(IngestPhaseSample {
                phase: "after_pack",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        // Phase 3: Emit flat `inodes`, `dirents`, `extents`, `string_pool`, and `refs`.
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: HashMap<BlobId, u32> = HashMap::new();
        let mut inodes: Vec<ImageInode> = Vec::with_capacity(ordered_nodes.len());
        let mut dirents: Vec<ImageDirent> = Vec::new();
        let mut extents: Vec<ImageExtent> = Vec::new();
        let mut string_pool: Vec<u8> = Vec::new();
        let mut string_intern: HashMap<&[u8], u32> = HashMap::new();
        let mut xattrs: BTreeMap<ImageInodeId, Vec<ImageXattr>> = BTreeMap::new();
        let mut total_xattr_bytes = 0usize;

        for (ino_idx, &node_idx) in ordered_nodes.iter().enumerate() {
            let node = &self.nodes[node_idx];
            let id = ImageInodeId((ino_idx + 1) as u32);
            let nlink = nlinks[ino_idx];

            if !node.xattrs.is_empty() {
                for x in &node.xattrs {
                    total_xattr_bytes = total_xattr_bytes
                        .checked_add(x.name.len())
                        .and_then(|n| n.checked_add(x.value.len()))
                        .ok_or_else(|| {
                            ImageError::InvalidFormat("total xattr byte count overflow".into())
                        })?;
                    if total_xattr_bytes > MAX_TOTAL_XATTR_BYTES_PER_IMAGE {
                        return Err(ImageError::InvalidArchive(format!(
                            "total xattr bytes {total_xattr_bytes} exceeds MAX_TOTAL_XATTR_BYTES_PER_IMAGE ({MAX_TOTAL_XATTR_BYTES_PER_IMAGE})"
                        )));
                    }
                }
                xattrs.insert(id, node.xattrs.clone());
            }

            let (size, data_start, data_len) = match &node.body {
                NodeBody::Directory(children) => {
                    let start = u32::try_from(dirents.len()).map_err(|_| {
                        ImageError::InvalidFormat("dirent_count exceeds u32".into())
                    })?;
                    let count = u32::try_from(children.len()).map_err(|_| {
                        ImageError::InvalidFormat("dirent_count exceeds u32".into())
                    })?;
                    for (name, slot) in children {
                        let (name_offset, name_len) =
                            intern_bytes(&mut string_pool, &mut string_intern, name)?;
                        let child_ino = node_to_ino[&slot.node];
                        let child_kind = self.nodes[slot.node].kind;
                        dirents.push(ImageDirent {
                            name_offset,
                            name_len,
                            child: child_ino,
                            kind: child_kind,
                        });
                    }
                    (0u64, start, count)
                }
                NodeBody::Regular(content) => {
                    let start = u32::try_from(extents.len()).map_err(|_| {
                        ImageError::InvalidFormat("extent_count exceeds u32".into())
                    })?;
                    let count = if small_run_by_ino[ino_idx] != u32::MAX {
                        let run_slices = packed_runs.run_slices(small_run_by_ino[ino_idx] as usize);
                        let count = u32::try_from(run_slices.len()).map_err(|_| {
                            ImageError::InvalidFormat("extent_count exceeds u32".into())
                        })?;
                        let mut file_offset = 0u64;
                        for s in run_slices {
                            let blob_id = packed_runs.blobs()[s.blob_index as usize];
                            let ref_index = intern_ref(&mut refs, &mut ref_map, blob_id)?;
                            extents.push(ImageExtent {
                                file_offset,
                                ref_index,
                                blob_offset: s.offset,
                                len: s.len,
                            });
                            file_offset += u64::from(s.len);
                        }
                        count
                    } else if let FileContent::Stored { slices, .. } = content {
                        let count = u32::try_from(slices.len()).map_err(|_| {
                            ImageError::InvalidFormat("extent_count exceeds u32".into())
                        })?;
                        let mut file_offset = 0u64;
                        for s in slices {
                            let ref_index = intern_ref(&mut refs, &mut ref_map, s.blob_id)?;
                            extents.push(ImageExtent {
                                file_offset,
                                ref_index,
                                blob_offset: s.offset,
                                len: s.len,
                            });
                            file_offset += u64::from(s.len);
                        }
                        count
                    } else if let Some(slices) = split_extents.get(&ino_idx) {
                        let count = u32::try_from(slices.len()).map_err(|_| {
                            ImageError::InvalidFormat("extent_count exceeds u32".into())
                        })?;
                        let mut file_offset = 0u64;
                        for s in slices {
                            let ref_index = intern_ref(&mut refs, &mut ref_map, s.blob_id)?;
                            extents.push(ImageExtent {
                                file_offset,
                                ref_index,
                                blob_offset: s.offset,
                                len: s.len,
                            });
                            file_offset += u64::from(s.len);
                        }
                        count
                    } else {
                        0u32
                    };
                    (content.size(), start, count)
                }
                NodeBody::Symlink(target) => {
                    let (offset, len) = intern_bytes(&mut string_pool, &mut string_intern, target)?;
                    (target.len() as u64, offset, len)
                }
                NodeBody::Special => (0u64, 0u32, 0u32),
            };

            inodes.push(ImageInode {
                id,
                kind: node.kind,
                mode: node.mode & MODE_PERM_MASK,
                uid: node.uid,
                gid: node.gid,
                size,
                mtime_sec: node.mtime_sec,
                mtime_nsec: node.mtime_nsec,
                nlink,
                rdev_major: node.rdev_major,
                rdev_minor: node.rdev_minor,
                data_start,
                data_len,
            });
        }

        // Compute unique stored data-blob byte total.
        let mut unique_blob_bytes = 0u64;
        for blob_id in &refs {
            let meta = store
                .head(blob_id)?
                .ok_or(ImageError::Blob(BlobError::NotFound(*blob_id)))?;
            unique_blob_bytes = unique_blob_bytes
                .checked_add(meta.size)
                .ok_or_else(|| ImageError::InvalidFormat("unique_blob_bytes overflow".into()))?;
        }

        let inode_count = u32::try_from(inodes.len())
            .map_err(|_| ImageError::InvalidFormat("inode_count exceeds u32".into()))?;
        let blob_count = u32::try_from(refs.len())
            .map_err(|_| ImageError::InvalidFormat("blob_count exceeds u32".into()))?;

        let index = ImageIndex {
            config,
            refs,
            inodes,
            dirents,
            extents,
            string_pool,
            xattrs,
        };

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = self.memory_breakdown();
            breakdown.fill_dfs(&node_to_ino, ordered_nodes.capacity(), nlinks.capacity());
            breakdown.fill_pack(small_run_by_ino.capacity(), &packed_runs, &split_extents);
            breakdown.fill_index(&index, Some(&string_intern), Some(&ref_map));
            phases.push(IngestPhaseSample {
                phase: "after_index_tables",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        // Release all Phase 1, Phase 2, and Phase 3 scratch structures (and the mutable tree
        // state) before allocating the encoded `IndexEnvelope`.
        drop(string_intern);
        drop(ref_map);
        drop(packed_runs);
        drop(small_run_by_ino);
        drop(split_extents);
        drop(node_to_ino);
        drop(ordered_nodes);
        drop(nlinks);
        drop(self);

        let envelope = index.to_envelope()?;

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = IngestMemoryBreakdown::default();
            breakdown.fill_index(&index, None, None);
            breakdown.envelope_bytes = (envelope.refs.capacity() * std::mem::size_of::<BlobId>()
                + envelope.payload.capacity()) as u64;
            phases.push(IngestPhaseSample {
                phase: "after_encode",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        drop(index);

        let (image_id, _) = store.put_index(&envelope)?;

        Ok(IngestResult {
            image_id,
            stats: IngestStats {
                inode_count,
                file_count,
                logical_bytes,
                unique_blob_bytes,
                blob_count,
                layers_applied,
            },
        })
    }

    /// Pre-order walk, iterative so that the depth of the tree never reaches the call stack.
    fn assign_inodes_dfs(
        &self,
        node_to_ino: &mut HashMap<usize, ImageInodeId>,
        ordered_nodes: &mut Vec<usize>,
        nlinks: &mut Vec<u32>,
    ) -> Result<(), ImageError> {
        let NodeBody::Directory(root_children) = &self.nodes[ROOT_NODE_IDX].body else {
            unreachable!("root is a directory");
        };
        let mut stack = vec![(0usize, root_children.values())];
        while let Some((parent_idx, children)) = stack.last_mut() {
            let parent_idx = *parent_idx;
            let Some(slot) = children.next() else {
                stack.pop();
                continue;
            };
            if let Some(&existing_ino) = node_to_ino.get(&slot.node) {
                let idx = (existing_ino.0 - 1) as usize;
                nlinks[idx] = nlinks[idx]
                    .checked_add(1)
                    .ok_or_else(|| ImageError::InvalidFormat("nlink overflow".into()))?;
                continue;
            }

            let next_raw = u32::try_from(ordered_nodes.len() + 1)
                .map_err(|_| ImageError::InvalidFormat("inode count exceeds u32".into()))?;
            let child_ino = ImageInodeId(next_raw);
            node_to_ino.insert(slot.node, child_ino);
            ordered_nodes.push(slot.node);

            if let NodeBody::Directory(grandchildren) = &self.nodes[slot.node].body {
                nlinks.push(2);
                nlinks[parent_idx] = nlinks[parent_idx]
                    .checked_add(1)
                    .ok_or_else(|| ImageError::InvalidFormat("directory nlink overflow".into()))?;
                stack.push((ordered_nodes.len() - 1, grandchildren.values()));
            } else {
                nlinks.push(1);
            }
        }
        Ok(())
    }
}

fn intern_ref(
    refs: &mut Vec<BlobId>,
    ref_map: &mut HashMap<BlobId, u32>,
    id: BlobId,
) -> Result<u32, ImageError> {
    if let Some(&idx) = ref_map.get(&id) {
        return Ok(idx);
    }
    let idx = u32::try_from(refs.len())
        .map_err(|_| ImageError::InvalidFormat("ref table exceeds u32".into()))?;
    refs.push(id);
    ref_map.insert(id, idx);
    Ok(idx)
}

fn intern_bytes<'a>(
    pool: &mut Vec<u8>,
    intern: &mut HashMap<&'a [u8], u32>,
    bytes: &'a [u8],
) -> Result<(u32, u32), ImageError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| ImageError::InvalidFormat("string exceeds u32".into()))?;
    if bytes.is_empty() {
        return Ok((0, 0));
    }
    if let Some(&offset) = intern.get(bytes) {
        return Ok((offset, len));
    }
    let offset = u32::try_from(pool.len())
        .map_err(|_| ImageError::InvalidFormat("string_pool exceeds u32".into()))?;
    pool.extend_from_slice(bytes);
    intern.insert(bytes, offset);
    Ok((offset, len))
}

// ---------------------------------------------------------------------------
// Tar Metadata & Streaming Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct TarMeta {
    mode: u32,
    uid: u32,
    gid: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    xattrs: Vec<ImageXattr>,
}

/// One filesystem mutation extracted from an OCI/Docker tar layer with its file payloads already
/// persisted into a [`BlobStore`]. Paths are held joined by `/` (see [`split_path`]), so an op
/// costs memory in proportion to its path bytes rather than its depth.
#[derive(Clone, Debug)]
pub(crate) enum LayerOp {
    RootMeta(TarMeta),
    OpaqueWhiteout {
        parents: Vec<u8>,
    },
    SingleWhiteout {
        parents: Vec<u8>,
        target_name: Vec<u8>,
    },
    Directory {
        parents: Vec<u8>,
        name: Vec<u8>,
        meta: TarMeta,
    },
    Regular {
        parents: Vec<u8>,
        name: Vec<u8>,
        meta: TarMeta,
        size: u64,
        slices: Vec<BlobSlice>,
    },
    Symlink {
        parents: Vec<u8>,
        name: Vec<u8>,
        meta: TarMeta,
        target: Vec<u8>,
    },
    Hardlink {
        parents: Vec<u8>,
        name: Vec<u8>,
        target: Vec<u8>,
    },
    Special {
        parents: Vec<u8>,
        name: Vec<u8>,
        kind: InodeKind,
        meta: TarMeta,
        rdev_major: u32,
        rdev_minor: u32,
    },
}

/// Pre-extracted, content-addressed OCI tar layer ready to be replayed onto any [`TreeState`]
/// (and cached across pulls sharing base layers).
#[derive(Clone, Debug)]
pub(crate) struct LayerDelta {
    pub ops: Vec<LayerOp>,
    /// Sorted unique data [`BlobId`]s backing all regular files in this layer.
    pub blob_ids: Vec<BlobId>,
    /// Decompressed tar bytes read while extracting this layer (charged on cache hits).
    pub uncompressed_bytes: u64,
    /// Tar entries seen while extracting this layer (checked on cache hits).
    pub entry_count: u64,
}

/// Safety limits enforced while decompressing and extracting a single OCI tar layer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct LayerExtractLimits {
    pub max_uncompressed_bytes: u64,
    pub max_entries: u64,
}

/// Parse a raw or gzip-compressed tar layer and persist all regular-file payloads into `store`
/// scoped to this single layer (so identical layers always yield identical packed `BlobId`s
/// regardless of upper layers).
///
/// Enforces `limits` on decompressed byte volume and tar entry count (zip-bomb defense), charges
/// decompressed bytes against the image-wide `budget`, and deduplicates file payloads by
/// `(len, sha256)` digest so raw file bytes are never retained in RAM after being written to
/// `store`.
pub(crate) fn extract_layer_delta<S: BlobStore + ?Sized>(
    store: &S,
    layer_reader: impl Read,
    opts: &IngestOptions,
    limits: LayerExtractLimits,
    budget: &IngestBudget,
) -> Result<LayerDelta, ImageError> {
    opts.validate()?;
    let stream = MaybeGzipReader::new(layer_reader).map_err(|e| budget.map_err(e))?;
    if stream.is_empty() {
        return Ok(LayerDelta {
            ops: Vec::new(),
            blob_ids: Vec::new(),
            uncompressed_bytes: 0,
            entry_count: 0,
        });
    }

    let bytes_before = budget.total_bytes();
    let bounded_stream = LimitedReader::layer(stream, limits.max_uncompressed_bytes, budget);

    let store_ref = StoreRef(store);
    let mut ops = Vec::new();
    let mut small_dedupe: HashMap<(u64, [u8; 32]), usize> = HashMap::new();
    let mut split_dedupe: HashMap<(u64, [u8; 32]), Vec<BlobSlice>> = HashMap::new();
    let mut pending_packed: Vec<(usize, usize)> = Vec::new();
    let mut packer = ExtentPacker::new(&store_ref, opts.blob_cap)?;
    let effective_pack_limit = opts
        .small_file_threshold
        .min(opts.blob_cap.saturating_sub(1));

    let mut entry_count = 0u64;
    let mut archive = Archive::new(bounded_stream);
    for entry_res in archive.entries().map_err(|e| budget.map_io(e))? {
        let mut entry = entry_res.map_err(|e| budget.map_io(e))?;
        count_entry(&mut entry_count, limits.max_entries, "tar layer")?;

        let entry_type = entry.header().entry_type();

        if matches!(
            entry_type,
            EntryType::XHeader
                | EntryType::XGlobalHeader
                | EntryType::GNULongName
                | EntryType::GNULongLink
        ) {
            continue;
        }

        let raw_path = entry.path_bytes().into_owned();
        let components = normalize_path_components(&raw_path)?;
        let meta = extract_tar_meta(&mut entry).map_err(|e| budget.map_err(e))?;

        let Some((name, parents_slice)) = components.split_last() else {
            if entry_type == EntryType::Directory {
                ops.push(LayerOp::RootMeta(meta));
                continue;
            }
            return Err(ImageError::InvalidArchive(
                "tar layer has non-directory entry at root path".into(),
            ));
        };
        let parents = parents_slice.join(&b'/');

        let parent_parts = parents_slice.iter().map(Vec::as_slice);
        if name == b".wh..wh..opq" {
            check_image_path(parent_parts)?;
            ops.push(LayerOp::OpaqueWhiteout { parents });
            continue;
        }
        if let Some(target_name) = name.strip_prefix(b".wh.") {
            if target_name.is_empty() || target_name.starts_with(b".wh.") {
                continue;
            }
            check_image_path(parent_parts.chain([target_name]))?;
            ops.push(LayerOp::SingleWhiteout {
                parents,
                target_name: target_name.to_vec(),
            });
            continue;
        }
        check_image_path(parent_parts.chain([name.as_slice()]))?;

        match entry_type {
            EntryType::Directory => {
                ops.push(LayerOp::Directory {
                    parents,
                    name: name.clone(),
                    meta,
                });
            }
            EntryType::Regular | EntryType::Continuous => {
                let content = read_tar_file_content(&store_ref, &mut entry, opts.blob_cap)
                    .map_err(|e| budget.map_err(e))?;
                match content {
                    FileContent::InMemory(bytes) => {
                        let size = bytes.len() as u64;
                        if bytes.is_empty() {
                            ops.push(LayerOp::Regular {
                                parents,
                                name: name.clone(),
                                meta,
                                size: 0,
                                slices: Vec::new(),
                            });
                        } else {
                            let content_key = (size, Sha256::digest(bytes.as_slice()).into());
                            if opts.pack_small_files && bytes.len() <= effective_pack_limit {
                                let run_idx = match small_dedupe.get(&content_key) {
                                    Some(&existing) => existing,
                                    None => {
                                        let run = packer.push(&bytes)?;
                                        small_dedupe.insert(content_key, run);
                                        run
                                    }
                                };
                                let op_idx = ops.len();
                                ops.push(LayerOp::Regular {
                                    parents,
                                    name: name.clone(),
                                    meta,
                                    size,
                                    slices: Vec::new(),
                                });
                                pending_packed.push((op_idx, run_idx));
                            } else if let Some(existing_slices) = split_dedupe.get(&content_key) {
                                ops.push(LayerOp::Regular {
                                    parents,
                                    name: name.clone(),
                                    meta,
                                    size,
                                    slices: existing_slices.clone(),
                                });
                            } else {
                                let slices = split_fixed(&store_ref, &bytes, opts.blob_cap)?;
                                split_dedupe.insert(content_key, slices.clone());
                                ops.push(LayerOp::Regular {
                                    parents,
                                    name: name.clone(),
                                    meta,
                                    size,
                                    slices,
                                });
                            }
                        }
                    }
                    FileContent::Stored { size, slices } => {
                        ops.push(LayerOp::Regular {
                            parents,
                            name: name.clone(),
                            meta,
                            size,
                            slices,
                        });
                    }
                    FileContent::DataBlob { .. }
                    | FileContent::Spooled { .. }
                    | FileContent::Packed { .. } => {
                        unreachable!("read_tar_file_content only returns InMemory or Stored")
                    }
                }
            }
            EntryType::Symlink => {
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ImageError::InvalidArchive("symlink tar entry missing target".into())
                    })?
                    .into_owned();
                check_symlink_target(&target)?;
                ops.push(LayerOp::Symlink {
                    parents,
                    name: name.clone(),
                    meta,
                    target,
                });
            }
            EntryType::Link => {
                let link_raw = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ImageError::InvalidArchive("hardlink tar entry missing target".into())
                    })?
                    .into_owned();
                let target = normalize_path_components(&link_raw)?.join(&b'/');
                ops.push(LayerOp::Hardlink {
                    parents,
                    name: name.clone(),
                    target,
                });
            }
            EntryType::Char | EntryType::Block => {
                let kind = if entry_type == EntryType::Char {
                    InodeKind::CharDevice
                } else {
                    InodeKind::BlockDevice
                };
                let major = entry.header().device_major()?.unwrap_or(0);
                let minor = entry.header().device_minor()?.unwrap_or(0);
                ops.push(LayerOp::Special {
                    parents,
                    name: name.clone(),
                    kind,
                    meta,
                    rdev_major: major,
                    rdev_minor: minor,
                });
            }
            EntryType::Fifo => {
                ops.push(LayerOp::Special {
                    parents,
                    name: name.clone(),
                    kind: InodeKind::Fifo,
                    meta,
                    rdev_major: 0,
                    rdev_minor: 0,
                });
            }
            other => {
                return Err(ImageError::InvalidArchive(format!(
                    "unsupported tar entry type {other:?}"
                )));
            }
        }
    }

    let packed_runs = packer.finish()?;
    for (op_idx, run_idx) in pending_packed {
        if let LayerOp::Regular { slices, .. } = &mut ops[op_idx] {
            *slices = packed_runs[run_idx].clone();
        }
    }

    let mut unique_blobs = BTreeSet::new();
    for op in &ops {
        if let LayerOp::Regular { slices, .. } = op {
            for s in slices {
                unique_blobs.insert(s.blob_id);
            }
        }
    }

    let uncompressed_bytes = budget.total_bytes().saturating_sub(bytes_before);

    Ok(LayerDelta {
        ops,
        blob_ids: unique_blobs.into_iter().collect(),
        uncompressed_bytes,
        entry_count,
    })
}

impl TreeState {
    /// Replay a pre-extracted [`LayerDelta`] onto this mutable filesystem tree at 1-based
    /// `layer_idx`.
    pub(crate) fn apply_layer_delta(
        &mut self,
        delta: &LayerDelta,
        layer_idx: u32,
    ) -> Result<(), ImageError> {
        for op in &delta.ops {
            match op {
                LayerOp::RootMeta(meta) => {
                    let root = &mut self.nodes[ROOT_NODE_IDX];
                    root.mode = meta.mode;
                    root.uid = meta.uid;
                    root.gid = meta.gid;
                    root.mtime_sec = meta.mtime_sec;
                    root.mtime_nsec = meta.mtime_nsec;
                    root.xattrs = meta.xattrs.clone();
                }
                LayerOp::OpaqueWhiteout { parents } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    self.apply_opaque_whiteout(parent_dir, layer_idx);
                }
                LayerOp::SingleWhiteout {
                    parents,
                    target_name,
                } => {
                    if let Some(parent_dir) = self.lookup_existing_dir(&split_path(parents))? {
                        self.apply_single_whiteout(parent_dir, target_name, layer_idx);
                    }
                }
                LayerOp::Directory {
                    parents,
                    name,
                    meta,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let existing_dir = match &self.nodes[parent_dir].body {
                        NodeBody::Directory(children) => children
                            .get(name)
                            .filter(|s| self.nodes[s.node].kind.is_dir())
                            .map(|s| s.node),
                        _ => None,
                    };
                    if let Some(dir_node) = existing_dir {
                        let node = &mut self.nodes[dir_node];
                        node.mode = meta.mode;
                        node.uid = meta.uid;
                        node.gid = meta.gid;
                        node.mtime_sec = meta.mtime_sec;
                        node.mtime_nsec = meta.mtime_nsec;
                        node.xattrs = meta.xattrs.clone();
                        if let NodeBody::Directory(children) = &mut self.nodes[parent_dir].body
                            && let Some(slot) = children.get_mut(name)
                        {
                            slot.touched_layer = layer_idx;
                        }
                    } else {
                        let dir_node = self.alloc_node(Node {
                            kind: InodeKind::Directory,
                            mode: meta.mode,
                            uid: meta.uid,
                            gid: meta.gid,
                            mtime_sec: meta.mtime_sec,
                            mtime_nsec: meta.mtime_nsec,
                            rdev_major: 0,
                            rdev_minor: 0,
                            body: NodeBody::Directory(BTreeMap::new()),
                            xattrs: meta.xattrs.clone(),
                        })?;
                        self.insert_entry(parent_dir, name.clone(), dir_node, layer_idx)?;
                    }
                }
                LayerOp::Regular {
                    parents,
                    name,
                    meta,
                    size,
                    slices,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Regular,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Regular(FileContent::Stored {
                            size: *size,
                            slices: slices.clone(),
                        }),
                        xattrs: meta.xattrs.clone(),
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                LayerOp::Symlink {
                    parents,
                    name,
                    meta,
                    target,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Symlink,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Symlink(target.clone()),
                        xattrs: meta.xattrs.clone(),
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                LayerOp::Hardlink {
                    parents,
                    name,
                    target,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let Some(target_node) = self.lookup_node_nofollow(&split_path(target))? else {
                        return Err(ImageError::InvalidArchive(
                            "hardlink target does not exist in image tree".into(),
                        ));
                    };
                    if self.nodes[target_node].kind.is_dir() {
                        return Err(ImageError::InvalidArchive(
                            "hardlink target cannot be a directory".into(),
                        ));
                    }
                    self.insert_entry(parent_dir, name.clone(), target_node, layer_idx)?;
                }
                LayerOp::Special {
                    parents,
                    name,
                    kind,
                    meta,
                    rdev_major,
                    rdev_minor,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let node_id = self.alloc_node(Node {
                        kind: *kind,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: *rdev_major,
                        rdev_minor: *rdev_minor,
                        body: NodeBody::Special,
                        xattrs: meta.xattrs.clone(),
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
            }
        }
        Ok(())
    }
}

fn extract_tar_meta<R: Read>(entry: &mut tar::Entry<'_, R>) -> Result<TarMeta, ImageError> {
    let header = entry.header();
    let mode = header.mode().unwrap_or(0o644) & MODE_PERM_MASK;
    let mut uid = header
        .uid()
        .ok()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let mut gid = header
        .gid()
        .ok()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let mut mtime_sec = header.mtime().unwrap_or(0) as i64;
    let mut mtime_nsec = 0u32;
    let mut xattrs_map: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    if let Ok(Some(exts)) = entry.pax_extensions() {
        for ext_res in exts {
            let Ok(ext) = ext_res else {
                continue;
            };
            let key_bytes = ext.key_bytes();
            if let Some(xattr_name) = key_bytes
                .strip_prefix(b"SCHILY.xattr.")
                .or_else(|| key_bytes.strip_prefix(b"LIBARCHIVE.xattr."))
            {
                let value_bytes = ext.value_bytes();
                validate_xattr_name(xattr_name)
                    .map_err(|e| ImageError::InvalidArchive(e.to_string()))?;
                validate_xattr_value(value_bytes)
                    .map_err(|e| ImageError::InvalidArchive(e.to_string()))?;
                if !xattrs_map.contains_key(xattr_name) && xattrs_map.len() >= MAX_XATTRS_PER_INODE
                {
                    return Err(ImageError::InvalidArchive(format!(
                        "tar entry has more than MAX_XATTRS_PER_INODE ({MAX_XATTRS_PER_INODE}) xattrs"
                    )));
                }
                xattrs_map.insert(xattr_name.to_vec(), value_bytes.to_vec());
                continue;
            }
            let Ok(key) = ext.key() else {
                continue;
            };
            let Ok(val) = ext.value() else {
                continue;
            };
            match key {
                "uid" => {
                    if let Ok(v) = val.parse::<u32>() {
                        uid = v;
                    }
                }
                "gid" => {
                    if let Ok(v) = val.parse::<u32>() {
                        gid = v;
                    }
                }
                "mtime" => {
                    if let Some((sec, nsec)) = parse_pax_timestamp(val) {
                        mtime_sec = sec;
                        mtime_nsec = nsec;
                    }
                }
                _ => {}
            }
        }
    }

    let xattrs = xattrs_map
        .into_iter()
        .map(|(name, value)| ImageXattr { name, value })
        .collect();

    Ok(TarMeta {
        mode,
        uid,
        gid,
        mtime_sec,
        mtime_nsec,
        xattrs,
    })
}

pub(crate) fn parse_pax_timestamp(raw: &str) -> Option<(i64, u32)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (negative, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (sec_str, frac_str) = match rest.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let sec_abs = sec_str.parse::<i64>().ok()?;
    let nsec_raw = match frac_str {
        Some(f) if !f.is_empty() => {
            if !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut nsec = 0u32;
            let mut place = 100_000_000u32;
            for b in f.bytes().take(9) {
                nsec += u32::from(b - b'0') * place;
                place /= 10;
            }
            nsec
        }
        _ => 0u32,
    };

    if negative {
        if nsec_raw == 0 {
            Some((-sec_abs, 0))
        } else {
            Some((-sec_abs - 1, 1_000_000_000 - nsec_raw))
        }
    } else {
        Some((sec_abs, nsec_raw))
    }
}

/// Strict PAX timestamp parser for build-context uploads.
///
/// Unlike [`parse_pax_timestamp`], rejects leading/trailing whitespace, empty integer or
/// fractional parts, and out-of-range values; accepts `i64::MIN` (`"-9223372036854775808"`) and
/// floors negative fractional timestamps toward negative infinity (e.g. `"-10.25"` -> `(-11,
/// 750_000_000)`, matching POSIX `tv_sec`).
pub(crate) fn parse_pax_timestamp_strict(raw: &str) -> Option<(i64, u32)> {
    if raw.is_empty() {
        return None;
    }
    let (negative, rest) = match raw.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (sec_str, frac_str) = match rest.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    if sec_str.is_empty() || !sec_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sec_mag = sec_str.parse::<u64>().ok()?;
    let (nsec_raw, has_nonzero_frac) = match frac_str {
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut nsec = 0u32;
            let mut place = 100_000_000u32;
            for b in f.bytes().take(9) {
                nsec += u32::from(b - b'0') * place;
                place /= 10;
            }
            let any_nonzero = f.bytes().any(|b| b != b'0');
            (nsec, any_nonzero)
        }
        None => (0u32, false),
    };

    if !negative {
        let sec = i64::try_from(sec_mag).ok()?;
        return Some((sec, nsec_raw));
    }

    let min_abs = i64::MIN.unsigned_abs();
    if !has_nonzero_frac {
        if sec_mag > min_abs {
            return None;
        }
        let sec = if sec_mag == min_abs {
            i64::MIN
        } else {
            -(sec_mag as i64)
        };
        Some((sec, 0))
    } else {
        let floored_abs = sec_mag.checked_add(1)?;
        if floored_abs > min_abs {
            return None;
        }
        let sec = if floored_abs == min_abs {
            i64::MIN
        } else {
            -(floored_abs as i64)
        };
        let nsec = if nsec_raw == 0 {
            999_999_999
        } else {
            1_000_000_000 - nsec_raw
        };
        Some((sec, nsec))
    }
}

fn read_tar_file_content<S: BlobStore + ?Sized, R: Read>(
    store: &S,
    entry: &mut tar::Entry<'_, R>,
    blob_cap: usize,
) -> Result<FileContent, ImageError> {
    let declared_size = entry.size();
    if declared_size <= STREAM_SPILL_THRESHOLD {
        // Cap initial capacity so a forged tar header cannot pre-allocate past a small budget.
        let mut bytes = Vec::with_capacity((declared_size as usize).min(64 * 1024));
        entry.read_to_end(&mut bytes)?;
        return Ok(FileContent::InMemory(Arc::new(bytes)));
    }

    let mut slices = Vec::new();
    let mut total_size = 0u64;
    let mut buf = vec![0u8; blob_cap];
    loop {
        let filled = read_full_chunk(entry, &mut buf)?;
        if filled == 0 {
            break;
        }
        let (blob_id, _) = store.put_data(&buf[..filled])?;
        slices.push(BlobSlice {
            blob_id,
            offset: 0,
            len: filled as u32,
        });
        total_size += filled as u64;
    }
    Ok(FileContent::Stored {
        size: total_size,
        slices,
    })
}

pub(crate) fn read_full_chunk(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Longest raw archive path read: [`MAX_PATH_LEN`] with room for a leading `./`, a trailing `/`
/// and the `.wh.` of a whiteout, refused before it is split so it costs no more than its bytes.
const MAX_RAW_PATH_LEN: usize = MAX_PATH_LEN + 16;

pub(crate) fn normalize_path_components(raw: &[u8]) -> Result<Vec<Vec<u8>>, ImageError> {
    if raw.len() > MAX_RAW_PATH_LEN {
        return Err(ImageError::InvalidPath(format!(
            "path starting {:?} is longer than {MAX_RAW_PATH_LEN} bytes",
            String::from_utf8_lossy(&raw[..64])
        )));
    }
    if raw.contains(&0) {
        return Err(ImageError::InvalidPath("path contains NUL byte".into()));
    }
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for seg in raw.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            if parts.pop().is_none() {
                return Err(ImageError::InvalidPath(format!(
                    "path {:?} escapes root directory",
                    String::from_utf8_lossy(raw)
                )));
            }
            continue;
        }
        parts.push(seg.to_vec());
    }
    Ok(parts)
}

/// Refuse a name longer than [`MAX_NAME_LEN`] or an absolute path longer than [`MAX_PATH_LEN`]:
/// the path an entry names, the target of a whiteout, the directory of an opaque whiteout.
pub(crate) fn check_image_path<'a>(
    parts: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), ImageError> {
    let mut len = 0;
    for part in parts {
        len += 1 + part.len();
        if part.len() > MAX_NAME_LEN || len > MAX_PATH_LEN {
            return Err(ImageError::InvalidPath(format!(
                "name {:?} is longer than {MAX_NAME_LEN} bytes or its path longer than {MAX_PATH_LEN}",
                String::from_utf8_lossy(&part[..part.len().min(64)])
            )));
        }
    }
    Ok(())
}

/// The components of a [`LayerOp`] path (normalized, joined by `/`; empty for the root).
fn split_path(joined: &[u8]) -> Vec<Vec<u8>> {
    joined
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

pub(crate) fn check_symlink_target(target: &[u8]) -> Result<(), ImageError> {
    if target.len() > MAX_PATH_LEN {
        return Err(ImageError::InvalidPath(format!(
            "symlink target is longer than {MAX_PATH_LEN} bytes"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Host Directory Walk (`ingest_dir`)
// ---------------------------------------------------------------------------

pub(crate) fn read_host_dir_sorted(host_dir: &Path) -> Result<Vec<(Vec<u8>, PathBuf)>, ImageError> {
    let mut entries: Vec<(Vec<u8>, PathBuf)> = Vec::new();
    for entry_res in fs::read_dir(host_dir)? {
        let entry = entry_res?;
        let name_bytes = os_str_to_bytes(&entry.file_name());
        if name_bytes.is_empty() || name_bytes.contains(&b'/') || name_bytes.contains(&0) {
            return Err(ImageError::InvalidPath(
                "host directory entry name contains invalid characters".into(),
            ));
        }
        entries.push((name_bytes, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// A directory being walked: its remaining entries, its path relative to the walk's root, its
/// node, and the parent and name it is linked under once its walk is done.
struct HostDirFrame {
    entries: std::vec::IntoIter<(Vec<u8>, PathBuf)>,
    rel: String,
    node: usize,
    link: Option<(usize, Vec<u8>)>,
}

/// Depth-first, in sorted order, with an explicit stack so the depth of the host tree never
/// reaches the call stack.
#[allow(clippy::too_many_arguments)]
fn walk_host_dir<S: BlobStore + ?Sized>(
    store: &S,
    host_root: &Path,
    tree: &mut TreeState,
    hardlinks: &mut HashMap<(u64, u64), usize>,
    ignore: Option<&DockerIgnore>,
    normalize_owner: bool,
    ignored_entries: &mut u64,
    opts: &IngestOptions,
    budget: &IngestBudget,
) -> Result<(), ImageError> {
    let mut entry_count = 0u64;
    let mut layer_bytes = 0u64;
    let mut stack = vec![HostDirFrame {
        entries: read_host_dir_sorted(host_root)?.into_iter(),
        rel: String::new(),
        node: ROOT_NODE_IDX,
        link: None,
    }];
    while let Some(frame) = stack.last_mut() {
        let Some((name_bytes, path)) = frame.entries.next() else {
            let done = stack.pop().expect("stack non-empty");
            if let Some((parent, name)) = done.link {
                let dir_is_ignored = ignore.is_some_and(|ig| ig.is_ignored(&done.rel));
                let has_kept_children = match &tree.nodes[done.node].body {
                    NodeBody::Directory(children) => !children.is_empty(),
                    _ => false,
                };
                if dir_is_ignored && !has_kept_children {
                    *ignored_entries += 1;
                } else {
                    tree.insert_entry(parent, name, done.node, 1)?;
                }
            }
            continue;
        };
        let dir_node_idx = frame.node;
        let name_lossy = String::from_utf8_lossy(&name_bytes);
        let child_rel = if frame.rel.is_empty() {
            name_lossy.into_owned()
        } else {
            format!("{}/{name_lossy}", frame.rel)
        };

        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();

        if file_type.is_dir() {
            if let Some(ig) = ignore
                && ig.can_prune_dir(&child_rel)
            {
                *ignored_entries += 1;
                continue;
            }
            count_entry(&mut entry_count, opts.max_layer_entries, "host directory")?;
            let mut node = Node {
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: 0,
                rdev_minor: 0,
                body: NodeBody::Directory(BTreeMap::new()),
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            let child_idx = tree.alloc_node(node)?;
            stack.push(HostDirFrame {
                entries: read_host_dir_sorted(&path)?.into_iter(),
                rel: child_rel,
                node: child_idx,
                link: Some((dir_node_idx, name_bytes)),
            });
            continue;
        }

        if let Some(ig) = ignore
            && ig.is_ignored(&child_rel)
        {
            *ignored_entries += 1;
            continue;
        }

        count_entry(&mut entry_count, opts.max_layer_entries, "host directory")?;

        // Preserve hardlinks within the host directory tree on Unix.
        if let Some(key) = host_hardlink_key(&meta)
            && let Some(&existing_node) = hardlinks.get(&key)
        {
            tree.insert_entry(dir_node_idx, name_bytes, existing_node, 1)?;
            continue;
        }

        let node_idx = if file_type.is_symlink() {
            let target = os_str_to_bytes(fs::read_link(&path)?.as_os_str());
            let mut node = Node {
                kind: InodeKind::Symlink,
                mode: 0o777,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: 0,
                rdev_minor: 0,
                body: NodeBody::Symlink(target),
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else if file_type.is_file() {
            let content = read_host_file_content(
                tree,
                store,
                &path,
                meta.len(),
                opts,
                budget,
                &mut layer_bytes,
            )?;
            let mut node = Node {
                kind: InodeKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: 0,
                rdev_minor: 0,
                body: NodeBody::Regular(content),
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else if let Some((kind, major, minor)) = host_special_node(&meta) {
            let mut node = Node {
                kind,
                mode: 0o600,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: major,
                rdev_minor: minor,
                body: NodeBody::Special,
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else {
            // Skip Unix domain sockets or unsupported host filesystem entries.
            continue;
        };

        if let Some(key) = host_hardlink_key(&meta) {
            hardlinks.insert(key, node_idx);
        }
        tree.insert_entry(dir_node_idx, name_bytes, node_idx, 1)?;
    }

    Ok(())
}

pub(crate) fn read_host_file_content<S: BlobStore + ?Sized>(
    tree: &mut TreeState,
    store: &S,
    path: &Path,
    size: u64,
    opts: &IngestOptions,
    budget: &IngestBudget,
    layer_bytes: &mut u64,
) -> Result<FileContent, ImageError> {
    if layer_bytes.saturating_add(size) > opts.max_layer_uncompressed_bytes {
        return Err(ImageError::InvalidArchive(format!(
            "host directory is larger than the max_layer_uncompressed_bytes budget of {} bytes",
            opts.max_layer_uncompressed_bytes
        )));
    }
    if budget.total_bytes().saturating_add(size) > opts.max_total_uncompressed_bytes {
        return Err(ImageError::InvalidArchive(budget.total_message()));
    }
    let file = File::open(path)?;
    let mut reader = LimitedReader::layer_at(
        file,
        *layer_bytes,
        opts.max_layer_uncompressed_bytes,
        "a host directory",
        budget,
    );
    let content = tree
        .read_file(store, &mut reader, size, opts)
        .map_err(|e| budget.map_err(e))?;
    *layer_bytes = reader.bytes_read();
    Ok(content)
}

#[cfg(unix)]
pub(crate) fn os_str_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().to_vec()
}

#[cfg(not(unix))]
pub(crate) fn os_str_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
fn apply_host_meta(node: &mut Node, meta: &fs::Metadata) {
    use std::os::unix::fs::MetadataExt;
    node.mode = meta.mode() & MODE_PERM_MASK;
    node.uid = meta.uid();
    node.gid = meta.gid();
    node.mtime_sec = meta.mtime();
    node.mtime_nsec = u32::try_from(meta.mtime_nsec())
        .unwrap_or(0)
        .min(999_999_999);
}

#[cfg(not(unix))]
fn apply_host_meta(node: &mut Node, meta: &fs::Metadata) {
    if let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        node.mtime_sec = dur.as_secs() as i64;
        node.mtime_nsec = dur.subsec_nanos();
    }
}

#[cfg(unix)]
fn host_hardlink_key(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    if meta.nlink() > 1 {
        Some((meta.dev(), meta.ino()))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn host_hardlink_key(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn host_special_node(meta: &fs::Metadata) -> Option<(InodeKind, u32, u32)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let ft = meta.file_type();
    if ft.is_fifo() {
        Some((InodeKind::Fifo, 0, 0))
    } else if ft.is_char_device() {
        let (maj, min) = decode_rdev(meta.rdev());
        Some((InodeKind::CharDevice, maj, min))
    } else if ft.is_block_device() {
        let (maj, min) = decode_rdev(meta.rdev());
        Some((InodeKind::BlockDevice, maj, min))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn host_special_node(_meta: &fs::Metadata) -> Option<(InodeKind, u32, u32)> {
    None
}

#[cfg(target_os = "linux")]
fn decode_rdev(rdev: u64) -> (u32, u32) {
    let major = (((rdev >> 8) & 0x0fff) | ((rdev >> 32) & !0x0fff)) as u32;
    let minor = ((rdev & 0xff) | (((rdev >> 12) as u32 as u64) & !0xff)) as u32;
    (major, minor)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn decode_rdev(rdev: u64) -> (u32, u32) {
    let major = ((rdev >> 24) & 0xff) as u32;
    let minor = (rdev & 0x00ff_ffff) as u32;
    (major, minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_file_size_preserves_the_original_packing_decision() {
        let store = rvisor_blob::MemoryStore::new();
        let mut tree = TreeState::new(1);
        let opts = IngestOptions::default()
            .with_blob_cap(8)
            .with_small_file_threshold(4);
        let data = b"abcdefghij";
        let content = tree.read_file(&store, &mut &data[..], 2, &opts).unwrap();
        let FileContent::Stored { size, slices } = content else {
            panic!("grew past pack limit")
        };
        assert_eq!(size, 10);
        assert_eq!(slices, split_fixed(&store, data, 8).unwrap());

        let content = tree.read_file(&store, &mut &data[..3], 10, &opts).unwrap();
        assert!(matches!(content, FileContent::InMemory(bytes) if bytes.as_slice() == b"abc"));

        let cap = STREAM_SPILL_THRESHOLD as usize + 8;
        let opts = opts.with_small_file_threshold(cap).with_blob_cap(cap);
        let content = tree
            .read_file(&store, &mut &data[..], STREAM_SPILL_THRESHOLD + 1, &opts)
            .unwrap();
        let FileContent::Stored { slices, .. } = content else {
            panic!("advertised above the legacy streaming cutoff")
        };
        assert_eq!(slices, split_fixed(&store, data, cap).unwrap());
    }

    #[test]
    fn parses_pax_timestamps() {
        assert_eq!(parse_pax_timestamp("1700000000"), Some((1_700_000_000, 0)));
        assert_eq!(
            parse_pax_timestamp("1700000000.5"),
            Some((1_700_000_000, 500_000_000))
        );
        assert_eq!(
            parse_pax_timestamp("1700000000.000123456"),
            Some((1_700_000_000, 123_456))
        );
        assert_eq!(parse_pax_timestamp("-10.25"), Some((-11, 750_000_000)));
        assert_eq!(parse_pax_timestamp("-10"), Some((-10, 0)));
        assert_eq!(parse_pax_timestamp("invalid"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn decodes_linux_rdev() {
        // /dev/null is major 1, minor 3 => 0x0103
        assert_eq!(decode_rdev(0x0103), (1, 3));
        // High major/minor bits
        let maj = 0x12345u64;
        let min = 0x6789au64;
        let dev =
            ((maj & 0xfff) << 8) | ((maj & !0xfff) << 32) | (min & 0xff) | ((min & !0xff) << 12);
        assert_eq!(decode_rdev(dev), (maj as u32, min as u32));
    }

    #[test]
    fn ingest_rootfs_tar_profiled_matches_unprofiled_and_records_all_phases() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-image-profiled-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let tmp = TempDir(dir);

        let tar_path = tmp.0.join("corpus.tar");
        let spec = crate::corpus::CorpusSpec::parse("files-16", crate::corpus::DEFAULT_CORPUS_SEED)
            .expect("valid corpus spec");
        {
            let mut f = File::create(&tar_path).expect("create tar");
            spec.write_tar(&mut f).expect("write corpus tar");
        }

        for (label, budget_bytes) in [("in_memory", 256 * 1024 * 1024usize), ("spooled", 64usize)] {
            let opts = IngestOptions::default()
                .with_small_file_memory_budget(budget_bytes)
                .with_spool_dir(tmp.0.clone());

            let store_a = rvisor_blob::MemoryStore::new();
            let expected = ingest_rootfs_tar(
                &store_a,
                File::open(&tar_path).expect("open tar"),
                ImageConfig::default(),
                &opts,
            )
            .expect("unprofiled ingest");

            let store_b = rvisor_blob::MemoryStore::new();
            let (actual, profile) =
                ingest_rootfs_tar_profiled(&store_b, &tar_path, ImageConfig::default(), &opts)
                    .expect("profiled ingest");

            assert_eq!(
                actual, expected,
                "{label}: profiled ingest must match unprofiled result"
            );

            assert!(profile.size_of_node > 0);
            assert!(profile.size_of_dir_slot > 0);
            assert!(profile.size_of_file_content > 0);
            assert!(profile.size_of_blob_slice > 0);
            assert!(profile.size_of_resolved_extent > 0);
            assert!(profile.size_of_image_inode > 0);
            assert!(profile.size_of_image_dirent > 0);
            assert!(profile.size_of_image_extent > 0);

            let phase_names: Vec<&str> = profile.phases.iter().map(|p| p.phase).collect();
            assert_eq!(
                phase_names,
                vec![
                    "before_walk",
                    "after_walk",
                    "after_dfs",
                    "after_pack",
                    "after_index_tables",
                    "after_encode",
                ],
                "{label}: unexpected phase list"
            );

            let after_walk = &profile.phases[1].breakdown;
            assert!(after_walk.nodes_len > 0, "{label}: nodes_len");
            assert!(after_walk.nodes_vec_bytes > 0, "{label}: nodes_vec_bytes");
            assert!(after_walk.dir_count > 0, "{label}: dir_count");
            assert!(after_walk.dirent_count > 0, "{label}: dirent_count");
            assert!(
                after_walk.dir_name_heap_bytes > 0,
                "{label}: dir_name_heap_bytes"
            );
            assert!(
                after_walk.dir_btree_est_bytes > 0,
                "{label}: dir_btree_est_bytes"
            );
            assert!(after_walk.symlink_bytes > 0, "{label}: symlink_bytes");
            assert!(after_walk.xattr_bytes > 0, "{label}: xattr_bytes");
            if budget_bytes == 64 {
                assert!(after_walk.spooled_files > 0, "{label}: spooled_files");
                assert!(
                    after_walk.spooled_logical_bytes > 0,
                    "{label}: spooled_logical_bytes"
                );
                assert!(after_walk.spool_buf_bytes > 0, "{label}: spool_buf_bytes");
            } else {
                assert!(after_walk.in_memory_files > 0, "{label}: in_memory_files");
                assert!(
                    after_walk.in_memory_payload_bytes > 0,
                    "{label}: in_memory_payload_bytes"
                );
                assert_eq!(after_walk.spooled_files, 0, "{label}: spooled_files");
            }

            let after_dfs = &profile.phases[2].breakdown;
            assert!(after_dfs.dfs_node_to_ino_bytes > 0);
            assert!(after_dfs.dfs_ordered_nodes_bytes > 0);
            assert!(after_dfs.dfs_nlinks_bytes > 0);

            let after_pack = &profile.phases[3].breakdown;
            assert_eq!(after_pack.spool_buf_bytes, 0);
            assert_eq!(after_pack.in_memory_files, 0);
            assert_eq!(after_pack.in_memory_payload_bytes, 0);
            assert_eq!(after_pack.spooled_files, 0);
            assert_eq!(after_pack.small_dedupe_entries, 0);
            assert_eq!(after_pack.small_dedupe_bytes, 0);
            assert!(after_pack.small_file_runs_bytes > 0);
            assert!(after_pack.packed_runs_count > 0);
            assert!(after_pack.packed_runs_outer_bytes > 0);
            assert_eq!(after_pack.packed_runs_inner_bytes, 0);
            assert_eq!(after_pack.file_extents_count, 0);
            assert_eq!(after_pack.file_extents_outer_bytes, 0);
            assert_eq!(after_pack.file_extents_inner_bytes, 0);

            let after_index = &profile.phases[4].breakdown;
            assert!(after_index.nodes_len > 0);
            assert!(after_index.packed_runs_count > 0);
            assert!(after_index.index_inodes_bytes > 0);
            assert!(after_index.index_dirents_bytes > 0);
            assert!(after_index.index_extents_bytes > 0);
            assert!(after_index.index_string_pool_bytes > 0);
            assert!(after_index.index_string_intern_bytes > 0);
            assert!(after_index.index_refs_bytes > 0);
            assert!(after_index.index_ref_map_bytes > 0);
            assert!(after_index.index_xattrs_bytes > 0);
            assert_eq!(after_index.envelope_bytes, 0);

            let after_encode = &profile.phases[5].breakdown;
            assert_eq!(after_encode.nodes_len, 0);
            assert_eq!(after_encode.nodes_vec_bytes, 0);
            assert_eq!(after_encode.small_dedupe_entries, 0);
            assert_eq!(after_encode.packed_runs_count, 0);
            assert_eq!(after_encode.packed_runs_outer_bytes, 0);
            assert_eq!(after_encode.small_file_runs_bytes, 0);
            assert_eq!(after_encode.dfs_node_to_ino_bytes, 0);
            assert_eq!(after_encode.index_string_intern_bytes, 0);
            assert_eq!(after_encode.index_ref_map_bytes, 0);
            assert!(after_encode.index_inodes_bytes > 0);
            assert!(after_encode.envelope_bytes > 0);
        }
    }

    #[test]
    fn small_file_dedupe_matches_across_in_memory_and_spooled_storage() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-image-dedupe-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let tmp = TempDir(dir);

        let alpha = b"alpha-content-0123456789"; // 24 bytes
        let beta = b"beta--content-abcdefghij"; // 24 bytes
        let gamma = b"gamma-content-9876543210"; // 24 bytes
        let files: [(&str, &[u8]); 5] = [
            ("a_mem.txt", alpha),
            ("b_mem_dup.txt", alpha),
            ("c_spooled.txt", beta),
            ("d_spooled_dup.txt", beta),
            ("e_distinct.txt", gamma),
        ];

        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for (name, data) in files {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(EntryType::Regular);
                header.set_mode(0o644);
                header.set_size(data.len() as u64);
                header.set_cksum();
                builder
                    .append_data(&mut header, name, data)
                    .expect("append tar entry");
            }
            builder.finish().expect("finish tar");
        }

        // With a 4096-byte budget all five files remain in memory (both-in-mem dedup).
        let opts_in_mem = IngestOptions::default()
            .with_small_file_memory_budget(4096)
            .with_spool_dir(tmp.0.clone());
        let store_in_mem = rvisor_blob::MemoryStore::new();
        let res_in_mem = ingest_rootfs_tar(
            &store_in_mem,
            tar_bytes.as_slice(),
            ImageConfig::default(),
            &opts_in_mem,
        )
        .expect("in-memory ingest");

        // With a 32-byte budget only `a_mem.txt` (24 B) fits in memory; `b_mem_dup.txt` spills to
        // spool (in-mem + spooled dedup), and `c_spooled.txt` / `d_spooled_dup.txt` both spill
        // (both-spooled dedup).
        let opts_spooled = IngestOptions::default()
            .with_small_file_memory_budget(32)
            .with_spool_dir(tmp.0.clone());
        let store_spooled = rvisor_blob::MemoryStore::new();
        let res_spooled = ingest_rootfs_tar(
            &store_spooled,
            tar_bytes.as_slice(),
            ImageConfig::default(),
            &opts_spooled,
        )
        .expect("spooled ingest");

        assert_eq!(res_spooled, res_in_mem);
        assert_eq!(res_spooled.stats.file_count, 5);
        assert_eq!(res_spooled.stats.logical_bytes, (24 * 5) as u64);
        assert_eq!(res_spooled.stats.unique_blob_bytes, (24 * 3) as u64);

        for (store, res) in [(&store_in_mem, res_in_mem), (&store_spooled, res_spooled)] {
            let reader =
                crate::reader::ImageReader::load(store, &res.image_id).expect("load image");
            let ino_a = reader.resolve_path("/a_mem.txt").unwrap().unwrap();
            let ino_b = reader.resolve_path("/b_mem_dup.txt").unwrap().unwrap();
            let ino_c = reader.resolve_path("/c_spooled.txt").unwrap().unwrap();
            let ino_d = reader.resolve_path("/d_spooled_dup.txt").unwrap().unwrap();
            let ino_e = reader.resolve_path("/e_distinct.txt").unwrap().unwrap();

            let ext_a = reader.file_extents(ino_a).unwrap();
            let ext_b = reader.file_extents(ino_b).unwrap();
            let ext_c = reader.file_extents(ino_c).unwrap();
            let ext_d = reader.file_extents(ino_d).unwrap();
            let ext_e = reader.file_extents(ino_e).unwrap();

            assert_eq!(ext_a, ext_b, "in-mem and duplicate share exact extent");
            assert_eq!(ext_c, ext_d, "spooled and duplicate share exact extent");
            assert_ne!(ext_a, ext_c);
            assert_ne!(ext_a, ext_e);
            assert_ne!(ext_c, ext_e);

            assert_eq!(reader.read_file(store, ino_a).unwrap().as_slice(), alpha);
            assert_eq!(reader.read_file(store, ino_b).unwrap().as_slice(), alpha);
            assert_eq!(reader.read_file(store, ino_c).unwrap().as_slice(), beta);
            assert_eq!(reader.read_file(store, ino_d).unwrap().as_slice(), beta);
            assert_eq!(reader.read_file(store, ino_e).unwrap().as_slice(), gamma);
        }
    }

    #[test]
    fn small_file_deduper_handles_hash_collisions_and_caps_bucket_chain() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-image-collision-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let tmp = TempDir(dir);

        let mut spool = anonymous_spool(&tmp.0).expect("create anonymous spool");
        let p0 = b"payload-00000000";
        let p1 = b"payload-11111111";
        let p2 = b"payload-22222222";
        let p3 = b"payload-33333333";
        let p4 = b"payload-44444444";
        let p5 = b"payload-55555555";
        spool.write_all(p1).expect("write p1");
        spool.write_all(p3).expect("write p3");
        spool.write_all(p5).expect("write p5");
        spool.flush().expect("flush spool");

        const FORCED_HASH: u64 = 0xdead_beef_cafe_babe;
        let len = p0.len() as u32;

        let mut deduper = SmallFileDeduper::new();
        let mut packed: Vec<Vec<u8>> = Vec::new();
        let mut verify_scratch = Vec::new();

        fn push_run(packed: &mut Vec<Vec<u8>>, bytes: &[u8]) -> Result<u32, ImageError> {
            let id = packed.len() as u32;
            packed.push(bytes.to_vec());
            Ok(id)
        }

        // 1. Two distinct payloads with the same (hash, len) are never conflated.
        let run0 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::InMemory(Arc::new(p0.to_vec())),
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("insert p0");
        let run1 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::Spooled {
                    offset: 0,
                    bytes: p1,
                },
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("insert p1");
        assert_ne!(run0, run1);
        assert_eq!(packed[run0 as usize].as_slice(), p0);
        assert_eq!(packed[run1 as usize].as_slice(), p1);
        assert_eq!(deduper.bucket_len(FORCED_HASH, len), 2);

        // Fill the remaining two slots of the bounded collision chain (up to 4).
        let run2 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::InMemory(Arc::new(p2.to_vec())),
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("insert p2");
        let run3 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::Spooled {
                    offset: u64::from(len),
                    bytes: p3,
                },
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("insert p3");
        assert_eq!([run0, run1, run2, run3], [0, 1, 2, 3]);
        assert_eq!(
            deduper.bucket_len(FORCED_HASH, len),
            SMALL_DEDUPE_MAX_BUCKET_CHAIN
        );

        // 2. Duplicates of any of the first 4 colliding payloads match their exact run ID via
        //    byte-for-byte verification (across both InMemory and Spooled inputs).
        let dup0 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::Spooled {
                    offset: 0,
                    bytes: p0,
                },
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("dup p0");
        let dup1 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::InMemory(Arc::new(p1.to_vec())),
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("dup p1");
        let dup2 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::InMemory(Arc::new(p2.to_vec())),
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("dup p2");
        let dup3 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::Spooled {
                    offset: u64::from(len),
                    bytes: p3,
                },
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("dup p3");
        assert_eq!([dup0, dup1, dup2, dup3], [run0, run1, run2, run3]);
        assert_eq!(packed.len(), 4);

        // 3. A 5th+ distinct colliding payload is packed cleanly as its own run without growing
        //    the bucket past SMALL_DEDUPE_MAX_BUCKET_CHAIN (4).
        let run4 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::InMemory(Arc::new(p4.to_vec())),
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("insert p4");
        let run5 = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::Spooled {
                    offset: u64::from(len) * 2,
                    bytes: p5,
                },
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("insert p5");
        assert_eq!(run4, 4);
        assert_eq!(run5, 5);
        assert_eq!(packed[run4 as usize].as_slice(), p4);
        assert_eq!(packed[run5 as usize].as_slice(), p5);
        assert_eq!(
            deduper.bucket_len(FORCED_HASH, len),
            SMALL_DEDUPE_MAX_BUCKET_CHAIN
        );
        // Only the two unique InMemory entries stored in the bucket (p0, p2) are retained.
        assert_eq!(deduper.in_mem.len(), 2);

        // Re-inserting p4 (which was never added to the full bucket) packs its own run rather than
        // conflating with p0..p3 or expanding the bucket.
        let run4_again = deduper
            .dedupe_or_insert_with_hash(
                FORCED_HASH,
                SmallContentInput::InMemory(Arc::new(p4.to_vec())),
                Some(&mut spool),
                &mut verify_scratch,
                |b| push_run(&mut packed, b),
            )
            .expect("re-insert p4");
        assert_eq!(run4_again, 6);
        assert_eq!(packed[run4_again as usize].as_slice(), p4);
        assert_eq!(
            deduper.bucket_len(FORCED_HASH, len),
            SMALL_DEDUPE_MAX_BUCKET_CHAIN
        );
        assert_eq!(deduper.in_mem.len(), 2);
    }
}
