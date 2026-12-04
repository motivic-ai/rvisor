use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rvisor_blob::{BlobId, BlobStore, Digest, MemoryStore, hex_encode};
use sha2::{Digest as _, Sha256};

use crate::erofs_writer::{ErofsParams, image_bytes_of, write_erofs};
use crate::error::ImageError;
use crate::ext4_writer::{Ext4Params, write_ext4};
use crate::format::{ImageIndex, InodeKind};
use crate::reader::ImageReader;

use super::tools::{
    RemoveFileOnDrop, allocated_file_bytes, derive_uuid_bytes, sibling_tmp_prefix,
    unique_sibling_tmp_path,
};
use super::tree::{DiskNode, MergedTree, NodePayload};
use super::{
    E2FSPROGS_FAKE_TIME_SECS, FS_UUID_DOMAIN, HASH_SEED_DOMAIN, MIN_EXT4_DISK_BYTES,
    ROOT_DISK_BLOCK_SIZE, ROOT_LOWER_ALIGN, ROOT_LOWER_KEY_DOMAIN, ROOT_LOWER_MOUNTPOINTS,
    ROOT_UPPER_KEY_DOMAIN,
};

// ---------------------------------------------------------------------------
// A shared read-only lower and a private upper
// ---------------------------------------------------------------------------

/// Summary statistics returned by [`build_root_lower`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootLowerStats {
    /// The image's [`root_lower_key`].
    pub lower_key: Digest,
    /// Length of the image: what its content takes, up to the next [`ROOT_LOWER_ALIGN`].
    pub size_bytes: u64,
    /// On-disk allocated bytes of the output file.
    pub allocated_bytes: u64,
    /// The leading bytes that hold every inode, attribute, directory and symlink target; file
    /// data is everything after them.
    pub meta_bytes: u64,
    /// Total reachable inodes.
    pub inode_count: u64,
    /// Total logical regular-file bytes.
    pub file_bytes: u64,
    /// Extended attributes written to the image.
    pub xattr_count: u64,
    /// Extended attributes left out because EROFS has no name index for them (a name outside
    /// `user.`, `trusted.`, `security.` and the two POSIX ACLs), so no guest could read them:
    /// what unpacking an image onto a file system that cannot hold an attribute does.
    pub skipped_xattr_count: u64,
    /// Total special inodes (`CharDevice`, `BlockDevice`, `Fifo`).
    pub special_inode_count: u64,
}

/// The cache key of the lower of `image_id`: the image and the lower's format, nothing of the
/// runtime, so a release that changes the guest's init or agent reuses every lower.
pub fn root_lower_key(image_id: &BlobId) -> Digest {
    let mut h = Sha256::new();
    h.update(ROOT_LOWER_KEY_DOMAIN);
    h.update(image_id.to_bytes());
    h.finalize().into()
}

/// Build `image_id` in `store` as a read-only EROFS image, atomically written to `out`: the lower of a root whose writes go to a private upper ([`build_root_upper`]).
///
/// One file serves every job of the image. It is uncompressed, with all metadata first and each
/// regular file contiguous, and its length is a multiple of [`ROOT_LOWER_ALIGN`], so a guest can
/// mount it from a block device or map it (DAX). Two builds under one key are the same bytes.
/// The root has `dev`, `proc`, `run` and `sys`: those the image lacks are added as empty
/// directories (`0755 root:root`), because the guest's init mounts over them and creates
/// nothing in the image.
/// The tree passes the path, name and device-number checks a root disk's does, and the limits
/// of the EROFS layout; the inode-count and staged-byte budgets of [`build_root_disk`] do not
/// apply.
pub fn build_root_lower<S: BlobStore + ?Sized>(
    store: &S,
    image_id: &BlobId,
    out: &Path,
) -> Result<RootLowerStats, ImageError> {
    write_root_lower(store, image_id, out, false)
}

/// A lower from [`ensure_root_lower`].
#[derive(Debug)]
pub struct RootLower {
    /// The lower, open for reading. It stays readable if its name is removed.
    pub file: File,
    /// Its name in the cache directory: a regular file when this was returned, to hard-link
    /// from.
    pub path: PathBuf,
    /// Whether this call built it.
    pub built: bool,
}

/// Options for [`ensure_root_lower_with_options`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RootLowerCacheOptions {
    /// Maximum total bytes of `<key>.erofs` lowers to retain in `cache_dir` after building a new
    /// lower. `None` disables eviction (unbounded cache).
    pub max_bytes: Option<u64>,
}

/// Summary of an eviction and crash-temporary sweep over a root-lower cache directory.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EvictRootLowersStats {
    /// Number of `<key>.erofs` lower files removed.
    pub evicted_lowers: u64,
    /// Total bytes reclaimed from removed lower files.
    pub evicted_bytes: u64,
    /// Number of abandoned crash-temporary files removed.
    pub removed_temps: u64,
    /// Total bytes of `<key>.erofs` lower files remaining in the directory after the sweep.
    pub remaining_bytes: u64,
}

/// The lower of `image_id` out of `cache_dir`, built there first if it is not: one file a key,
/// named `<hex of root_lower_key>.erofs`.
///
/// Delegates to [`ensure_root_lower_with_options`] with [`RootLowerCacheOptions::default`]
/// (unbounded cache; no lowers are evicted, though abandoned crash temporaries for other keys are
/// still swept after a build).
pub fn ensure_root_lower<S: BlobStore + ?Sized>(
    store: &S,
    image_id: &BlobId,
    cache_dir: &Path,
) -> Result<RootLower, ImageError> {
    ensure_root_lower_with_options(store, image_id, cache_dir, RootLowerCacheOptions::default())
}

/// The lower of `image_id` out of `cache_dir`, built there first if it is not, with bounded cache
/// eviction controlled by `options`.
///
/// A build holds the key's lock file, so of several callers, in this process or another, one
/// builds and the others wait for its file. A new lower is synced before it gets its name, so
/// a name found after a crash is a whole lower; the name itself is not synced, so a lower built
/// just before a crash can be gone, and is built again. A regular file found under the name is
/// taken if its superblock has the key's UUID and gives the file's length. Any other file, a
/// link or a FIFO there is built over; a directory there is an error.
///
/// Every hand-out (cache hit or newly built) refreshes the key's `<key>.lock` modification time to
/// track recency without mutating `<key>.erofs` itself (so `<key>.erofs` stays immutable after
/// build, including when marked mode `0444`). Cache hits do not scan `cache_dir`. After a build
/// completes and releases its key lock, this sweeps abandoned crash temporaries for other keys
/// whose lock is free and, when `options.max_bytes` is `Some(budget)`, evicts the least recently
/// handed-out unpinned lowers (`nlink == 1` on Unix, ordered by `max(lock_mtime, erofs_mtime)`
/// then key, excluding the newly built lower) until total `<key>.erofs` bytes are at or below
/// `budget` or no evictable lowers remain. Nothing else may write in `cache_dir`.
pub fn ensure_root_lower_with_options<S: BlobStore + ?Sized>(
    store: &S,
    image_id: &BlobId,
    cache_dir: &Path,
    options: RootLowerCacheOptions,
) -> Result<RootLower, ImageError> {
    let key = root_lower_key(image_id);
    let name = hex_encode(&key);
    let path = cache_dir.join(format!("{name}.erofs"));
    let found = |built| -> Result<Option<RootLower>, ImageError> {
        Ok(open_root_lower(&path, &key)?.map(|file| {
            touch_lower_recency(cache_dir, &name);
            RootLower {
                file,
                path: path.clone(),
                built,
            }
        }))
    };
    if let Some(lower) = found(false)? {
        return Ok(lower);
    }
    fs::create_dir_all(cache_dir)?;
    let lower = {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cache_dir.join(format!("{name}.lock")))?;
        lock.lock()?;
        if let Some(lower) = found(false)? {
            return Ok(lower);
        }
        // The key's lock is held, so a temporary file of this lower is one a crash left: it holds
        // space, and its name can be the one this build takes.
        let tmp_prefix = sibling_tmp_prefix(&format!("{name}.erofs"));
        for entry in fs::read_dir(cache_dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&tmp_prefix) {
                match fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
        write_root_lower(store, image_id, &path, true)?;
        found(true)?.ok_or_else(|| {
            ImageError::InvalidFormat(format!("lower {} is gone or not its key's", path.display()))
        })?
    };
    // Release the key lock before sweeping so at most one per-key lock is held at a time
    // (preventing AB-BA deadlocks across concurrent builds and sweeps). `name` is protected so
    // the lower we just built is never evicted before the caller can hard-link it.
    sweep_root_lowers(cache_dir, options.max_bytes, Some(&name))?;
    Ok(lower)
}

/// Sweep `cache_dir` for abandoned crash temporaries and evict the least recently handed-out
/// unpinned `<key>.erofs` lowers until total bytes are at or below `max_bytes`.
///
/// Lowers with `nlink > 1` (hard-linked into a running job directory on Unix) and keys whose lock
/// is currently held by another caller are skipped. If pinned lowers alone exceed `max_bytes`, all
/// evictable lowers are removed and `remaining_bytes` stays above `max_bytes` without error.
/// Returns zeroes if `cache_dir` does not exist.
pub fn evict_root_lowers(
    cache_dir: &Path,
    max_bytes: u64,
) -> Result<EvictRootLowersStats, ImageError> {
    sweep_root_lowers(cache_dir, Some(max_bytes), None)
}

const LOWER_KEY_HEX_LEN: usize = 64;

fn is_lower_key_hex(s: &str) -> bool {
    s.len() == LOWER_KEY_HEX_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// If `file_name` is `<64-hex>.erofs`, returns `<64-hex>`.
pub(super) fn parse_lower_file_key(file_name: &str) -> Option<&str> {
    let key = file_name.strip_suffix(".erofs")?;
    is_lower_key_hex(key).then_some(key)
}

/// If `file_name` is `.<64-hex>.erofs.tmp-<rest>`, returns `<64-hex>`.
pub(super) fn parse_lower_tmp_key(file_name: &str) -> Option<&str> {
    let rest = file_name.strip_prefix('.')?;
    let (key, tail) = rest.split_once(".erofs.tmp-")?;
    (!tail.is_empty() && is_lower_key_hex(key)).then_some(key)
}

#[cfg(unix)]
fn is_lower_pinned(meta: &fs::Metadata) -> bool {
    meta.nlink() > 1
}

#[cfg(not(unix))]
fn is_lower_pinned(_meta: &fs::Metadata) -> bool {
    false
}

fn touch_lower_recency(cache_dir: &Path, key: &str) {
    // Track hand-out recency on `<key>.lock` rather than `<key>.erofs` so the shared lower's own
    // mtime stays immutable after build (including when marked mode 0444 by a worker). Ignore
    // errors (such as `EPERM`/`EROFS` on a read-only cache) so handing out a valid lower never
    // fails on a recency update.
    if let Ok(lock) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cache_dir.join(format!("{key}.lock")))
    {
        let _ = lock.set_modified(SystemTime::now());
    }
}

fn try_lock_lower_key(cache_dir: &Path, key: &str) -> io::Result<Option<File>> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cache_dir.join(format!("{key}.lock")))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

struct LowerCandidate {
    key: String,
    path: PathBuf,
    size: u64,
    mtime: SystemTime,
    pinned: bool,
}

fn sweep_root_lowers(
    cache_dir: &Path,
    max_bytes: Option<u64>,
    protect_key: Option<&str>,
) -> Result<EvictRootLowersStats, ImageError> {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(EvictRootLowersStats::default());
        }
        Err(err) => return Err(err.into()),
    };

    let mut temps_by_key: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut lowers: Vec<LowerCandidate> = Vec::new();
    let mut total_bytes: u64 = 0;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let os_name = entry.file_name();
        let Some(file_name) = os_name.to_str() else {
            continue;
        };
        if let Some(key) = parse_lower_tmp_key(file_name) {
            if protect_key != Some(key) {
                temps_by_key
                    .entry(key.to_owned())
                    .or_default()
                    .push(entry.path());
            }
            continue;
        }
        if max_bytes.is_some()
            && let Some(key) = parse_lower_file_key(file_name)
        {
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            let erofs_mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let lock_mtime = fs::symlink_metadata(cache_dir.join(format!("{key}.lock")))
                .ok()
                .filter(|m| m.is_file())
                .and_then(|m| m.modified().ok());
            let mtime = lock_mtime.map_or(erofs_mtime, |lt| lt.max(erofs_mtime));
            total_bytes = total_bytes.saturating_add(size);
            lowers.push(LowerCandidate {
                key: key.to_owned(),
                path,
                size,
                mtime,
                pinned: is_lower_pinned(&meta),
            });
        }
    }

    let mut stats = EvictRootLowersStats {
        remaining_bytes: total_bytes,
        ..EvictRootLowersStats::default()
    };

    // Always sweep abandoned crash temporaries for other keys whose lock is free.
    for (key, paths) in temps_by_key {
        let Some(_lock) = try_lock_lower_key(cache_dir, &key)? else {
            continue;
        };
        for tmp_path in paths {
            match fs::remove_file(&tmp_path) {
                Ok(()) => stats.removed_temps += 1,
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
    }

    let Some(budget) = max_bytes else {
        return Ok(stats);
    };
    if stats.remaining_bytes <= budget {
        return Ok(stats);
    }

    // Evict least recently handed-out lowers first, with the hex key as deterministic tie-breaker.
    lowers.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.key.cmp(&b.key)));

    for candidate in lowers {
        if stats.remaining_bytes <= budget {
            break;
        }
        if protect_key == Some(candidate.key.as_str()) || candidate.pinned {
            continue;
        }
        let Some(_lock) = try_lock_lower_key(cache_dir, &candidate.key)? else {
            continue;
        };
        // Re-stat under the key's lock so we never evict a lower that was just hard-linked
        // (`nlink > 1`) or concurrently removed since the directory scan.
        let meta = match fs::symlink_metadata(&candidate.path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                stats.remaining_bytes = stats.remaining_bytes.saturating_sub(candidate.size);
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if !meta.is_file() || is_lower_pinned(&meta) {
            continue;
        }
        let current_size = meta.len();
        match fs::remove_file(&candidate.path) {
            Ok(()) => {
                stats.evicted_lowers += 1;
                stats.evicted_bytes = stats.evicted_bytes.saturating_add(current_size);
                stats.remaining_bytes = stats.remaining_bytes.saturating_sub(candidate.size);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                stats.remaining_bytes = stats.remaining_bytes.saturating_sub(candidate.size);
            }
            Err(err) => return Err(err.into()),
        }
    }

    Ok(stats)
}

fn open_root_lower(path: &Path, key: &Digest) -> io::Result<Option<File>> {
    let gone = |err: &io::Error| err.kind() == ErrorKind::NotFound;
    // Looked at before it is opened: a link is not followed, and a FIFO would block the open.
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(err) if gone(&err) => return Ok(None),
        Err(err) => return Err(err),
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if gone(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let image_bytes = image_bytes_of(&file, &derive_uuid_bytes(FS_UUID_DOMAIN, key))?;
    let len = file.metadata()?.len();
    Ok(image_bytes
        .is_some_and(|bytes| bytes.next_multiple_of(ROOT_LOWER_ALIGN) == len)
        .then_some(file))
}

fn write_root_lower<S: BlobStore + ?Sized>(
    store: &S,
    image_id: &BlobId,
    out: &Path,
    sync: bool,
) -> Result<RootLowerStats, ImageError> {
    let reader = ImageReader::load(store, image_id)?;
    let image = reader.index();
    let mut tree = MergedTree::build(image, &[])?;
    tree.add_missing_root_dirs(&ROOT_LOWER_MOUNTPOINTS);
    let summary = tree.summarize_and_validate(image)?;
    let lower_key = root_lower_key(image_id);

    let tmp_out = unique_sibling_tmp_path(out)?;
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_out)?;
    let mut tmp_out_guard = RemoveFileOnDrop::new(tmp_out.clone());
    let written = write_erofs(
        store,
        image,
        &tree,
        &file,
        &ErofsParams {
            uuid: derive_uuid_bytes(FS_UUID_DOMAIN, &lower_key),
            time: E2FSPROGS_FAKE_TIME_SECS as u32,
        },
    )?;
    let size_bytes = written.size_bytes.next_multiple_of(ROOT_LOWER_ALIGN);
    file.set_len(size_bytes)?;
    if sync {
        file.sync_all()?;
    }
    drop(file);
    // Read under the temporary name, which is this build's alone: after the rename another
    // build's file may have the output's.
    let allocated_bytes = allocated_file_bytes(&tmp_out)?;
    fs::rename(&tmp_out, out)?;
    tmp_out_guard.disarm();
    Ok(RootLowerStats {
        lower_key,
        size_bytes,
        allocated_bytes,
        meta_bytes: written.meta_bytes,
        inode_count: written.inodes,
        file_bytes: summary.logical_bytes,
        xattr_count: written.xattrs,
        skipped_xattr_count: written.skipped_xattrs,
        special_inode_count: written.special_inodes,
    })
}

/// Build an ext4 file system of `size_bytes` that holds two empty directories, `/upper` and
/// `/work`, atomically written to `out`: what overlayfs needs to put a writable root over a
/// read-only lower ([`build_root_lower`]). No external tool runs, and the bytes depend on the
/// size alone.
pub fn build_root_upper(size_bytes: u64, out: &Path) -> Result<(), ImageError> {
    if size_bytes < MIN_EXT4_DISK_BYTES || !size_bytes.is_multiple_of(ROOT_DISK_BLOCK_SIZE) {
        return Err(ImageError::InvalidFormat(format!(
            "root upper size_bytes ({size_bytes}) must be a multiple of {ROOT_DISK_BLOCK_SIZE} bytes and at least {MIN_EXT4_DISK_BYTES}"
        )));
    }
    let dir = |children: &[(&[u8], usize)]| DiskNode {
        kind: InodeKind::Directory,
        mode: 0o755,
        uid: 0,
        gid: 0,
        mtime_sec: E2FSPROGS_FAKE_TIME_SECS,
        mtime_nsec: 0,
        payload: NodePayload::Directory(
            children
                .iter()
                .map(|&(name, node)| (name.to_vec(), node))
                .collect(),
        ),
        xattrs: Vec::new(),
    };
    let tree = MergedTree {
        nodes: vec![dir(&[(b"upper", 1), (b"work", 2)]), dir(&[]), dir(&[])],
    };
    // No node is a file of an image, so neither of these is read.
    let (store, image) = (
        MemoryStore::new(),
        ImageIndex {
            config: Default::default(),
            refs: Vec::new(),
            inodes: Vec::new(),
            dirents: Vec::new(),
            extents: Vec::new(),
            string_pool: Vec::new(),
            xattrs: BTreeMap::new(),
        },
    );
    let mut h = Sha256::new();
    h.update(ROOT_UPPER_KEY_DOMAIN);
    h.update(size_bytes.to_le_bytes());
    let key: Digest = h.finalize().into();

    let tmp_out = unique_sibling_tmp_path(out)?;
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_out)?;
    let mut tmp_out_guard = RemoveFileOnDrop::new(tmp_out.clone());
    file.set_len(size_bytes)?;
    write_ext4(
        &store,
        &image,
        &tree,
        &file,
        &Ext4Params {
            size_bytes,
            uuid: derive_uuid_bytes(FS_UUID_DOMAIN, &key),
            hash_seed: derive_uuid_bytes(HASH_SEED_DOMAIN, &key),
            time: E2FSPROGS_FAKE_TIME_SECS as u32,
            min_inodes: 0,
        },
    )?;
    drop(file);
    fs::rename(&tmp_out, out)?;
    tmp_out_guard.disarm();
    Ok(())
}
