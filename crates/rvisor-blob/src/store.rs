//! [`BlobStore`] abstraction and atomic [`LocalDirStore`] implementation.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::UNIX_EPOCH;

#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};

use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm};

use crate::DEFAULT_LEAF_SIZE;
use crate::envelope::{ColdBootSpec, IndexEnvelope};
use crate::error::BlobError;
use crate::frame::{FRAMED_MAGIC, decode_framed_header};
use crate::hash::{LeafManifest, hash_blob_with_leaf_size, hash_data, hash_index};
use crate::key::{format_key, hex_decode_32, hex_encode};

const LOCK_DIR: &str = "locks";
const OPEN_FILES_CAP: usize = 128;

/// Metadata reported for a stored blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlobMeta {
    /// Stored byte length.
    pub size: u64,
    /// Last write timestamp in milliseconds since Unix epoch.
    pub last_written_unix_ms: u64,
    /// Opaque storage version identifier used for conditional GC deletion.
    pub version_id: Option<String>,
}

/// Content-addressed blob store abstraction.
pub trait BlobStore: Send + Sync {
    /// Store `data` under `id` atomically.
    ///
    /// Repeated puts of an existing blob are idempotent and refresh `last_written_unix_ms`
    /// and `version_id` so concurrent garbage collection observes fresh writes.
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError>;

    /// Read the full stored bytes for `id`.
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError>;

    /// Read `len` bytes starting at `offset` from `id`, failing with [`BlobError::OutOfBounds`]
    /// if `offset + len` exceeds the blob's size.
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError>;

    /// [`Self::get_range`] of `dst.len()` bytes straight into `dst`.
    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        let bytes = self.get_range(id, offset, dst.len())?;
        if bytes.len() != dst.len() {
            return Err(BlobError::Io(io::Error::new(
                ErrorKind::UnexpectedEof,
                format!(
                    "short range read: expected {} bytes, got {}",
                    dst.len(),
                    bytes.len()
                ),
            )));
        }
        dst.copy_from_slice(&bytes);
        Ok(())
    }

    /// Whether range reads are reads of local files (the host page cache), cheap enough for
    /// a caller to repeat instead of caching the bytes itself.
    fn ranges_are_local(&self) -> bool {
        false
    }

    /// Query metadata for `id`, returning `Ok(None)` if absent.
    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError>;

    /// Delete `id`, optionally conditioned on `expected_version`.
    ///
    /// Returns `Ok(true)` if deleted, `Ok(false)` if not found, or
    /// `Err(BlobError::VersionMismatch)` if `expected_version` is `Some(v)` and does not
    /// match the currently stored version.
    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError>;

    /// List blobs stored in `class` (or both classes when `class` is `None`).
    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError>;

    /// Persist a [`LeafManifest`] sidecar beside `id` when supported by the backend.
    ///
    /// Backends that do not store sidecars ignore the hint and return `Ok(())`.
    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        let _ = (id, manifest);
        Ok(())
    }

    /// Hash `data` as a [`BlobClass::Data`] blob under [`DEFAULT_LEAF_SIZE`] and store it.
    fn put_data(&self, data: &[u8]) -> Result<(BlobId, BlobMeta), BlobError> {
        let id = hash_data(data);
        let meta = self.put(&id, data)?;
        Ok((id, meta))
    }

    /// Encode `env`, hash it as a [`BlobClass::Index`] blob under [`DEFAULT_LEAF_SIZE`],
    /// and store it.
    fn put_index(&self, env: &IndexEnvelope) -> Result<(BlobId, BlobMeta), BlobError> {
        let bytes = env.encode()?;
        let id = hash_index(&bytes);
        let meta = self.put(&id, &bytes)?;
        Ok((id, meta))
    }

    /// Fetch, verify, and decode an [`IndexEnvelope`] blob.
    fn get_index(&self, id: &BlobId) -> Result<IndexEnvelope, BlobError> {
        let _alg = id.tag.algorithm()?;
        let actual_class = id.tag.class();
        if actual_class != BlobClass::Index {
            return Err(BlobError::InvalidBlobClass {
                expected: BlobClass::Index,
                actual: actual_class,
            });
        }
        let bytes = self.get_verified(id)?;
        IndexEnvelope::decode(&bytes)
    }

    /// Encode `spec` as an [`IndexKind::Spec`](crate::IndexKind::Spec) index blob and store it.
    fn put_cold_boot_spec(&self, spec: &ColdBootSpec) -> Result<(BlobId, BlobMeta), BlobError> {
        let env = spec.to_envelope()?;
        self.put_index(&env)
    }

    /// Fetch, verify, and decode a [`ColdBootSpec`] index blob.
    fn get_cold_boot_spec(&self, id: &BlobId) -> Result<ColdBootSpec, BlobError> {
        let env = self.get_index(id)?;
        ColdBootSpec::from_envelope(&env)
    }

    /// Read `id` and verify its bytes match `id` under [`DEFAULT_LEAF_SIZE`].
    fn get_verified(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_verified_with_leaf_size(id, DEFAULT_LEAF_SIZE)
    }

    /// Read `id` and verify its bytes match `id` under an explicit `leaf_size`.
    fn get_verified_with_leaf_size(
        &self,
        id: &BlobId,
        leaf_size: u32,
    ) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let data = self.get(id)?;
        let actual = hash_blob_with_leaf_size(id.tag.class(), &data, leaf_size)?;
        if actual != *id {
            return Err(BlobError::BlobIdMismatch {
                expected: *id,
                actual,
            });
        }
        Ok(data)
    }

    /// Verify `data` hashes to `id` under `leaf_size` before storing it.
    fn put_verified(
        &self,
        id: &BlobId,
        data: &[u8],
        leaf_size: u32,
    ) -> Result<BlobMeta, BlobError> {
        let _alg = id.tag.algorithm()?;
        let actual = hash_blob_with_leaf_size(id.tag.class(), data, leaf_size)?;
        if actual != *id {
            return Err(BlobError::BlobIdMismatch {
                expected: *id,
                actual,
            });
        }
        self.put(id, data)
    }
}

impl<S: BlobStore + ?Sized> BlobStore for Arc<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        (**self).put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        (**self).get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        (**self).get_range(id, offset, len)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        (**self).get_range_into(id, offset, dst)
    }

    fn ranges_are_local(&self) -> bool {
        (**self).ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        (**self).head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        (**self).delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        (**self).list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        (**self).store_leaf_manifest(id, manifest)
    }
}

impl<S: BlobStore + ?Sized> BlobStore for Box<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        (**self).put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        (**self).get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        (**self).get_range(id, offset, len)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        (**self).get_range_into(id, offset, dst)
    }

    fn ranges_are_local(&self) -> bool {
        (**self).ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        (**self).head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        (**self).delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        (**self).list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        (**self).store_leaf_manifest(id, manifest)
    }
}

/// RAII cleanup guard ensuring temporary staging files are removed on any error or panic.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Local filesystem [`BlobStore`] backed by `<root>/d/<64-hex>` and `<root>/i/<64-hex>`.
///
/// Writes go to unique `.tmp-<pid>-<seq>` files in the same subdirectory and are committed
/// via atomic `rename(2)` so concurrent readers never observe truncated blobs. Per-stripe
/// advisory file locks under `<root>/locks/<00..ff>` (256 stripes, keyed by `id.digest[0]`)
/// serialize conditional deletes against rewrites of the same [`BlobId`] across threads,
/// store instances, and processes with zero persistent lock file descriptors.
/// Range reads keep up to `OPEN_FILES_CAP` blob files open (blobs are immutable once
/// renamed in); `put` and `delete` through this store drop the cached file, while a file
/// removed behind the store's back stays readable through it until evicted.
pub struct LocalDirStore {
    root: PathBuf,
    open_files: RwLock<HashMap<BlobId, Arc<(File, u64)>>>,
    /// Bumped under `open_files.write()` after every `put`/`delete` so a concurrent
    /// `range_file` miss that opened an older inode never inserts a stale entry.
    open_files_gen: AtomicU64,
}

impl fmt::Debug for LocalDirStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalDirStore")
            .field("root", &self.root)
            .finish()
    }
}

impl LocalDirStore {
    /// Return the directories that [`Self::open`] creates for blob and lock files.
    pub fn write_dirs(root: &Path) -> [PathBuf; 3] {
        [
            root.join(BlobClass::Data.key_prefix()),
            root.join(BlobClass::Index.key_prefix()),
            root.join(LOCK_DIR),
        ]
    }

    /// Open (or initialize) a local directory blob store at `root`, creating `<root>/d`,
    /// `<root>/i`, and `<root>/locks`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, BlobError> {
        let root = root.as_ref().to_path_buf();
        for dir in Self::write_dirs(&root) {
            fs::create_dir_all(dir)?;
        }
        Ok(Self {
            root,
            open_files: RwLock::default(),
            open_files_gen: AtomicU64::new(0),
        })
    }

    /// Return the store's root directory path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the on-disk path for `id` (`<root>/d/<64-hex>` or `<root>/i/<64-hex>`).
    pub fn blob_path(&self, id: &BlobId) -> Result<PathBuf, BlobError> {
        let key = format_key(id)?;
        Ok(self.root.join(key))
    }

    /// Open the stored blob file for `id` read-only. The store writes regular files only:
    /// anything else at the path is an error that names the key, and the open does not wait
    /// for a FIFO's writer.
    pub fn open_file(&self, id: &BlobId) -> Result<File, BlobError> {
        let key = format_key(id)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        let file = options
            .open(self.root.join(&key))
            .map_err(|err| match err.kind() {
                ErrorKind::NotFound => BlobError::NotFound(*id),
                // A socket, for one, cannot be opened at all.
                kind => BlobError::Io(io::Error::new(kind, format!("blob {key}: {err}"))),
            })?;
        if !file.metadata()?.is_file() {
            return Err(BlobError::Io(io::Error::new(
                ErrorKind::InvalidInput,
                format!("blob {key} is not a regular file"),
            )));
        }
        Ok(file)
    }

    /// Store a verified [`LeafManifest`] sidecar under `<root>/lm/` atomically.
    pub fn put_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        manifest.verify_id(id)?;
        let lm_dir = self.root.join("lm");
        fs::create_dir_all(&lm_dir)?;
        let final_path = self.leaf_manifest_path(id)?;
        let encoded = manifest.encode();
        let lock_path = self.stripe_lock_path(id);
        let _ = write_atomic(&lm_dir, &final_path, &encoded, Some(&lock_path))?;
        Ok(())
    }

    /// Load and verify the [`LeafManifest`] for `id`.
    ///
    /// Reads `<root>/lm/` when present; otherwise falls back to computing the manifest from
    /// the stored blob file (supporting both raw [`DEFAULT_LEAF_SIZE`] blobs and `RVFB` framed
    /// blobs) and verifying it against `id`.
    pub fn get_leaf_manifest(&self, id: &BlobId) -> Result<LeafManifest, BlobError> {
        let _alg = id.tag.algorithm()?;
        let lm_path = self.leaf_manifest_path(id)?;
        match fs::read(&lm_path) {
            Ok(bytes) => {
                let manifest = LeafManifest::decode(&bytes)?;
                manifest.verify_id(id)?;
                return Ok(manifest);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(BlobError::Io(err)),
        }

        let raw = self.get(id)?;
        let (computed_id, manifest) =
            LeafManifest::compute(id.tag.class(), &raw, DEFAULT_LEAF_SIZE)?;
        if computed_id == *id {
            return Ok(manifest);
        }

        if raw.starts_with(&FRAMED_MAGIC)
            && let Ok(header) = decode_framed_header(&raw)
            && header.manifest.verify_id(id).is_ok()
        {
            return Ok(header.manifest);
        }

        Err(BlobError::BlobIdMismatch {
            expected: *id,
            actual: computed_id,
        })
    }

    fn leaf_manifest_path(&self, id: &BlobId) -> Result<PathBuf, BlobError> {
        let _alg = id.tag.algorithm()?;
        let name = format!(
            "{}-{}.lm",
            id.tag.class().key_prefix(),
            hex_encode(&id.digest)
        );
        Ok(self.root.join("lm").join(name))
    }

    /// The open blob file for `id` and its length, from the cache when present.
    fn range_file(&self, id: &BlobId) -> Result<Arc<(File, u64)>, BlobError> {
        if cfg!(unix)
            && let Some(f) = self.open_files_read().get(id)
        {
            return Ok(Arc::clone(f));
        }
        let epoch = self.open_files_gen.load(Ordering::Acquire);
        let file = self.open_file(id)?;
        let len = file.metadata()?.len();
        let entry = Arc::new((file, len));
        if cfg!(unix) {
            let mut files = self.open_files.write().unwrap_or_else(|e| e.into_inner());
            if self.open_files_gen.load(Ordering::Acquire) == epoch {
                if files.len() >= OPEN_FILES_CAP {
                    files.clear();
                }
                files.insert(*id, Arc::clone(&entry));
            }
        }
        Ok(entry)
    }

    fn open_files_read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<BlobId, Arc<(File, u64)>>> {
        self.open_files.read().unwrap_or_else(|e| e.into_inner())
    }

    fn forget_open_file(&self, id: &BlobId) {
        let mut files = self.open_files.write().unwrap_or_else(|e| e.into_inner());
        self.open_files_gen.fetch_add(1, Ordering::AcqRel);
        files.remove(id);
    }

    fn stripe_lock_path(&self, id: &BlobId) -> PathBuf {
        self.root
            .join(LOCK_DIR)
            .join(format!("{:02x}", id.digest[0]))
    }

    fn lock_stripe(&self, id: &BlobId) -> Result<File, BlobError> {
        acquire_stripe_lock(&self.stripe_lock_path(id))
    }
}

fn acquire_stripe_lock(path: &Path) -> Result<File, BlobError> {
    // The store never makes a link here, and creating through one writes outside the store.
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(BlobError::Io(io::Error::new(
            ErrorKind::InvalidInput,
            format!("stripe lock {} is a symbolic link", path.display()),
        )));
    }
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    loop {
        match file.lock() {
            Ok(()) => return Ok(file),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(BlobError::Io(err)),
        }
    }
}

impl BlobStore for LocalDirStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let final_path = self.blob_path(id)?;
        let parent = final_path
            .parent()
            .expect("blob_path always includes class subdirectory");
        let lock_path = self.stripe_lock_path(id);
        let meta = write_atomic(parent, &final_path, data, Some(&lock_path));
        self.forget_open_file(id);
        meta
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let mut data = Vec::new();
        io::Read::read_to_end(&mut self.open_file(id)?, &mut data)?;
        Ok(data)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let file = self.range_file(id)?;
        let (file, total) = (&file.0, file.1);
        let len_u64 = len as u64;
        if offset.checked_add(len_u64).is_none_or(|end| end > total) {
            return Err(BlobError::OutOfBounds {
                offset,
                len: len_u64,
                total,
            });
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; len];
        read_exact_at_offset(file, &mut buf, offset)?;
        Ok(buf)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        let file = self.range_file(id)?;
        let (file, total) = (&file.0, file.1);
        let len = dst.len() as u64;
        if offset.checked_add(len).is_none_or(|end| end > total) {
            return Err(BlobError::OutOfBounds { offset, len, total });
        }
        if dst.is_empty() {
            return Ok(());
        }
        read_exact_at_offset(file, dst, offset)?;
        Ok(())
    }

    fn ranges_are_local(&self) -> bool {
        true
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        let path = self.blob_path(id)?;
        match fs::metadata(&path) {
            Ok(meta) => Ok(Some(metadata_to_blob_meta(&meta)?)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(BlobError::Io(err)),
        }
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let final_path = self.blob_path(id)?;
        let lm_path = self.leaf_manifest_path(id)?;
        let _guard = self.lock_stripe(id)?;

        if let Some(expected) = expected_version {
            let meta = match fs::metadata(&final_path) {
                Ok(m) => metadata_to_blob_meta(&m)?,
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
                Err(err) => return Err(BlobError::Io(err)),
            };
            if meta.version_id.as_deref() != Some(expected) {
                return Err(BlobError::VersionMismatch {
                    id: *id,
                    expected: expected.to_owned(),
                    actual: meta.version_id,
                });
            }
        }
        #[cfg(test)]
        tests::after_version_check();

        match fs::remove_file(&final_path) {
            Ok(()) => {
                self.forget_open_file(id);
                let _ = fs::remove_file(&lm_path);
                Ok(true)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                self.forget_open_file(id);
                Ok(false)
            }
            Err(err) => Err(BlobError::Io(err)),
        }
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let classes: &[BlobClass] = match class {
            Some(BlobClass::Data) => &[BlobClass::Data],
            Some(BlobClass::Index) => &[BlobClass::Index],
            None => &[BlobClass::Data, BlobClass::Index],
        };

        let mut out = Vec::new();
        for &cls in classes {
            let dir = self.root.join(cls.key_prefix());
            let entries = match fs::read_dir(&dir) {
                Ok(e) => e,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(BlobError::Io(err)),
            };
            for entry in entries {
                let entry = entry?;
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                if name.starts_with(".tmp-") {
                    continue;
                }
                let Ok(digest) = hex_decode_32(name) else {
                    continue;
                };
                let meta = match fs::metadata(entry.path()) {
                    Ok(m) if m.is_file() => metadata_to_blob_meta(&m)?,
                    Ok(_) => continue,
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => return Err(BlobError::Io(err)),
                };
                let id = BlobId::new(BlobTag::new(HashAlgorithm::Sha256Leaf, cls), digest);
                out.push((id, meta));
            }
        }

        out.sort_by_key(|(id, _)| *id);
        Ok(out)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.put_leaf_manifest(id, manifest)
    }
}

fn write_atomic(
    dir: &Path,
    final_path: &Path,
    data: &[u8],
    rename_lock_path: Option<&Path>,
) -> Result<BlobMeta, BlobError> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();

    let (mut file, tmp_path, mut guard) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                let guard = TempFileGuard::new(tmp_path.clone());
                break (file, tmp_path, guard);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(BlobError::Io(err)),
        }
    };

    file.write_all(data)?;
    file.flush()?;
    let meta = metadata_to_blob_meta(&file.metadata()?)?;
    drop(file);

    let _lock_guard = rename_lock_path.map(acquire_stripe_lock).transpose()?;
    fs::rename(&tmp_path, final_path)?;
    guard.disarm();
    Ok(meta)
}

fn metadata_to_blob_meta(meta: &Metadata) -> Result<BlobMeta, BlobError> {
    let size = meta.len();
    let dur = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let last_written_unix_ms = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX);
    let mtime_ns = dur.as_nanos();
    #[cfg(unix)]
    let ino = meta.ino();
    #[cfg(not(unix))]
    let ino = 0u64;
    Ok(BlobMeta {
        size,
        last_written_unix_ms,
        version_id: Some(format!("{mtime_ns}-{ino}")),
    })
}

#[cfg(unix)]
fn read_exact_at_offset(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn read_exact_at_offset(mut file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::{Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::*;

    thread_local! {
        static AFTER_VERSION_CHECK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    pub(super) fn after_version_check() {
        if let Some(hook) = AFTER_VERSION_CHECK.with(|h| h.borrow_mut().take()) {
            hook();
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-blob-store-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_blob_path_that_is_not_a_regular_file_is_refused_without_waiting() {
        let dir = TempDir::new("kind");
        let store = Arc::new(LocalDirStore::open(&dir.0).unwrap());
        let data = b"a blob";
        let id = hash_data(data);
        store.put(&id, data).unwrap();
        let path = store.blob_path(&id).unwrap();
        let key = format_key(&id).unwrap();
        let names_key = |res: Result<(), BlobError>, kind: ErrorKind| {
            matches!(res, Err(BlobError::Io(err))
                if err.to_string().contains(&key) && err.kind() == kind)
        };

        fs::remove_file(&path).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        let (done_tx, done_rx) = mpsc::channel();
        let reader = {
            let store = Arc::clone(&store);
            thread::spawn(move || {
                let got = [
                    store.get(&id).map(drop),
                    store.get_range(&id, 0, 1).map(drop),
                    store.get_range_into(&id, 0, &mut [0]),
                    store.open_file(&id).map(drop),
                ];
                let _ = done_tx.send(());
                got
            })
        };
        // A reader that panicked hangs up and is joined below; one held in an open is left
        // behind when the assertion fails.
        let waited = matches!(
            done_rx.recv_timeout(Duration::from_secs(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        assert!(!waited, "a read waited on a FIFO");
        let got = reader.join().unwrap();
        assert!(
            got.into_iter()
                .all(|res| names_key(res, ErrorKind::InvalidInput))
        );

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(names_key(store.get(&id).map(drop), ErrorKind::InvalidInput));

        // A socket cannot be opened; the error is the system's, with the key. It is bound
        // under a short name, since a socket's path has a small limit.
        fs::remove_dir(&path).unwrap();
        let short = dir.0.join("s");
        let _socket = std::os::unix::net::UnixListener::bind(&short).unwrap();
        fs::rename(&short, &path).unwrap();
        let system = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap_err()
            .kind();
        assert!(names_key(store.get(&id).map(drop), system));
        assert!(names_key(store.get_range(&id, 0, 1).map(drop), system));
    }

    #[test]
    fn conditional_delete_is_atomic_against_put_from_another_instance() {
        let dir = TempDir::new("cond-delete");
        let collector = LocalDirStore::open(&dir.0).unwrap();
        let writer = Arc::new(LocalDirStore::open(&dir.0).unwrap());
        let data: &'static [u8] = b"re-put after the sweep judged the old copy dead";
        let id = hash_data(data);
        let judged = collector.put(&id, data).unwrap().version_id.unwrap();

        let put_slot: Arc<Mutex<Option<JoinHandle<BlobMeta>>>> = Arc::default();
        let slot = Arc::clone(&put_slot);
        AFTER_VERSION_CHECK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let (done_tx, done_rx) = mpsc::channel();
                let handle = thread::spawn(move || {
                    let meta = writer.put(&id, data).unwrap();
                    let _ = done_tx.send(());
                    meta
                });
                // On a store whose delete is atomic the put waits for the delete; give a
                // non-atomic one time to land its rename in the window.
                let _ = done_rx.recv_timeout(Duration::from_millis(300));
                *slot.lock().unwrap() = Some(handle);
            }));
        });

        assert!(collector.delete(&id, Some(&judged)).unwrap());
        let put_meta = put_slot.lock().unwrap().take().unwrap().join().unwrap();
        let present = collector.head(&id).unwrap();
        assert_eq!(
            present.and_then(|m| m.version_id),
            put_meta.version_id,
            "a put that returned OK was deleted by a delete conditioned on the older copy"
        );
        assert_eq!(collector.get(&id).unwrap(), data);
    }

    #[test]
    fn store_leaf_manifest_persists_verified_sidecar_on_local_dir_store() {
        let dir = TempDir::new("store-leaf-manifest");
        let store = LocalDirStore::open(&dir.0).unwrap();
        let data = vec![0xab; 2 * DEFAULT_LEAF_SIZE as usize + 17];
        let (id, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();

        // Store only the sidecar via the BlobStore trait method (without putting the blob),
        // proving get_leaf_manifest reads the persisted sidecar rather than hashing the blob.
        BlobStore::store_leaf_manifest(&store, &id, &manifest).unwrap();
        assert!(store.leaf_manifest_path(&id).unwrap().is_file());
        let loaded = store.get_leaf_manifest(&id).unwrap();
        assert_eq!(loaded, manifest);
        loaded.verify_id(&id).unwrap();

        let wrong_id = hash_data(b"mismatched");
        assert!(matches!(
            BlobStore::store_leaf_manifest(&store, &wrong_id, &manifest),
            Err(BlobError::BlobIdMismatch { .. })
        ));

        let concrete = Arc::new(LocalDirStore::open(dir.0.join("dyn")).unwrap());
        let dyn_store: Arc<dyn BlobStore> = Arc::clone(&concrete) as Arc<dyn BlobStore>;
        dyn_store.store_leaf_manifest(&id, &manifest).unwrap();
        assert!(concrete.leaf_manifest_path(&id).unwrap().is_file());
        assert_eq!(concrete.get_leaf_manifest(&id).unwrap(), manifest);
    }

    #[test]
    fn store_leaf_manifest_persists_verified_sidecar_on_memory_store_and_dyn_arc() {
        let mem = Arc::new(crate::tiered::MemoryStore::new());
        let data = vec![0xcd; 3 * DEFAULT_LEAF_SIZE as usize];
        let (id, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();

        assert!(matches!(
            mem.get_leaf_manifest(&id),
            Err(BlobError::NotFound(_))
        ));

        let dyn_store: Arc<dyn BlobStore> = Arc::clone(&mem) as Arc<dyn BlobStore>;
        dyn_store.store_leaf_manifest(&id, &manifest).unwrap();
        let loaded = mem.get_leaf_manifest(&id).unwrap();
        assert_eq!(loaded, manifest);
        loaded.verify_id(&id).unwrap();

        let boxed: Box<dyn BlobStore> = Box::new(Arc::clone(&mem));
        let data2 = vec![0xef; DEFAULT_LEAF_SIZE as usize + 1];
        let (id2, manifest2) =
            LeafManifest::compute(BlobClass::Data, &data2, DEFAULT_LEAF_SIZE).unwrap();
        boxed.store_leaf_manifest(&id2, &manifest2).unwrap();
        assert_eq!(mem.get_leaf_manifest(&id2).unwrap(), manifest2);
    }
}
