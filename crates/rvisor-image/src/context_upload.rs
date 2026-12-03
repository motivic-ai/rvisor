//! Build context upload library: per-file digest upload (`missing`, `put_files`, `commit`),
//! tar stream upload (`ingest_tar`), and committed context listing (`listing`).
//!
//! A context ID identifies the stored `RVIM` representation. Uploading the same tree through
//! the same transport with the same layout options reproduces its ID. [`commit`] and
//! [`ingest_tar`] preserve the same logical tree, including each file's bytes and all metadata
//! represented by the manifest. Their IDs can match or differ depending on the stored layout.
//!
//! # Canonical tree rules
//!
//! - Every entry is owned by `0:0` (`uid = 0, gid = 0`) with permission bits masked to
//!   [`MODE_PERM_MASK`] (`0o7777`) and `mtime_nsec = 0` (whole-second mtimes; fractional PAX
//!   `mtime` values in a tar archive are floored toward negative infinity to whole seconds, so
//!   e.g. `-10.25` becomes `-11`, matching POSIX `tv_sec`).
//! - Neither [`commit`] nor [`ingest_tar`] overrides the root directory: root (`ImageInodeId(1)`)
//!   always has `mode = 0o755`, `uid = 0`, `gid = 0`, `mtime_sec = 0`, `mtime_nsec = 0`. A `.`
//!   directory entry in a tar archive is ignored; a non-directory at `.` is refused.
//! - Any parent directory not explicitly named by an entry is synthesized with `mode = 0o755`
//!   and `mtime = 0`.
//! - Allowed kinds are regular files, directories, and symlinks. Hard links in a tar archive
//!   become separate regular files with the same content, mode, and mtime as their target.
//!   Devices, FIFOs, sockets, and other tar entry types are refused by name.
//! - Paths are relative, normalized, `/`-separated UTF-8 with no leading `/`, no `..`, no empty
//!   components, no NUL bytes, no duplicates, and no entry beneath a non-directory.
//!
//! # Default limits
//!
//! - [`MAX_MISSING_DIGESTS`]: 200,000 digests per [`missing`] call.
//! - [`MAX_CONTEXT_ENTRIES`]: 200,000 entries per [`commit`] or [`ingest_tar`] call.
//! - [`MAX_PUT_FILE_BYTES`]: 256 MiB maximum single file length in [`put_files`].
//! - [`MAX_PUT_FILES_TOTAL_BYTES`]: 2 GiB maximum total payload bytes per [`put_files`] call.
//! - [`MAX_PUT_FILES_COUNT`]: 200,000 maximum files per [`put_files`] call.
//! - Path component length: [`MAX_NAME_LEN`] (255 bytes); total path and symlink target length:
//!   [`MAX_PATH_LEN`] (4,095 bytes).
//! - Tar uncompressed bytes and total inodes are additionally bounded by [`IngestOptions`].

#[doc(hidden)]
pub mod layout;

use layout::{CommitMemo, ContextLayout};

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::{self, Read};
use std::rc::Rc;
#[cfg(test)]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobSlice, BlobStore, BlobTag, DEFAULT_LEAF_SIZE,
    Digest, HashAlgorithm, LeafManifest, ROOT_DOMAIN_PREFIX, hash_data,
};
use sha2::{Digest as _, Sha256};
use tar::{Archive, EntryType};

use crate::error::ImageError;
use crate::format::{
    ImageConfig, InodeKind, MAX_NAME_LEN, MAX_PATH_LEN, MODE_PERM_MASK, ROOT_INODE_ID,
};
use crate::ingest::{
    FileContent, IngestOptions, IngestResult, IngestStats, Node, NodeBody, ROOT_NODE_IDX,
    TreeState, check_image_path, check_symlink_target, parse_pax_timestamp_strict, read_full_chunk,
};
use crate::reader::ImageReader;

/// Maximum number of digests accepted in one [`missing`] call.
pub const MAX_MISSING_DIGESTS: usize = 200_000;

/// Maximum number of explicit entries accepted in one [`commit`] or [`ingest_tar`] call.
pub const MAX_CONTEXT_ENTRIES: usize = 200_000;

/// Maximum length in bytes of one file frame in [`put_files`] (256 MiB).
pub const MAX_PUT_FILE_BYTES: u32 = 256 * 1024 * 1024;

/// Maximum total file payload bytes accepted in one [`put_files`] call (2 GiB).
pub const MAX_PUT_FILES_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum number of file frames accepted in one [`put_files`] call.
pub const MAX_PUT_FILES_COUNT: usize = 200_000;

/// Leaf-aligned chunk size used when streaming regular files in [`listing`] (1 MiB = 16 leaves).
const LISTING_HASH_CHUNK: usize = 16 * DEFAULT_LEAF_SIZE as usize;

/// Construct the [`BlobId`] for a [`BlobClass::Data`] blob with `digest`.
pub const fn data_blob_id(digest: Digest) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        digest,
    )
}

/// Construct the [`BlobId`] for a [`BlobClass::Index`] blob with `digest`.
pub const fn index_blob_id(digest: Digest) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest,
    )
}

/// Limits and ingest options governing context upload operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextUploadOptions {
    /// Image packing, spooling and input limits used when constructing the context image.
    pub ingest: IngestOptions,
    /// Maximum number of digests accepted by [`missing`].
    pub max_missing_digests: usize,
    /// Maximum number of explicit entries accepted by [`commit`] and [`ingest_tar`].
    pub max_entries: usize,
    /// Maximum byte length of a single file in [`put_files`].
    pub max_file_bytes: u32,
    /// Maximum total payload bytes across all files in one [`put_files`] call.
    pub max_put_files_total_bytes: u64,
    /// Maximum number of files in one [`put_files`] call.
    pub max_put_files_count: usize,
}

impl Default for ContextUploadOptions {
    fn default() -> Self {
        Self {
            ingest: IngestOptions::default(),
            max_missing_digests: MAX_MISSING_DIGESTS,
            max_entries: MAX_CONTEXT_ENTRIES,
            max_file_bytes: MAX_PUT_FILE_BYTES,
            max_put_files_total_bytes: MAX_PUT_FILES_TOTAL_BYTES,
            max_put_files_count: MAX_PUT_FILES_COUNT,
        }
    }
}

/// Kind-specific metadata for a [`ContextEntry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContextEntryKind {
    /// Regular file whose content hashes (via [`rvisor_blob::hash_data`]) to `digest`.
    File { size: u64, digest: Digest },
    /// Directory.
    Directory,
    /// Symbolic link with UTF-8 `target`.
    Symlink { target: String },
}

/// One entry in a build context manifest or committed context listing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextEntry {
    /// Relative, normalized, `/`-separated UTF-8 path (e.g. `"src/lib.rs"`).
    pub path: String,
    /// POSIX permission and special bits (`0..=0o7777`).
    pub mode: u32,
    /// Modification time in whole seconds since the Unix epoch (zero nanoseconds).
    pub mtime: i64,
    /// Entry kind and kind-specific fields.
    pub kind: ContextEntryKind,
}

/// Summary returned by [`put_files`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PutFilesResult {
    /// Number of file frames read from the stream.
    pub stored: u64,
    /// Sum of payload byte lengths across all file frames in the stream.
    pub bytes: u64,
    /// Bytes newly written to the store (blobs not present before this call).
    pub store_put_bytes: u64,
}

/// Outcome of [`commit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommitResult {
    /// All referenced files were present; the context `RVIM` image was stored.
    Committed {
        context_id: BlobId,
        stats: IngestStats,
        store_put_bytes: u64,
    },
    /// One or more file digests were absent from the store; nothing was written.
    Missing(Vec<Digest>),
}

/// Outcome of [`ingest_tar`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TarContextResult {
    /// Content-addressed [`BlobId`] of the stored context `RVIM` image.
    pub context_id: BlobId,
    /// Filesystem ingestion statistics.
    pub stats: IngestStats,
    /// Bytes newly written to the store by this call.
    pub store_put_bytes: u64,
}

/// Errors returned by context upload operations.
#[derive(Debug)]
pub enum ContextUploadError {
    /// Malformed path, duplicate path, entry beneath non-directory, size mismatch, invalid
    /// hex/UTF-8, unsupported tar entry type, or truncated stream.
    InvalidInput(String),
    /// A configured entry, digest, file-size, total-byte, or inode limit was exceeded.
    LimitExceeded(String),
    /// Context blob was not found in the store.
    NotFound(BlobId),
    /// Underlying image codec or ingest error.
    Image(ImageError),
    /// Underlying blob store error.
    Blob(BlobError),
    /// I/O error while reading an input stream.
    Io(io::Error),
}

impl fmt::Display for ContextUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid context upload input: {msg}"),
            Self::LimitExceeded(msg) => write!(f, "context upload limit exceeded: {msg}"),
            Self::NotFound(id) => {
                write!(
                    f,
                    "context not found: {}",
                    rvisor_blob::hex_encode(&id.digest)
                )
            }
            Self::Image(err) => write!(f, "{err}"),
            Self::Blob(err) => write!(f, "blob store error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for ContextUploadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Image(err) => Some(err),
            Self::Blob(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<BlobError> for ContextUploadError {
    fn from(err: BlobError) -> Self {
        Self::Blob(err)
    }
}

impl From<ImageError> for ContextUploadError {
    fn from(err: ImageError) -> Self {
        match err {
            ImageError::Blob(b) => Self::Blob(b),
            ImageError::InvalidPath(msg) => Self::InvalidInput(msg),
            other => Self::Image(other),
        }
    }
}

/// [`BlobStore`] wrapper that skips redundant writes for blobs already present and counts
/// bytes newly written to `inner`.
pub struct CountingStore<'a, S: BlobStore + ?Sized> {
    inner: &'a S,
    new_bytes: AtomicU64,
}

impl<'a, S: BlobStore + ?Sized> CountingStore<'a, S> {
    /// Wrap `inner` with a zeroed byte counter.
    pub fn new(inner: &'a S) -> Self {
        Self {
            inner,
            new_bytes: AtomicU64::new(0),
        }
    }

    /// Return the total bytes newly written to `inner` through this wrapper.
    pub fn new_bytes(&self) -> u64 {
        self.new_bytes.load(Ordering::Relaxed)
    }
}

impl<S: BlobStore + ?Sized> BlobStore for CountingStore<'_, S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if let Some(meta) = self.inner.head(id)? {
            return Ok(meta);
        }
        let meta = self.inner.put(id, data)?;
        self.new_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        self.inner.get_range_into(id, offset, dst)
    }

    fn ranges_are_local(&self) -> bool {
        self.inner.ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.inner.store_leaf_manifest(id, manifest)
    }
}

/// Return those digests in `digests` for which `store` does not yet hold a [`BlobClass::Data`]
/// blob, preserving first-seen order and deduplicating repeated digests.
pub fn missing<S: BlobStore + ?Sized>(
    store: &S,
    digests: &[Digest],
    opts: &ContextUploadOptions,
) -> Result<Vec<Digest>, ContextUploadError> {
    if digests.len() > opts.max_missing_digests {
        return Err(ContextUploadError::LimitExceeded(format!(
            "missing request has {} digests, exceeding limit of {}",
            digests.len(),
            opts.max_missing_digests
        )));
    }

    let mut seen: HashSet<Digest> = HashSet::with_capacity(digests.len());
    let mut out = Vec::new();
    for &digest in digests {
        if !seen.insert(digest) {
            continue;
        }
        if store.head(&data_blob_id(digest))?.is_none() {
            out.push(digest);
        }
    }
    Ok(out)
}

/// Stream length-prefixed files (`u32` little-endian length followed by that many bytes, repeated
/// until EOF) into `store` as [`BlobClass::Data`] blobs keyed by the server-computed
/// [`rvisor_blob::hash_data`] digest.
///
/// Uploads strictly larger than [`IngestOptions::blob_cap`] also persist a [`LeafManifest`]
/// sidecar via [`BlobStore::store_leaf_manifest`] when supported by `store`.
///
/// Holds at most one file in memory at a time. A truncated frame or exceeded limit returns an
/// error immediately without storing the offending frame or reading anything after it.
pub fn put_files<S: BlobStore + ?Sized>(
    store: &S,
    mut reader: impl Read,
    opts: &ContextUploadOptions,
) -> Result<PutFilesResult, ContextUploadError> {
    let counting = CountingStore::new(store);
    let mut stored = 0u64;
    let mut bytes = 0u64;
    let mut buf: Vec<u8> = Vec::new();

    loop {
        let mut len_buf = [0u8; 4];
        let mut got = 0usize;
        while got < 4 {
            match reader.read(&mut len_buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ContextUploadError::Io(e)),
            }
        }
        if got == 0 {
            break;
        }
        if got < 4 {
            return Err(ContextUploadError::InvalidInput(format!(
                "truncated file length prefix in put_files stream (got {got} of 4 bytes)"
            )));
        }

        let file_len = u32::from_le_bytes(len_buf);
        if stored >= opts.max_put_files_count as u64 {
            return Err(ContextUploadError::LimitExceeded(format!(
                "put_files stream exceeds maximum file count of {}",
                opts.max_put_files_count
            )));
        }
        if file_len > opts.max_file_bytes {
            return Err(ContextUploadError::LimitExceeded(format!(
                "file length {file_len} bytes exceeds maximum single-file limit of {} bytes",
                opts.max_file_bytes
            )));
        }
        let next_total = bytes.checked_add(u64::from(file_len)).ok_or_else(|| {
            ContextUploadError::LimitExceeded("put_files total bytes overflow".into())
        })?;
        if next_total > opts.max_put_files_total_bytes {
            return Err(ContextUploadError::LimitExceeded(format!(
                "put_files total {next_total} bytes exceeds limit of {} bytes",
                opts.max_put_files_total_bytes
            )));
        }

        let target_len = file_len as usize;
        // Never retain a huge allocation from an earlier file, and never pre-allocate based on
        // an untrusted length before the bytes actually arrive.
        if buf.capacity() > 1024 * 1024 {
            buf = Vec::new();
        } else {
            buf.clear();
        }
        buf.reserve(target_len.min(64 * 1024));

        (&mut reader)
            .take(u64::from(file_len))
            .read_to_end(&mut buf)
            .map_err(ContextUploadError::Io)?;
        if buf.len() != target_len {
            return Err(ContextUploadError::InvalidInput(format!(
                "truncated file payload in put_files stream (expected {target_len} bytes, got {})",
                buf.len()
            )));
        }

        if buf.len() > opts.ingest.blob_cap {
            let (id, manifest) = LeafManifest::compute(BlobClass::Data, &buf, DEFAULT_LEAF_SIZE)?;
            counting.put(&id, &buf)?;
            counting.store_leaf_manifest(&id, &manifest)?;
        } else {
            let id = hash_data(&buf);
            counting.put(&id, &buf)?;
        }

        stored += 1;
        bytes = next_total;
    }

    Ok(PutFilesResult {
        stored,
        bytes,
        store_put_bytes: counting.new_bytes(),
    })
}

const DIGEST_LAYOUT: ContextLayout = ContextLayout::HybridDirectory;

/// A digest-upload receiver for one store and set of options. It remembers up to 64 committed
/// manifests. A memo hit checks upload lengths and pack existence and reads the verified index
/// without reading file data. On a manifest miss, unchanged directory packs can be reused.
/// The group memo retains at most twice [`MAX_CONTEXT_ENTRIES`] file slices in insertion order.
/// Missing indexes or packs are rebuilt. Concurrent callers can share the receiver.
pub struct ContextReceiver<S> {
    store: S,
    opts: ContextUploadOptions,
    memo: CommitMemo,
}

impl<S: BlobStore> ContextReceiver<S> {
    /// Start with empty manifest and group memos.
    pub fn new(store: S, opts: ContextUploadOptions) -> Self {
        Self {
            store,
            opts,
            memo: CommitMemo::default(),
        }
    }

    /// Store used for file uploads and committed images.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Options shared by uploads and commits to this receiver.
    pub fn options(&self) -> &ContextUploadOptions {
        &self.opts
    }

    /// Commit a digest manifest using the hybrid directory layout and validation of [`commit`].
    /// An unchanged manifest can reuse its verified index.
    pub fn commit(&self, entries: &[ContextEntry]) -> Result<CommitResult, ContextUploadError> {
        commit_impl(
            &self.store,
            entries,
            &self.opts,
            DIGEST_LAYOUT,
            Some(&self.memo),
        )
    }
}

/// Build and store a context `RVIM` image from an explicit manifest whose file contents are
/// already stored as [`BlobClass::Data`] blobs in `store`.
///
/// The hybrid directory layout packs small files by parent directory and references each
/// upload above the pack threshold (64 KiB by default) as one extent. Each call rereads the
/// small files and rebuilds the index, even for an unchanged manifest.
/// Keep a [`ContextReceiver`] across requests to reuse previous commits.
///
/// If any referenced file digest is missing from `store`, returns [`CommitResult::Missing`]
/// without writing anything to `store`. If any stored blob's length disagrees with the manifest
/// entry's `size`, returns [`ContextUploadError::InvalidInput`].
pub fn commit<S: BlobStore + ?Sized>(
    store: &S,
    entries: &[ContextEntry],
    opts: &ContextUploadOptions,
) -> Result<CommitResult, ContextUploadError> {
    commit_impl(store, entries, opts, DIGEST_LAYOUT, None)
}

fn commit_impl<S: BlobStore + ?Sized>(
    store: &S,
    entries: &[ContextEntry],
    opts: &ContextUploadOptions,
    layout: ContextLayout,
    memo: Option<&CommitMemo>,
) -> Result<CommitResult, ContextUploadError> {
    opts.ingest.validate()?;
    if entries.len() > opts.max_entries {
        return Err(ContextUploadError::LimitExceeded(format!(
            "manifest has {} entries, exceeding limit of {}",
            entries.len(),
            opts.max_entries
        )));
    }
    if entries.len() as u64 > opts.ingest.max_layer_entries {
        return Err(ContextUploadError::LimitExceeded(format!(
            "manifest has {} entries, exceeding max_layer_entries budget of {}",
            entries.len(),
            opts.ingest.max_layer_entries
        )));
    }

    let max_bytes = opts
        .ingest
        .max_layer_uncompressed_bytes
        .min(opts.ingest.max_total_uncompressed_bytes);
    let mut total_file_bytes = 0u64;
    let mut prepared: BTreeMap<String, PreparedEntry> = BTreeMap::new();

    for entry in entries {
        validate_context_path(&entry.path)?;
        let kind = match &entry.kind {
            ContextEntryKind::Directory => PreparedKind::Directory,
            ContextEntryKind::Symlink { target } => {
                validate_symlink_target(target)?;
                PreparedKind::Symlink(target.as_bytes().to_vec())
            }
            ContextEntryKind::File { size, digest } => {
                if *size > i64::MAX as u64 {
                    return Err(ContextUploadError::InvalidInput(format!(
                        "file {:?} size {} exceeds i64::MAX",
                        entry.path, size
                    )));
                }
                total_file_bytes = total_file_bytes.checked_add(*size).ok_or_else(|| {
                    ContextUploadError::LimitExceeded("total context file bytes overflow".into())
                })?;
                if total_file_bytes > max_bytes {
                    return Err(ContextUploadError::LimitExceeded(format!(
                        "context file bytes ({total_file_bytes}) exceed budget of {max_bytes} bytes"
                    )));
                }
                PreparedKind::File(FileContent::DataBlob {
                    size: *size,
                    blob_id: data_blob_id(*digest),
                })
            }
        };

        let prep = PreparedEntry {
            mode: entry.mode & MODE_PERM_MASK,
            mtime_sec: entry.mtime,
            kind,
        };
        if prepared.insert(entry.path.clone(), prep).is_some() {
            return Err(ContextUploadError::InvalidInput(format!(
                "duplicate path {:?} in context manifest",
                entry.path
            )));
        }
    }

    // Validate parent-child invariants and inode budget before consulting or writing the store.
    let implicit_dirs = collect_and_validate_parents(&prepared, opts.ingest.max_total_inodes)?;

    // Verify all referenced file blobs exist and match declared sizes before writing anything.
    let mut head_cache: HashMap<Digest, Option<u64>> = HashMap::new();
    let mut missing_set: HashSet<Digest> = HashSet::new();
    let mut missing_digests: Vec<Digest> = Vec::new();

    for (path, entry) in &prepared {
        let PreparedKind::File(FileContent::DataBlob { size, blob_id }) = &entry.kind else {
            continue;
        };
        let digest = blob_id.digest;
        let stored_size = if let Some(&cached) = head_cache.get(&digest) {
            cached
        } else {
            let s = store.head(blob_id)?.map(|m| m.size);
            head_cache.insert(digest, s);
            s
        };
        match stored_size {
            None => {
                if missing_set.insert(digest) {
                    missing_digests.push(digest);
                }
            }
            Some(actual_size) if actual_size != *size => {
                return Err(ContextUploadError::InvalidInput(format!(
                    "size mismatch for {path:?}: manifest declares {size} bytes, which does not match stored blob"
                )));
            }
            Some(_) => {}
        }
    }

    if !missing_digests.is_empty() {
        return Ok(CommitResult::Missing(missing_digests));
    }

    let key = memo.map(|_| layout::manifest_digest(&prepared));
    if let (Some(key), Some(memo)) = (key, memo)
        && let Some(hit) = memo.lookup(store, key, &head_cache)?
    {
        return Ok(CommitResult::Committed {
            context_id: hit.image_id,
            stats: hit.stats,
            store_put_bytes: 0,
        });
    }

    let counting = CountingStore::new(store);
    layout.prepare(&counting, &mut prepared, &opts.ingest, memo)?;
    let res = build_and_finalize_context(
        &counting,
        TreeState::new(opts.ingest.max_total_inodes),
        prepared,
        implicit_dirs,
        &opts.ingest,
    )?;
    if let (Some(key), Some(memo)) = (key, memo) {
        memo.insert(key, res);
    }
    Ok(CommitResult::Committed {
        context_id: res.image_id,
        stats: res.stats,
        store_put_bytes: counting.new_bytes(),
    })
}

/// Build and store a context `RVIM` image from an already-decompressed tar stream.
/// Tar ingest packs small files in path order and reads larger files in chunks bounded by
/// [`IngestOptions::blob_cap`] (8 MiB by default), writing one extent per chunk.
pub fn ingest_tar<S: BlobStore + ?Sized>(
    store: &S,
    tar_reader: impl Read,
    opts: &ContextUploadOptions,
) -> Result<TarContextResult, ContextUploadError> {
    opts.ingest.validate()?;

    let max_bytes = opts
        .ingest
        .max_layer_uncompressed_bytes
        .min(opts.ingest.max_total_uncompressed_bytes);
    let tripped = Rc::new(Cell::new(false));
    let bounded = TarLimitReader {
        inner: tar_reader,
        read: 0,
        limit: max_bytes,
        tripped: Rc::clone(&tripped),
    };

    let map_tar_io = |err: io::Error| -> ContextUploadError {
        if tripped.get() {
            ContextUploadError::LimitExceeded(format!(
                "tar stream exceeds uncompressed byte limit of {max_bytes} bytes"
            ))
        } else {
            ContextUploadError::InvalidInput(format!("invalid or truncated tar stream: {err}"))
        }
    };

    let counting = CountingStore::new(store);
    let mut tree = TreeState::new(opts.ingest.max_total_inodes);

    let mut prepared: BTreeMap<String, PreparedEntry> = BTreeMap::new();
    let mut entry_count = 0u64;
    let mut total_file_bytes = 0u64;
    let mut archive = Archive::new(bounded);

    for entry_res in archive.entries().map_err(&map_tar_io)? {
        let mut entry = entry_res.map_err(&map_tar_io)?;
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
        let Some(path) = normalize_tar_path(&raw_path, entry_type == EntryType::Directory)? else {
            // Root `.` directory entry: ignored so root keeps mode 0o755, mtime 0.
            continue;
        };

        // Bound entry and inode counts before reading file bytes or expanding hard links.
        entry_count += 1;
        if entry_count > opts.max_entries as u64 {
            return Err(ContextUploadError::LimitExceeded(format!(
                "tar archive exceeds maximum entry count of {}",
                opts.max_entries
            )));
        }
        if entry_count > opts.ingest.max_layer_entries {
            return Err(ContextUploadError::LimitExceeded(format!(
                "tar archive exceeds max_layer_entries budget of {}",
                opts.ingest.max_layer_entries
            )));
        }
        if prepared.contains_key(&path) {
            return Err(ContextUploadError::InvalidInput(format!(
                "duplicate path {path:?} in tar archive"
            )));
        }
        if 1u64.saturating_add(entry_count) > u64::from(opts.ingest.max_total_inodes) {
            return Err(ContextUploadError::LimitExceeded(format!(
                "tar archive exceeds max_total_inodes budget of {}",
                opts.ingest.max_total_inodes
            )));
        }

        let (mode, mtime_sec) = extract_context_tar_meta(&mut entry, &path)?;

        let prep = match entry_type {
            EntryType::Directory => PreparedEntry {
                mode,
                mtime_sec,
                kind: PreparedKind::Directory,
            },
            EntryType::Regular | EntryType::Continuous => {
                let declared_size = entry.size();
                if declared_size > i64::MAX as u64 {
                    return Err(ContextUploadError::InvalidInput(format!(
                        "tar entry {path:?} size {declared_size} exceeds i64::MAX"
                    )));
                }
                total_file_bytes =
                    total_file_bytes.checked_add(declared_size).ok_or_else(|| {
                        ContextUploadError::LimitExceeded(
                            "total context file bytes overflow".into(),
                        )
                    })?;
                if total_file_bytes > max_bytes {
                    return Err(ContextUploadError::LimitExceeded(format!(
                        "context file bytes ({total_file_bytes}) exceed budget of {max_bytes} bytes"
                    )));
                }
                let content = read_context_tar_file(
                    &counting,
                    &mut entry,
                    declared_size,
                    &mut tree,
                    &opts.ingest,
                )
                .map_err(|e| match e {
                    ContextUploadError::Io(io_err) => map_tar_io(io_err),
                    other => other,
                })?;
                PreparedEntry {
                    mode,
                    mtime_sec,
                    kind: PreparedKind::File(content),
                }
            }
            EntryType::Symlink => {
                let target_raw = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ContextUploadError::InvalidInput(format!(
                            "tar symlink entry {path:?} is missing link target"
                        ))
                    })?
                    .into_owned();
                let target_str = std::str::from_utf8(&target_raw).map_err(|_| {
                    ContextUploadError::InvalidInput(format!(
                        "tar symlink entry {path:?} has non-UTF-8 target"
                    ))
                })?;
                validate_symlink_target(target_str)?;
                PreparedEntry {
                    mode,
                    mtime_sec,
                    kind: PreparedKind::Symlink(target_raw),
                }
            }
            EntryType::Link => {
                let link_raw = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ContextUploadError::InvalidInput(format!(
                            "tar hardlink entry {path:?} is missing link target"
                        ))
                    })?
                    .into_owned();
                let Some(target_path) = normalize_tar_path(&link_raw, false)? else {
                    return Err(ContextUploadError::InvalidInput(format!(
                        "tar hardlink entry {path:?} targets root directory"
                    )));
                };
                let target = prepared.get(&target_path).ok_or_else(|| {
                    ContextUploadError::InvalidInput(format!(
                        "tar hardlink entry {path:?} target {target_path:?} does not exist"
                    ))
                })?;
                let PreparedKind::File(content) = &target.kind else {
                    return Err(ContextUploadError::InvalidInput(format!(
                        "tar hardlink entry {path:?} target {target_path:?} is not a regular file"
                    )));
                };
                total_file_bytes =
                    total_file_bytes
                        .checked_add(content.size())
                        .ok_or_else(|| {
                            ContextUploadError::LimitExceeded(
                                "total context file bytes overflow".into(),
                            )
                        })?;
                if total_file_bytes > max_bytes {
                    return Err(ContextUploadError::LimitExceeded(format!(
                        "context file bytes ({total_file_bytes}) exceed budget of {max_bytes} bytes"
                    )));
                }
                PreparedEntry {
                    mode: target.mode,
                    mtime_sec: target.mtime_sec,
                    kind: PreparedKind::File(content.clone()),
                }
            }
            EntryType::Char => {
                return Err(ContextUploadError::InvalidInput(format!(
                    "unsupported tar entry {path:?}: character device"
                )));
            }
            EntryType::Block => {
                return Err(ContextUploadError::InvalidInput(format!(
                    "unsupported tar entry {path:?}: block device"
                )));
            }
            EntryType::Fifo => {
                return Err(ContextUploadError::InvalidInput(format!(
                    "unsupported tar entry {path:?}: fifo"
                )));
            }
            other => {
                return Err(ContextUploadError::InvalidInput(format!(
                    "unsupported tar entry {path:?}: {other:?}"
                )));
            }
        };

        if prepared.insert(path.clone(), prep).is_some() {
            return Err(ContextUploadError::InvalidInput(format!(
                "duplicate path {path:?} in tar archive"
            )));
        }
    }

    // Drain any trailing tar EOF zero-blocks so the full stream is checked against `max_bytes`
    // and underlying framed transports (such as HTTP keep-alive) reach EOF cleanly.
    let mut remainder = archive.into_inner();
    io::copy(&mut remainder, &mut io::sink()).map_err(&map_tar_io)?;

    let implicit_dirs = collect_and_validate_parents(&prepared, opts.ingest.max_total_inodes)?;
    let res = build_and_finalize_context(&counting, tree, prepared, implicit_dirs, &opts.ingest)?;
    Ok(TarContextResult {
        context_id: res.image_id,
        stats: res.stats,
        store_put_bytes: counting.new_bytes(),
    })
}

/// Return all non-root entries of a committed context `RVIM` image, sorted lexicographically by
/// path, with each regular file's `Sha256Leaf` digest computed from its bytes as stored.
///
/// Refuses non-context / non-`ImageIndex` blobs with [`ContextUploadError::NotFound`] and
/// enforces the entry-count, path-length (`MAX_PATH_LEN`), and cumulative file-byte limits in
/// `opts` with [`ContextUploadError::LimitExceeded`].
pub fn listing<S: BlobStore + ?Sized>(
    store: &S,
    context_id: &BlobId,
    opts: &ContextUploadOptions,
) -> Result<Vec<ContextEntry>, ContextUploadError> {
    opts.ingest.validate()?;
    let max_entries = usize::try_from(opts.ingest.max_layer_entries)
        .unwrap_or(usize::MAX)
        .min(opts.max_entries);
    let max_bytes = opts
        .ingest
        .max_layer_uncompressed_bytes
        .min(opts.ingest.max_total_uncompressed_bytes);

    let reader = match ImageReader::load(store, context_id) {
        Ok(r) => r,
        Err(
            ImageError::Blob(
                BlobError::NotFound(_)
                | BlobError::InvalidBlobClass { .. }
                | BlobError::InvalidMagic { .. }
                | BlobError::BufferTooShort { .. }
                | BlobError::InvalidDiscriminant { .. }
                | BlobError::InvalidFormat(_),
            )
            | ImageError::UnexpectedIndexKind(_)
            | ImageError::InvalidMagic { .. },
        ) => {
            return Err(ContextUploadError::NotFound(*context_id));
        }
        Err(e) => return Err(e.into()),
    };

    let mut entries = Vec::new();
    let mut stack = Vec::new();
    let mut total_hashed_bytes = 0u64;
    push_listing_children(&reader, ROOT_INODE_ID, "", 0, max_entries, &mut stack)?;

    while let Some((ino, path)) = stack.pop() {
        let inode = reader.getattr(ino)?;
        let mode = inode.mode & MODE_PERM_MASK;
        let mtime = inode.mtime_sec;
        let kind = match inode.kind {
            InodeKind::Directory => {
                // `entries.len() + 1` accounts for this directory itself before pushing its kids.
                push_listing_children(
                    &reader,
                    ino,
                    &path,
                    entries.len() + 1,
                    max_entries,
                    &mut stack,
                )?;
                ContextEntryKind::Directory
            }
            InodeKind::Symlink => {
                let raw = reader.readlink(ino)?;
                if raw.len() > MAX_PATH_LEN {
                    return Err(ContextUploadError::LimitExceeded(format!(
                        "context symlink {path:?} target length {} exceeds MAX_PATH_LEN ({MAX_PATH_LEN})",
                        raw.len()
                    )));
                }
                let target = std::str::from_utf8(raw)
                    .map_err(|_| {
                        ContextUploadError::InvalidInput(format!(
                            "context symlink {path:?} has non-UTF-8 target"
                        ))
                    })?
                    .to_owned();
                ContextEntryKind::Symlink { target }
            }
            InodeKind::Regular => {
                // Charge full logical file size (including any sparse / extent-less ranges)
                // against the byte budget before hashing so huge extent-less files cannot spin CPU.
                let next_bytes = total_hashed_bytes.checked_add(inode.size).ok_or_else(|| {
                    ContextUploadError::LimitExceeded("context listing file bytes overflow".into())
                })?;
                if next_bytes > max_bytes {
                    return Err(ContextUploadError::LimitExceeded(format!(
                        "context listing file bytes ({next_bytes}) exceed budget of {max_bytes} bytes"
                    )));
                }
                total_hashed_bytes = next_bytes;
                let digest = hash_stored_file_data(store, &reader, ino, inode.size)?;
                ContextEntryKind::File {
                    size: inode.size,
                    digest,
                }
            }
            other => {
                return Err(ContextUploadError::InvalidInput(format!(
                    "context entry {path:?} has unsupported inode kind {other:?}"
                )));
            }
        };
        entries.push(ContextEntry {
            path,
            mode,
            mtime,
            kind,
        });
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Shared Context Tree Core
// ---------------------------------------------------------------------------

enum PreparedKind {
    Directory,
    Symlink(Vec<u8>),
    File(FileContent),
}

struct PreparedEntry {
    mode: u32,
    mtime_sec: i64,
    kind: PreparedKind,
}

impl PreparedEntry {
    fn is_dir(&self) -> bool {
        matches!(self.kind, PreparedKind::Directory)
    }

    fn default_dir() -> Self {
        Self {
            mode: 0o755,
            mtime_sec: 0,
            kind: PreparedKind::Directory,
        }
    }
}

/// Validate that no entry lies beneath a non-directory, collect all missing parent directories
/// that must be synthesized, and verify the resulting total inode count fits in `max_inodes`.
fn collect_and_validate_parents(
    prepared: &BTreeMap<String, PreparedEntry>,
    max_inodes: u32,
) -> Result<BTreeSet<String>, ContextUploadError> {
    let max_inodes_usize = max_inodes as usize;
    let base_inodes = 1usize.saturating_add(prepared.len());
    if base_inodes > max_inodes_usize {
        return Err(ContextUploadError::LimitExceeded(format!(
            "context tree requires at least {base_inodes} inodes (including root), exceeding max_total_inodes budget of {max_inodes}"
        )));
    }

    let mut implicit_dirs: BTreeSet<String> = BTreeSet::new();

    for path in prepared.keys() {
        let mut cursor = path.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if let Some(existing) = prepared.get(parent) {
                if !existing.is_dir() {
                    return Err(ContextUploadError::InvalidInput(format!(
                        "path {path:?} lies beneath non-directory {parent:?}"
                    )));
                }
                // `parent` is itself in `prepared`, so its own ancestors are checked by the
                // outer loop.
                break;
            }
            if !implicit_dirs.insert(parent.to_owned()) {
                // Already inserted along with its ancestors.
                break;
            }
            let total_inodes = base_inodes.saturating_add(implicit_dirs.len());
            if total_inodes > max_inodes_usize {
                return Err(ContextUploadError::LimitExceeded(format!(
                    "context tree requires at least {total_inodes} inodes (including root and parent directories), exceeding max_total_inodes budget of {max_inodes}"
                )));
            }
            cursor = parent;
        }
    }

    Ok(implicit_dirs)
}

/// Shared canonical tree builder and `RVIM` finalizer used by both [`commit`] and
/// [`ingest_tar`].
fn build_and_finalize_context<S: BlobStore + ?Sized>(
    store: &S,
    mut tree: TreeState,
    mut prepared: BTreeMap<String, PreparedEntry>,
    implicit_dirs: BTreeSet<String>,
    opts: &IngestOptions,
) -> Result<IngestResult, ContextUploadError> {
    for dir in implicit_dirs {
        prepared.insert(dir, PreparedEntry::default_dir());
    }

    let mut dir_nodes: HashMap<String, usize> = HashMap::new();
    dir_nodes.insert(String::new(), ROOT_NODE_IDX);

    // Partition into directories (sorted by ascending depth so every parent exists before its
    // child) and non-directories.
    let mut dirs: Vec<(usize, String, PreparedEntry)> = Vec::new();
    let mut leaves: Vec<(String, PreparedEntry)> = Vec::new();

    for (path, entry) in prepared {
        if entry.is_dir() {
            let depth = path.bytes().filter(|&b| b == b'/').count();
            dirs.push((depth, path, entry));
        } else {
            leaves.push((path, entry));
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    for (_, path, entry) in dirs {
        let (parent_path, name) = split_parent_name(&path);
        let parent_idx = dir_nodes[parent_path];
        let dir_idx = tree.alloc_node(Node {
            kind: InodeKind::Directory,
            mode: entry.mode,
            uid: 0,
            gid: 0,
            mtime_sec: entry.mtime_sec,
            mtime_nsec: 0,
            rdev_major: 0,
            rdev_minor: 0,
            body: NodeBody::Directory(BTreeMap::new()),
            xattrs: Vec::new(),
        })?;
        tree.insert_entry(parent_idx, name.as_bytes().to_vec(), dir_idx, 1)?;
        dir_nodes.insert(path, dir_idx);
    }

    for (path, entry) in leaves {
        let (parent_path, name) = split_parent_name(&path);
        let parent_idx = dir_nodes[parent_path];
        let (kind, body) = match entry.kind {
            PreparedKind::File(content) => (InodeKind::Regular, NodeBody::Regular(content)),
            PreparedKind::Symlink(target) => (InodeKind::Symlink, NodeBody::Symlink(target)),
            PreparedKind::Directory => unreachable!("directories were inserted in the first pass"),
        };
        let node_idx = tree.alloc_node(Node {
            kind,
            mode: entry.mode,
            uid: 0,
            gid: 0,
            mtime_sec: entry.mtime_sec,
            mtime_nsec: 0,
            rdev_major: 0,
            rdev_minor: 0,
            body,
            xattrs: Vec::new(),
        })?;
        tree.insert_entry(parent_idx, name.as_bytes().to_vec(), node_idx, 1)?;
    }

    Ok(tree.finalize(store, ImageConfig::default(), 1, opts)?)
}

fn split_parent_name(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", path),
    }
}

// ---------------------------------------------------------------------------
// Path, Tar, and Digest Helpers
// ---------------------------------------------------------------------------

/// Validate a strict, normalized, relative, `/`-separated UTF-8 context path.
pub(crate) fn validate_context_path(path: &str) -> Result<(), ContextUploadError> {
    if path.is_empty() {
        return Err(ContextUploadError::InvalidInput(
            "context path must not be empty".into(),
        ));
    }
    if path.starts_with('/') {
        return Err(ContextUploadError::InvalidInput(format!(
            "absolute path {path:?} is not allowed in a build context"
        )));
    }
    if path.ends_with('/') {
        return Err(ContextUploadError::InvalidInput(format!(
            "path {path:?} must not have a trailing '/'"
        )));
    }
    if path.as_bytes().contains(&0) {
        return Err(ContextUploadError::InvalidInput(
            "context path must not contain NUL bytes".into(),
        ));
    }

    let mut total_len = 0usize;
    for comp in path.split('/') {
        if comp.is_empty() {
            return Err(ContextUploadError::InvalidInput(format!(
                "path {path:?} contains an empty component"
            )));
        }
        if comp == "." {
            return Err(ContextUploadError::InvalidInput(format!(
                "path {path:?} contains unnormalized '.' component"
            )));
        }
        if comp == ".." {
            return Err(ContextUploadError::InvalidInput(format!(
                "path {path:?} contains forbidden '..' component"
            )));
        }
        if comp.len() > MAX_NAME_LEN {
            return Err(ContextUploadError::InvalidInput(format!(
                "path component in {path:?} exceeds MAX_NAME_LEN ({MAX_NAME_LEN} bytes)"
            )));
        }
        total_len += 1 + comp.len();
        if total_len > MAX_PATH_LEN {
            return Err(ContextUploadError::InvalidInput(format!(
                "path length exceeds MAX_PATH_LEN ({MAX_PATH_LEN} bytes)"
            )));
        }
    }

    // Cross-check with the crate's existing image path validator.
    check_image_path(path.split('/').map(str::as_bytes))?;
    Ok(())
}

/// Normalize a raw tar header path into a strict context path, or return `Ok(None)` when a tar
/// directory entry refers to the root directory (`.` or `./`).
fn normalize_tar_path(raw: &[u8], is_dir: bool) -> Result<Option<String>, ContextUploadError> {
    if raw.len() > MAX_PATH_LEN + 16 {
        return Err(ContextUploadError::InvalidInput(format!(
            "tar entry path exceeds maximum length ({MAX_PATH_LEN} bytes)"
        )));
    }
    if raw.contains(&0) {
        return Err(ContextUploadError::InvalidInput(
            "tar entry path contains NUL byte".into(),
        ));
    }
    let s = std::str::from_utf8(raw).map_err(|_| {
        ContextUploadError::InvalidInput("tar entry path is not valid UTF-8".into())
    })?;
    if s.starts_with('/') {
        return Err(ContextUploadError::InvalidInput(format!(
            "absolute path {s:?} is not allowed in a build context tar"
        )));
    }

    let mut trimmed = s;
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    if trimmed.is_empty() || trimmed == "." {
        if is_dir {
            return Ok(None);
        }
        return Err(ContextUploadError::InvalidInput(format!(
            "non-directory tar entry at root path {s:?}"
        )));
    }
    if is_dir && let Some(without_slash) = trimmed.strip_suffix('/') {
        trimmed = without_slash;
    }

    validate_context_path(trimmed)?;
    Ok(Some(trimmed.to_owned()))
}

fn validate_symlink_target(target: &str) -> Result<(), ContextUploadError> {
    if target.is_empty() {
        return Err(ContextUploadError::InvalidInput(
            "symlink target must not be empty".into(),
        ));
    }
    if target.as_bytes().contains(&0) {
        return Err(ContextUploadError::InvalidInput(
            "symlink target must not contain NUL bytes".into(),
        ));
    }
    check_symlink_target(target.as_bytes())?;
    Ok(())
}

fn extract_context_tar_meta<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &str,
) -> Result<(u32, i64), ContextUploadError> {
    let header = entry.header();
    let mode = header.mode().map_err(|e| {
        ContextUploadError::InvalidInput(format!("tar entry {path:?} has invalid mode field: {e}"))
    })? & MODE_PERM_MASK;
    let mut mtime_sec = header.mtime().map_err(|e| {
        ContextUploadError::InvalidInput(format!("tar entry {path:?} has invalid mtime field: {e}"))
    })? as i64;

    if let Some(exts) = entry.pax_extensions().map_err(|e| {
        ContextUploadError::InvalidInput(format!(
            "tar entry {path:?} has invalid PAX extensions: {e}"
        ))
    })? {
        for ext_res in exts {
            let ext = ext_res.map_err(|e| {
                ContextUploadError::InvalidInput(format!(
                    "tar entry {path:?} has malformed PAX extension: {e}"
                ))
            })?;
            if ext.key_bytes() == b"mtime" {
                let val = ext.value().map_err(|_| {
                    ContextUploadError::InvalidInput(format!(
                        "tar entry {path:?} has non-UTF-8 PAX mtime"
                    ))
                })?;
                let (sec, _nsec) = parse_pax_timestamp_strict(val).ok_or_else(|| {
                    ContextUploadError::InvalidInput(format!(
                        "tar entry {path:?} has invalid PAX mtime {val:?}"
                    ))
                })?;
                mtime_sec = sec;
            }
        }
    }

    Ok((mode, mtime_sec))
}

fn read_context_tar_file<S: BlobStore + ?Sized, R: Read>(
    store: &S,
    entry: &mut tar::Entry<'_, R>,
    declared_size: u64,
    tree: &mut TreeState,
    opts: &IngestOptions,
) -> Result<FileContent, ContextUploadError> {
    let blob_cap = opts.blob_cap;
    if declared_size <= opts.pack_limit() as u64 {
        let mut bytes = Vec::with_capacity((declared_size as usize).min(64 * 1024));
        entry
            .read_to_end(&mut bytes)
            .map_err(ContextUploadError::Io)?;
        if bytes.len() as u64 != declared_size {
            return Err(ContextUploadError::InvalidInput(format!(
                "truncated tar file entry (expected {declared_size} bytes, got {})",
                bytes.len()
            )));
        }
        return Ok(tree.keep_small(bytes.into(), opts)?);
    }

    let mut slices = Vec::new();
    let mut total_read = 0u64;
    let buf_len = usize::try_from(declared_size)
        .unwrap_or(blob_cap)
        .min(blob_cap);
    let mut buf = vec![0u8; buf_len];
    loop {
        let filled = read_full_chunk(entry, &mut buf).map_err(ContextUploadError::Io)?;
        if filled == 0 {
            break;
        }
        let (blob_id, _) = store.put_data(&buf[..filled])?;
        slices.push(BlobSlice {
            blob_id,
            offset: 0,
            len: filled as u32,
        });
        total_read += filled as u64;
    }
    if total_read != declared_size {
        return Err(ContextUploadError::InvalidInput(format!(
            "truncated tar file entry (expected {declared_size} bytes, got {total_read})"
        )));
    }
    Ok(FileContent::Stored {
        size: total_read,
        slices,
    })
}

struct TarLimitReader<R> {
    inner: R,
    read: u64,
    limit: u64,
    tripped: Rc<Cell<bool>>,
}

impl<R: Read> Read for TarLimitReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let allowed = self.limit.saturating_sub(self.read);
        if allowed == 0 {
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            self.tripped.set(true);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "tar stream exceeded uncompressed byte limit",
            ));
        }
        let want = buf
            .len()
            .min(usize::try_from(allowed).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        self.read += n as u64;
        Ok(n)
    }
}

fn push_listing_children(
    reader: &ImageReader,
    dir_ino: crate::format::ImageInodeId,
    prefix: &str,
    entries_so_far: usize,
    max_entries: usize,
    stack: &mut Vec<(crate::format::ImageInodeId, String)>,
) -> Result<(), ContextUploadError> {
    let start = stack.len();
    for entry in reader.readdir(dir_ino)? {
        let discovered = entries_so_far.saturating_add(stack.len()).saturating_add(1);
        if discovered > max_entries {
            return Err(ContextUploadError::LimitExceeded(format!(
                "context listing exceeds maximum entry count of {max_entries}"
            )));
        }
        let name = entry.name_str().ok_or_else(|| {
            ContextUploadError::InvalidInput(format!(
                "context directory entry under {prefix:?} is not valid UTF-8"
            ))
        })?;
        if name.len() > MAX_NAME_LEN {
            return Err(ContextUploadError::LimitExceeded(format!(
                "context entry name length {} exceeds MAX_NAME_LEN ({MAX_NAME_LEN})",
                name.len()
            )));
        }
        let rel_len = if prefix.is_empty() {
            name.len()
        } else {
            prefix.len().saturating_add(1).saturating_add(name.len())
        };
        if 1usize.saturating_add(rel_len) > MAX_PATH_LEN {
            return Err(ContextUploadError::LimitExceeded(format!(
                "context path length {} exceeds MAX_PATH_LEN ({MAX_PATH_LEN})",
                1usize.saturating_add(rel_len)
            )));
        }
        let rel = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        stack.push((entry.inode, rel));
    }
    stack[start..].reverse();
    Ok(())
}

/// Stream a stored regular file in leaf-aligned chunks and compute its `Sha256Leaf` root digest
/// matching [`rvisor_blob::hash_data`].
fn hash_stored_file_data<S: BlobStore + ?Sized>(
    store: &S,
    reader: &ImageReader,
    ino: crate::format::ImageInodeId,
    size: u64,
) -> Result<Digest, ContextUploadError> {
    let mut root = Sha256::new();
    root.update(ROOT_DOMAIN_PREFIX);
    root.update([BlobClass::Data as u8]);
    root.update(DEFAULT_LEAF_SIZE.to_le_bytes());
    root.update(size.to_le_bytes());

    let mut offset = 0u64;
    let leaf_size = DEFAULT_LEAF_SIZE as usize;
    while offset < size {
        let chunk = reader.read_file_range(store, ino, offset, LISTING_HASH_CHUNK)?;
        if chunk.is_empty() {
            return Err(ContextUploadError::InvalidInput(format!(
                "unexpected EOF while reading stored inode {ino} at offset {offset}/{size}"
            )));
        }
        for leaf in chunk.chunks(leaf_size) {
            let leaf_digest = Sha256::digest(leaf);
            root.update(leaf_digest);
        }
        offset += chunk.len() as u64;
    }

    Ok(root.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hybrid_layout_leaves_a_file_too_long_for_one_extent_to_the_chunker() {
        let big = || {
            BTreeMap::from([(
                "big".to_string(),
                PreparedEntry {
                    mode: 0o644,
                    mtime_sec: 0,
                    kind: PreparedKind::File(FileContent::DataBlob {
                        size: u64::from(u32::MAX) + 1,
                        blob_id: hash_data(b""),
                    }),
                },
            )])
        };
        let store = rvisor_blob::MemoryStore::new();
        let opts = IngestOptions::default();

        let mut entries = big();
        ContextLayout::HybridDirectory
            .prepare(&store, &mut entries, &opts, None)
            .unwrap();
        assert!(matches!(
            entries["big"].kind,
            PreparedKind::File(FileContent::DataBlob { .. })
        ));
        assert!(
            ContextLayout::Direct
                .prepare(&store, &mut big(), &opts, None)
                .is_err()
        );
    }

    #[test]
    fn strict_pax_timestamp_edge_cases() {
        assert_eq!(parse_pax_timestamp_strict("0"), Some((0, 0)));
        assert_eq!(parse_pax_timestamp_strict("-0"), Some((0, 0)));
        assert_eq!(parse_pax_timestamp_strict("-0.0"), Some((0, 0)));
        assert_eq!(parse_pax_timestamp_strict("-0.25"), Some((-1, 750_000_000)));
        assert_eq!(
            parse_pax_timestamp_strict("-10.25"),
            Some((-11, 750_000_000))
        );
        assert_eq!(parse_pax_timestamp_strict("-10.000"), Some((-10, 0)));
        assert_eq!(
            parse_pax_timestamp_strict("-10.0000000001"),
            Some((-11, 999_999_999))
        );
        assert_eq!(
            parse_pax_timestamp_strict("-9223372036854775808"),
            Some((i64::MIN, 0))
        );
        assert_eq!(
            parse_pax_timestamp_strict("-9223372036854775808.000"),
            Some((i64::MIN, 0))
        );
        assert_eq!(
            parse_pax_timestamp_strict("-9223372036854775807.5"),
            Some((i64::MIN, 500_000_000))
        );
        assert_eq!(
            parse_pax_timestamp_strict("9223372036854775807"),
            Some((i64::MAX, 0))
        );
        assert_eq!(
            parse_pax_timestamp_strict("+1700000042.987654321"),
            Some((1_700_000_042, 987_654_321))
        );

        for bad in [
            "",
            " 10",
            "10 ",
            "not-a-timestamp",
            "10.",
            ".5",
            "--1",
            "-+1",
            "10.1.2",
            "9223372036854775808",
            "-9223372036854775808.1",
            "-9223372036854775809",
        ] {
            assert_eq!(
                parse_pax_timestamp_strict(bad),
                None,
                "expected None for {bad:?}"
            );
        }
    }

    #[test]
    fn file_content_in_memory_clone_shares_allocation() {
        let content = FileContent::InMemory(Arc::new(vec![0x5a; 4096]));
        let cloned = content.clone();
        match (&content, &cloned) {
            (FileContent::InMemory(a), FileContent::InMemory(b)) => {
                assert!(Arc::ptr_eq(a, b));
            }
            _ => panic!("expected InMemory"),
        }
    }
}
