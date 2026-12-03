//! Build deterministic, sparse ext4 root disks for Vivid virtual machines from stored `RVIM`
//! images plus an optional overlay of extra files (such as the guest agent and init).
//!
//! This module wraps unprivileged e2fsprogs (`mke2fs -d` and `debugfs -w -f`) behind a single
//! entry point ([`build_root_disk`]) so a native ext4 writer can replace the external tools later
//! without changing callers.
//!
//! The tools run with a cleared environment and a `mke2fs.conf` this module writes, so the
//! feature set, the inode size and the inode ratio are the builder's and not the host's. What
//! the host adds to a staged entry is removed before `mke2fs` sees it (an inherited ACL) or,
//! where the host refuses that, from the disk afterwards (a security label).
//!
//! Limits the tools set: an inode's extended attributes must fit ext4's in-inode space plus one
//! block; a device minor goes up to 65,535. A worker killed mid-build leaves a `.vd-<pid>-<seq>`
//! directory in the work directory and a `.<name>.tmp-*` file beside the output for its owner to
//! sweep.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{self, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use rvisor_blob::{BlobId, BlobStore, Digest, MemoryStore, hex_encode};
use sha2::{Digest as _, Sha256};

use crate::erofs_writer::{ErofsParams, image_bytes_of, write_erofs};
use crate::error::ImageError;
use crate::ext4_writer::{Ext4Params, write_ext4};
use crate::format::{
    ImageIndex, ImageInodeId, ImageXattr, InodeKind, MAX_NAME_LEN, MODE_PERM_MASK, ROOT_INODE_ID,
};
use crate::ingest::{DEFAULT_MAX_TOTAL_INODES, DEFAULT_MAX_TOTAL_UNCOMPRESSED_BYTES};
use crate::reader::{ImageReader, MAX_SYMLINK_DEPTH};

/// Fixed ext4 block size used for Vivid root disks (4 KiB).
pub const ROOT_DISK_BLOCK_SIZE: u64 = 4096;

/// A root lower's length is a multiple of this, so that the file can also be mapped into a guest
/// as persistent memory, which takes whole units of 2 MiB.
pub const ROOT_LOWER_ALIGN: u64 = 2 * 1024 * 1024;

/// Default wall-clock timeout applied to each external tool invocation (`mke2fs`, `debugfs`).
pub const DEFAULT_ROOT_DISK_TOOL_TIMEOUT: Duration = Duration::from_secs(300);

/// Fixed `E2FSPROGS_FAKE_TIME` epoch (`2023-11-14T22:13:20Z`) so ext4 superblock timestamps,
/// journal metadata, and `/lost+found` are deterministic without triggering `0 == unset` edge
/// cases in e2fsprogs.
const E2FSPROGS_FAKE_TIME_SECS: i64 = 1_700_000_000;

/// Minimum signed 34-bit ext4 inode timestamp (`-2^31`, 1901-12-13).
const EXT4_MIN_TIME_SEC: i64 = i32::MIN as i64;
/// Maximum signed 34-bit ext4 inode timestamp (`3 * 2^32 + 2^31 - 1`, 2446-05-10).
const EXT4_MAX_TIME_SEC: i64 = (3i64 << 32) + (i32::MAX as i64);

/// Maximum `debugfs -f` script line length safely below glibc `BUFSIZ` (8192).
const DEBUGFS_MAX_LINE_LEN: usize = 8000;

/// Minimum disk size returned by [`min_root_disk_size`] (2 MiB).
const MIN_EXT4_DISK_BYTES: u64 = 2 * 1024 * 1024;

/// Scratch buffer size when streaming regular file extents into staging (256 KiB, block-aligned).
const STAGE_BUF_SIZE: usize = 256 * 1024;

/// Cap captured tool stderr in memory so a verbose failure cannot exhaust RAM.
const MAX_CAPTURED_STDERR_BYTES: usize = 1024 * 1024;

const ROOT_DISK_KEY_DOMAIN: &[u8] = b"rvisor-vivid-root-disk-v1\0";
const FS_UUID_DOMAIN: &[u8] = b"rvisor-vivid-fs-uuid-v1\0";
const HASH_SEED_DOMAIN: &[u8] = b"rvisor-vivid-hash-seed-v1\0";
const ROOT_LOWER_KEY_DOMAIN: &[u8] = b"rvisor-vivid-root-lower-erofs-v3\0";
/// What the guest's init mounts over. It creates nothing in the image, so a lower has them.
const ROOT_LOWER_MOUNTPOINTS: [&[u8]; 4] = [b"dev", b"proc", b"run", b"sys"];
const ROOT_UPPER_KEY_DOMAIN: &[u8] = b"rvisor-vivid-root-upper-ext4-v1\0";

/// What `mke2fs` reads instead of the host's `mke2fs.conf`. One inode ratio at every size, so
/// the inode count is `size / 16384` unless `-N` asks for more.
const MKE2FS_CONF: &str = "\
[defaults]
\tbase_features = sparse_super,large_file,filetype,resize_inode,dir_index,ext_attr
\tdefault_mntopts = acl,user_xattr
\tenable_periodic_fsck = 0
\tblocksize = 4096
\tinode_size = 256
\tinode_ratio = 16384

[fs_types]
\text4 = {
\t\tfeatures = has_journal,extent,huge_file,flex_bg,metadata_csum,64bit,dir_nlink,extra_isize
\t}
\tfloppy = {
\t\tinode_ratio = 16384
\t}
\tsmall = {
\t\tinode_ratio = 16384
\t}
\tbig = {
\t\tinode_ratio = 16384
\t}
\thuge = {
\t\tinode_ratio = 16384
\t}
";

/// Linux device majors stop here.
const MAX_DEV_MAJOR: u32 = 4095;
/// `debugfs mknod` takes no larger minor.
const MAX_DEV_MINOR: u32 = 65_535;
const HOST_PATH_MAX: usize = 4096;

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Kind and payload of one [`RootDiskOverlayEntry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RootDiskOverlayKind {
    /// Regular file with the given byte contents.
    File(Vec<u8>),
    /// Directory (creating it if absent, or updating mode/owner if already a directory).
    Dir,
    /// Symbolic link pointing to the given raw target bytes.
    Symlink(Vec<u8>),
}

/// An entry overlaid on top of an image's filesystem tree before building the ext4 root disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootDiskOverlayEntry {
    /// Absolute path inside the guest root (for example `"/sbin/vivid-init"`).
    pub path: String,
    /// Entry kind and payload.
    pub kind: RootDiskOverlayKind,
    /// POSIX permission and special bits (`0..=0o7777`).
    pub mode: u32,
    /// Numeric owner UID.
    pub uid: u32,
    /// Numeric owner GID.
    pub gid: u32,
}

/// What lays out the file system of a root disk.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RootDiskWriter {
    /// `mke2fs -d` over a staged copy of the tree, then `debugfs`.
    #[default]
    Tools,
    /// This crate's own writer: no staging, no external tool. The disk has the same content as
    /// a tool-built one and other bytes.
    Native,
}

/// Options controlling [`build_root_disk`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootDiskOptions {
    /// Exact output ext4 image length in bytes (must be a non-zero multiple of 4 KiB).
    pub size_bytes: u64,
    /// Extra files, directories, and symlinks applied after the base image.
    pub overlay: Vec<RootDiskOverlayEntry>,
    /// Parent directory under which a unique temporary work directory is created and cleaned up.
    pub work_dir: PathBuf,
    /// Per-invocation timeout for `mke2fs` and `debugfs`.
    pub tool_timeout: Duration,
    /// Maximum total reachable inodes permitted across the merged tree.
    pub max_inodes: u32,
    /// Maximum total logical regular-file bytes permitted across the merged tree.
    pub max_staged_bytes: u64,
    /// What lays out the file system.
    pub writer: RootDiskWriter,
}

impl RootDiskOptions {
    /// Construct options with the given disk size and work directory, an empty overlay,
    /// [`DEFAULT_ROOT_DISK_TOOL_TIMEOUT`], and the image ingest default inode/byte budgets.
    pub fn new(size_bytes: u64, work_dir: PathBuf) -> Self {
        Self {
            size_bytes,
            overlay: Vec::new(),
            work_dir,
            tool_timeout: DEFAULT_ROOT_DISK_TOOL_TIMEOUT,
            max_inodes: DEFAULT_MAX_TOTAL_INODES,
            max_staged_bytes: DEFAULT_MAX_TOTAL_UNCOMPRESSED_BYTES,
            writer: RootDiskWriter::default(),
        }
    }
}

/// Discovered paths to the e2fsprogs binaries required by [`build_root_disk`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootDiskTools {
    pub mke2fs: PathBuf,
    pub debugfs: PathBuf,
}

/// Summary statistics returned by [`build_root_disk`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootDiskStats {
    /// Deterministic cache key for `(image_id, opts)`.
    pub disk_key: Digest,
    /// Exact apparent file length of the produced ext4 image (`opts.size_bytes`).
    pub size_bytes: u64,
    /// On-disk allocated bytes of the sparse ext4 image (from `st_blocks * 512`).
    pub allocated_bytes: u64,
    /// Total reachable inodes materialized into the root disk (excluding `/lost+found` if synthetic).
    pub inode_count: u64,
    /// Total logical regular-file bytes in the merged tree.
    pub staged_bytes: u64,
    /// Total extended attributes written via `debugfs`.
    pub xattr_count: u64,
    /// Total special inodes (`CharDevice`, `BlockDevice`, `Fifo`) created via `debugfs`.
    pub special_inode_count: u64,
    /// Wall time spent staging the merged tree on disk, or the native writer's whole time.
    pub stage_duration: Duration,
    /// Wall time spent running `mke2fs`.
    pub mke2fs_duration: Duration,
    /// Wall time spent running `debugfs`.
    pub debugfs_duration: Duration,
}

/// Locate `mke2fs` and `debugfs` in `PATH` and standard `sbin` directories (`/usr/sbin`, `/sbin`).
///
/// Returns [`ImageError::MissingRootDiskTools`] naming every missing binary.
pub fn root_disk_tools() -> Result<RootDiskTools, ImageError> {
    let path_dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    root_disk_tools_in(&path_dirs, &[Path::new("/usr/sbin"), Path::new("/sbin")])
}

/// Locate `mke2fs` and `debugfs` using explicit search directories (useful for deterministic
/// tool-discovery tests without mutating process `PATH`).
pub fn root_disk_tools_in(
    path_dirs: &[PathBuf],
    extra_dirs: &[&Path],
) -> Result<RootDiskTools, ImageError> {
    let mke2fs = find_executable_in("mke2fs", path_dirs, extra_dirs);
    let debugfs = find_executable_in("debugfs", path_dirs, extra_dirs);

    let mut missing = Vec::new();
    if mke2fs.is_none() {
        missing.push("mke2fs".to_owned());
    }
    if debugfs.is_none() {
        missing.push("debugfs".to_owned());
    }
    if !missing.is_empty() {
        return Err(ImageError::MissingRootDiskTools { missing });
    }

    Ok(RootDiskTools {
        mke2fs: mke2fs.expect("checked above"),
        debugfs: debugfs.expect("checked above"),
    })
}

/// Compute the deterministic cache key for a root disk built from `(image_id, opts)`.
///
/// The key commits to `image_id`, `opts.size_bytes`, and every overlay entry (in order: path,
/// kind, payload bytes, mode, uid, gid), and to `opts.writer`. It is independent of
/// `opts.work_dir`, `opts.tool_timeout`, and staging limits.
///
/// Two builds under one key are the same bytes on one e2fsprogs version, with one exception: a
/// host that forces an extended attribute onto staged entries and will not let it be removed
/// (a security label). The script removes it from the disk, so the content is the same there
/// and the bytes may not be.
pub fn root_disk_key(image_id: &BlobId, opts: &RootDiskOptions) -> Digest {
    let mut h = Sha256::new();
    h.update(ROOT_DISK_KEY_DOMAIN);
    h.update(image_id.to_bytes());
    h.update(opts.size_bytes.to_le_bytes());
    h.update((opts.overlay.len() as u64).to_le_bytes());
    for entry in &opts.overlay {
        h.update((entry.path.len() as u64).to_le_bytes());
        h.update(entry.path.as_bytes());
        match &entry.kind {
            RootDiskOverlayKind::File(bytes) => {
                h.update([1u8]);
                h.update((bytes.len() as u64).to_le_bytes());
                h.update(bytes);
            }
            RootDiskOverlayKind::Dir => {
                h.update([2u8]);
            }
            RootDiskOverlayKind::Symlink(target) => {
                h.update([3u8]);
                h.update((target.len() as u64).to_le_bytes());
                h.update(target);
            }
        }
        h.update(entry.mode.to_le_bytes());
        h.update(entry.uid.to_le_bytes());
        h.update(entry.gid.to_le_bytes());
    }
    if opts.writer == RootDiskWriter::Native {
        h.update(b"native-ext4-v2");
    }
    h.finalize().into()
}

/// Estimate the minimum 4 KiB-aligned ext4 disk size in bytes needed to hold `image` plus
/// `overlay`, including data blocks, directories, long symlinks, xattrs, inode table, journal,
/// ext4 metadata overhead, and a safety margin.
pub fn min_root_disk_size(
    image: &ImageIndex,
    overlay: &[RootDiskOverlayEntry],
) -> Result<u64, ImageError> {
    image.validate()?;
    let tree = MergedTree::build(image, overlay)?;
    let summary = tree.summarize_and_validate(image)?;
    Ok(estimate_min_disk_bytes(&summary))
}

/// Build a deterministic, sparse ext4 root disk from `image_id` in `store` plus `opts.overlay`,
/// atomically writing the finished disk image to `out`.
pub fn build_root_disk<S: BlobStore + ?Sized>(
    store: &S,
    image_id: &BlobId,
    opts: &RootDiskOptions,
    out: &Path,
) -> Result<RootDiskStats, ImageError> {
    let tools = match opts.writer {
        RootDiskWriter::Tools => Some(root_disk_tools()?),
        RootDiskWriter::Native => None,
    };
    build(store, image_id, opts, out, tools.as_ref())
}

/// Like [`build_root_disk`], but uses caller-supplied [`RootDiskTools`] instead of scanning `PATH`.
/// They are not run when `opts.writer` is [`RootDiskWriter::Native`].
pub fn build_root_disk_with_tools<S: BlobStore + ?Sized>(
    store: &S,
    image_id: &BlobId,
    opts: &RootDiskOptions,
    out: &Path,
    tools: &RootDiskTools,
) -> Result<RootDiskStats, ImageError> {
    let tools = (opts.writer == RootDiskWriter::Tools).then_some(tools);
    build(store, image_id, opts, out, tools)
}

fn build<S: BlobStore + ?Sized>(
    store: &S,
    image_id: &BlobId,
    opts: &RootDiskOptions,
    out: &Path,
    tools: Option<&RootDiskTools>,
) -> Result<RootDiskStats, ImageError> {
    if !opts.size_bytes.is_multiple_of(ROOT_DISK_BLOCK_SIZE) {
        return Err(ImageError::InvalidFormat(format!(
            "root disk size_bytes ({}) must be a multiple of {} bytes",
            opts.size_bytes, ROOT_DISK_BLOCK_SIZE
        )));
    }

    let reader = ImageReader::load(store, image_id)?;
    let image = reader.index();
    let tree = MergedTree::build(image, &opts.overlay)?;
    let summary = tree.summarize_and_validate(image)?;

    if summary.inode_count > u64::from(opts.max_inodes) {
        return Err(ImageError::RootDiskBudgetExceeded {
            budget: "max_inodes",
            limit: u64::from(opts.max_inodes),
            actual: summary.inode_count,
        });
    }
    if summary.logical_bytes > opts.max_staged_bytes {
        return Err(ImageError::RootDiskBudgetExceeded {
            budget: "max_staged_bytes",
            limit: opts.max_staged_bytes,
            actual: summary.logical_bytes,
        });
    }

    let min_size = estimate_min_disk_bytes(&summary);
    if opts.size_bytes < min_size {
        return Err(ImageError::RootDiskTooSmall {
            requested: opts.size_bytes,
            required: min_size,
            detail: format!(
                "estimated minimum is {min_size} bytes for {} inodes and {} data blocks",
                summary.inode_count, summary.data_blocks
            ),
        });
    }

    let disk_key = root_disk_key(image_id, opts);
    let Some(tools) = tools else {
        let tmp_out = unique_sibling_tmp_path(out)?;
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_out)?;
        // Armed once the file is this build's: a name somebody else holds is left alone.
        let mut tmp_out_guard = RemoveFileOnDrop::new(tmp_out.clone());
        file.set_len(opts.size_bytes)?;
        let start = Instant::now();
        let written = write_ext4(
            store,
            image,
            &tree,
            &file,
            &Ext4Params {
                size_bytes: opts.size_bytes,
                uuid: derive_uuid_bytes(FS_UUID_DOMAIN, &disk_key),
                hash_seed: derive_uuid_bytes(HASH_SEED_DOMAIN, &disk_key),
                time: E2FSPROGS_FAKE_TIME_SECS as u32,
                min_inodes: target_inode_count(summary.inode_count),
            },
        )?;
        drop(file);
        fs::rename(&tmp_out, out)?;
        tmp_out_guard.disarm();
        return Ok(RootDiskStats {
            disk_key,
            size_bytes: opts.size_bytes,
            allocated_bytes: allocated_file_bytes(out)?,
            inode_count: summary.inode_count,
            staged_bytes: summary.logical_bytes,
            xattr_count: written.xattrs,
            special_inode_count: written.special_inodes,
            stage_duration: start.elapsed(),
            mke2fs_duration: Duration::ZERO,
            debugfs_duration: Duration::ZERO,
        });
    };
    let fs_uuid = derive_uuid(FS_UUID_DOMAIN, &disk_key);
    let hash_seed = derive_uuid(HASH_SEED_DOMAIN, &disk_key);

    fs::create_dir_all(&opts.work_dir)?;
    let work_subdir = create_unique_work_dir(&opts.work_dir)?;
    let _work_guard = RemoveDirOnDrop(work_subdir.clone());

    let staging_dir = work_subdir.join("s");
    let xattr_dir = work_subdir.join("x");
    let script_path = work_subdir.join("d.cmds");
    let mke2fs_conf = work_subdir.join("mke2fs.conf");
    let longest = staging_dir.as_os_str().len() + summary.max_path_len;
    if longest >= HOST_PATH_MAX {
        return Err(ImageError::InvalidPath(format!(
            "an image path of {} bytes does not fit under the work directory: staging it takes {longest} bytes and the host allows {}",
            summary.max_path_len,
            HOST_PATH_MAX - 1
        )));
    }
    create_private_dir(&staging_dir)?;
    create_private_dir(&xattr_dir)?;
    fs::write(&mke2fs_conf, MKE2FS_CONF)?;

    let stage_start = Instant::now();
    let host_xattrs = tree.stage(store, image, &staging_dir, opts.size_bytes)?;
    let (xattr_count, special_inode_count) =
        tree.write_debugfs_script(&script_path, &xattr_dir, &host_xattrs)?;
    let stage_duration = stage_start.elapsed();

    let tmp_out = unique_sibling_tmp_path(out)?;
    let mut tmp_out_guard = RemoveFileOnDrop::new(tmp_out.clone());

    {
        let img_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_out)?;
        img_file.set_len(opts.size_bytes)?;
    }

    let fake_time = E2FSPROGS_FAKE_TIME_SECS.to_string();
    let mke2fs_start = Instant::now();
    run_mke2fs(
        &tools.mke2fs,
        &mke2fs_conf,
        &staging_dir,
        &tmp_out,
        &fs_uuid,
        &hash_seed,
        &fake_time,
        opts.size_bytes,
        summary.inode_count,
        min_size,
        opts.tool_timeout,
    )?;
    let mke2fs_duration = mke2fs_start.elapsed();

    let debugfs_start = Instant::now();
    run_debugfs(
        &tools.debugfs,
        &script_path,
        &xattr_dir,
        &tmp_out,
        &fake_time,
        opts.tool_timeout,
    )?;
    let debugfs_duration = debugfs_start.elapsed();

    fs::rename(&tmp_out, out)?;
    tmp_out_guard.disarm();

    let allocated_bytes = allocated_file_bytes(out)?;

    Ok(RootDiskStats {
        disk_key,
        size_bytes: opts.size_bytes,
        allocated_bytes,
        inode_count: summary.inode_count,
        staged_bytes: summary.logical_bytes,
        xattr_count,
        special_inode_count,
        stage_duration,
        mke2fs_duration,
        debugfs_duration,
    })
}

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
fn parse_lower_file_key(file_name: &str) -> Option<&str> {
    let key = file_name.strip_suffix(".erofs")?;
    is_lower_key_hex(key).then_some(key)
}

/// If `file_name` is `.<64-hex>.erofs.tmp-<rest>`, returns `<64-hex>`.
fn parse_lower_tmp_key(file_name: &str) -> Option<&str> {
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

// ---------------------------------------------------------------------------
// Merged virtual tree (ImageIndex + overlay)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) enum NodePayload {
    Directory(BTreeMap<Vec<u8>, usize>),
    ImageRegular {
        image_inode: ImageInodeId,
        size: u64,
    },
    OverlayRegular(Vec<u8>),
    Symlink(Vec<u8>),
    CharDevice {
        major: u32,
        minor: u32,
    },
    BlockDevice {
        major: u32,
        minor: u32,
    },
    Fifo,
}

#[derive(Clone, Debug)]
pub(crate) struct DiskNode {
    pub(crate) kind: InodeKind,
    pub(crate) mode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: u32,
    pub(crate) payload: NodePayload,
    pub(crate) xattrs: Vec<ImageXattr>,
}

impl DiskNode {
    pub(crate) const fn full_mode(&self) -> u32 {
        self.kind.mode_type_bits() | (self.mode & MODE_PERM_MASK)
    }

    pub(crate) const fn is_special(&self) -> bool {
        matches!(
            self.kind,
            InodeKind::CharDevice | InodeKind::BlockDevice | InodeKind::Fifo
        )
    }
}

pub(crate) struct MergedTree {
    /// Arena of nodes; index `0` is always the root directory (`/`).
    pub(crate) nodes: Vec<DiskNode>,
}

struct TreeSummary {
    inode_count: u64,
    logical_bytes: u64,
    data_blocks: u64,
    dir_blocks: u64,
    symlink_blocks: u64,
    xattr_blocks: u64,
    extent_count: u64,
    /// Longest absolute path in the tree, in bytes.
    max_path_len: usize,
}

impl MergedTree {
    fn build(image: &ImageIndex, overlay: &[RootDiskOverlayEntry]) -> Result<Self, ImageError> {
        let mut nodes = Vec::with_capacity(image.inodes.len() + overlay.len());

        for inode in &image.inodes {
            let xattrs = image.xattrs.get(&inode.id).cloned().unwrap_or_default();
            let payload = match inode.kind {
                InodeKind::Directory => {
                    let start = inode.data_start as usize;
                    let end = start + inode.data_len as usize;
                    let mut entries = BTreeMap::new();
                    for d in &image.dirents[start..end] {
                        let ns = d.name_offset as usize;
                        let name = image.string_pool[ns..ns + d.name_len as usize].to_vec();
                        entries.insert(name, (d.child.0 - 1) as usize);
                    }
                    NodePayload::Directory(entries)
                }
                InodeKind::Regular => NodePayload::ImageRegular {
                    image_inode: inode.id,
                    size: inode.size,
                },
                InodeKind::Symlink => {
                    let start = inode.data_start as usize;
                    let target = image.string_pool[start..start + inode.data_len as usize].to_vec();
                    NodePayload::Symlink(target)
                }
                InodeKind::CharDevice => NodePayload::CharDevice {
                    major: inode.rdev_major,
                    minor: inode.rdev_minor,
                },
                InodeKind::BlockDevice => NodePayload::BlockDevice {
                    major: inode.rdev_major,
                    minor: inode.rdev_minor,
                },
                InodeKind::Fifo => NodePayload::Fifo,
            };

            nodes.push(DiskNode {
                kind: inode.kind,
                mode: inode.mode & MODE_PERM_MASK,
                uid: inode.uid,
                gid: inode.gid,
                mtime_sec: inode.mtime_sec,
                mtime_nsec: inode.mtime_nsec,
                payload,
                xattrs,
            });
        }

        let mut tree = Self { nodes };
        for entry in overlay {
            tree.apply_overlay_entry(entry)?;
        }
        Ok(tree)
    }

    fn apply_overlay_entry(&mut self, entry: &RootDiskOverlayEntry) -> Result<(), ImageError> {
        if entry.mode & !MODE_PERM_MASK != 0 {
            return Err(ImageError::InvalidFormat(format!(
                "overlay path {:?} has invalid mode {:#o} (must fit in 0o7777)",
                entry.path, entry.mode
            )));
        }
        if let RootDiskOverlayKind::Symlink(target) = &entry.kind
            && (target.is_empty() || target.contains(&0))
        {
            return Err(ImageError::InvalidPath(format!(
                "overlay symlink {:?} has empty target or embedded NUL byte",
                entry.path
            )));
        }

        let components = parse_overlay_path(&entry.path)?;

        // Overlay on root "/" itself.
        if components.is_empty() {
            match entry.kind {
                RootDiskOverlayKind::Dir => {
                    let root = &mut self.nodes[0];
                    root.mode = entry.mode & MODE_PERM_MASK;
                    root.uid = entry.uid;
                    root.gid = entry.gid;
                    root.mtime_sec = 0;
                    root.mtime_nsec = 0;
                    return Ok(());
                }
                RootDiskOverlayKind::File(_) | RootDiskOverlayKind::Symlink(_) => {
                    return Err(ImageError::InvalidPath(format!(
                        "overlay path {:?} cannot replace root directory",
                        entry.path
                    )));
                }
            }
        }

        let (leaf, parents) = components.split_last().expect("non-empty components");
        let parent_dir = self.ensure_parent_dirs(parents, &entry.path)?;

        let existing = match &self.nodes[parent_dir].payload {
            NodePayload::Directory(map) => map.get(leaf).copied(),
            _ => unreachable!("ensure_parent_dirs always returns a directory"),
        };

        match &entry.kind {
            RootDiskOverlayKind::Dir => {
                if let Some(existing_idx) = existing
                    && self.nodes[existing_idx].kind == InodeKind::Directory
                {
                    let node = &mut self.nodes[existing_idx];
                    node.mode = entry.mode & MODE_PERM_MASK;
                    node.uid = entry.uid;
                    node.gid = entry.gid;
                    node.mtime_sec = 0;
                    node.mtime_nsec = 0;
                    return Ok(());
                }
                let new_idx = self.nodes.len();
                self.nodes.push(DiskNode {
                    kind: InodeKind::Directory,
                    mode: entry.mode & MODE_PERM_MASK,
                    uid: entry.uid,
                    gid: entry.gid,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    payload: NodePayload::Directory(BTreeMap::new()),
                    xattrs: Vec::new(),
                });
                self.insert_dirent(parent_dir, leaf.clone(), new_idx);
            }
            RootDiskOverlayKind::File(bytes) => {
                if let Some(existing_idx) = existing
                    && let NodePayload::Directory(children) = &self.nodes[existing_idx].payload
                    && !children.is_empty()
                {
                    return Err(ImageError::InvalidPath(format!(
                        "overlay path {:?} cannot replace non-empty directory",
                        entry.path
                    )));
                }
                let new_idx = self.nodes.len();
                self.nodes.push(DiskNode {
                    kind: InodeKind::Regular,
                    mode: entry.mode & MODE_PERM_MASK,
                    uid: entry.uid,
                    gid: entry.gid,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    payload: NodePayload::OverlayRegular(bytes.clone()),
                    xattrs: Vec::new(),
                });
                self.insert_dirent(parent_dir, leaf.clone(), new_idx);
            }
            RootDiskOverlayKind::Symlink(target) => {
                if let Some(existing_idx) = existing
                    && let NodePayload::Directory(children) = &self.nodes[existing_idx].payload
                    && !children.is_empty()
                {
                    return Err(ImageError::InvalidPath(format!(
                        "overlay path {:?} cannot replace non-empty directory",
                        entry.path
                    )));
                }
                let new_idx = self.nodes.len();
                self.nodes.push(DiskNode {
                    kind: InodeKind::Symlink,
                    mode: entry.mode & MODE_PERM_MASK,
                    uid: entry.uid,
                    gid: entry.gid,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    payload: NodePayload::Symlink(target.clone()),
                    xattrs: Vec::new(),
                });
                self.insert_dirent(parent_dir, leaf.clone(), new_idx);
            }
        }

        Ok(())
    }

    /// Add each of `names` the root lacks as an empty directory (`0755 root:root`). A name the
    /// image has is left as it is, whatever it is.
    fn add_missing_root_dirs(&mut self, names: &[&[u8]]) {
        let NodePayload::Directory(root) = &self.nodes[0].payload else {
            return;
        };
        let missing: Vec<&[u8]> = names
            .iter()
            .copied()
            .filter(|&name| !root.contains_key(name))
            .collect();
        // The vector has no spare room: take what is added and not amortized growth.
        self.nodes.reserve_exact(missing.len());
        for name in missing {
            let new_dir = self.nodes.len();
            self.nodes.push(DiskNode {
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                payload: NodePayload::Directory(BTreeMap::new()),
                xattrs: Vec::new(),
            });
            self.insert_dirent(0, name.to_vec(), new_dir);
        }
    }

    fn insert_dirent(&mut self, dir_idx: usize, name: Vec<u8>, child_idx: usize) {
        if let NodePayload::Directory(map) = &mut self.nodes[dir_idx].payload {
            map.insert(name, child_idx);
        } else {
            unreachable!("dir_idx must be a directory");
        }
    }

    /// Resolve and create missing parent directories (`0755 root:root`), following intermediate
    /// symlinks (such as usr-merged `/sbin -> usr/sbin`) without escaping the root.
    fn ensure_parent_dirs(
        &mut self,
        parents: &[Vec<u8>],
        full_path: &str,
    ) -> Result<usize, ImageError> {
        let mut pending: Vec<Vec<u8>> = parents.iter().rev().cloned().collect();
        let mut dir_stack: Vec<usize> = vec![0];
        let mut symlinks_followed = 0usize;

        while let Some(comp) = pending.pop() {
            if comp == b"." {
                continue;
            }
            if comp == b".." {
                if dir_stack.len() > 1 {
                    dir_stack.pop();
                }
                continue;
            }

            let cur = *dir_stack.last().expect("dir_stack always has root");
            let child_opt = match &self.nodes[cur].payload {
                NodePayload::Directory(map) => map.get(&comp).copied(),
                _ => unreachable!("dir_stack contains only directories"),
            };

            match child_opt {
                Some(child_idx) => match &self.nodes[child_idx].payload {
                    NodePayload::Directory(_) => {
                        dir_stack.push(child_idx);
                    }
                    NodePayload::Symlink(target) => {
                        symlinks_followed += 1;
                        if symlinks_followed > MAX_SYMLINK_DEPTH {
                            return Err(ImageError::SymlinkLoop);
                        }
                        let target = target.clone();
                        if target.is_empty() {
                            return Err(ImageError::InvalidPath(format!(
                                "overlay path {full_path:?} traverses empty symlink"
                            )));
                        }
                        if target.starts_with(b"/") {
                            dir_stack.truncate(1);
                        }
                        for seg in target.split(|&b| b == b'/').filter(|s| !s.is_empty()).rev() {
                            pending.push(seg.to_vec());
                        }
                    }
                    _ => {
                        return Err(ImageError::InvalidPath(format!(
                            "overlay path {full_path:?} has non-directory parent component {:?}",
                            String::from_utf8_lossy(&comp)
                        )));
                    }
                },
                None => {
                    let new_dir = self.nodes.len();
                    self.nodes.push(DiskNode {
                        kind: InodeKind::Directory,
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        payload: NodePayload::Directory(BTreeMap::new()),
                        xattrs: Vec::new(),
                    });
                    self.insert_dirent(cur, comp, new_dir);
                    dir_stack.push(new_dir);
                }
            }
        }

        Ok(*dir_stack.last().expect("dir_stack always has root"))
    }

    /// Walk the reachable merged tree in deterministic DFS order, validate every name and xattr
    /// against `debugfs` expressibility limits, and compute space/inode metrics.
    fn summarize_and_validate(&self, image: &ImageIndex) -> Result<TreeSummary, ImageError> {
        let mut seen = vec![false; self.nodes.len()];
        let mut special_first_path: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut special_link_counts: HashMap<usize, u32> = HashMap::new();

        let mut summary = TreeSummary {
            inode_count: 0,
            logical_bytes: 0,
            data_blocks: 0,
            dir_blocks: 4, // /lost+found
            symlink_blocks: 0,
            xattr_blocks: 0,
            extent_count: 0,
            max_path_len: 0,
        };

        // Explicit DFS stack of (node_idx, absolute_path_bytes).
        let mut stack: Vec<(usize, Vec<u8>)> = vec![(0, b"/".to_vec())];

        while let Some((node_idx, abs_path)) = stack.pop() {
            let node = &self.nodes[node_idx];
            summary.max_path_len = summary.max_path_len.max(abs_path.len());

            if node.is_special() || node.kind == InodeKind::Symlink {
                if let Some(first_path) = special_first_path.get(&node_idx) {
                    // A second name of a special inode or symlink is one `ln <first> <this>` line.
                    let ln_len = 3 + ss_quoted_len(first_path) + 1 + ss_quoted_len(&abs_path) + 1;
                    if ln_len > DEBUGFS_MAX_LINE_LEN {
                        return Err(ImageError::InvalidPath(format!(
                            "hard-linked special node or symlink path {:?} exceeds debugfs command line limit ({DEBUGFS_MAX_LINE_LEN} bytes)",
                            String::from_utf8_lossy(&abs_path)
                        )));
                    }
                    // Only whether there is a second name is used; an image can name one
                    // inode more often than the counter holds.
                    let count = special_link_counts.entry(node_idx).or_insert(1);
                    *count = count.saturating_add(1);
                } else {
                    special_first_path.insert(node_idx, abs_path.clone());
                    special_link_counts.insert(node_idx, 1);
                }
            }

            if seen[node_idx] {
                continue;
            }
            seen[node_idx] = true;
            summary.inode_count += 1;

            // Validate xattr names for debugfs script compatibility.
            let mut xattr_bytes = 0usize;
            for x in &node.xattrs {
                validate_debugfs_token(&x.name, "xattr name", &abs_path)?;
                xattr_bytes = xattr_bytes.saturating_add(x.name.len() + x.value.len());
            }
            if !node.xattrs.is_empty() {
                summary.xattr_blocks +=
                    ((xattr_bytes as u64).div_ceil(ROOT_DISK_BLOCK_SIZE)).max(1);
            }

            match &node.payload {
                NodePayload::Directory(children) => {
                    // "." (12 bytes) + ".." (12 bytes) + each dirent aligned to 8 bytes.
                    let mut dir_bytes = 24u64;
                    let mut child_items: Vec<(usize, Vec<u8>)> = Vec::with_capacity(children.len());
                    for (name, &child_idx) in children {
                        if name.len() > MAX_NAME_LEN {
                            return Err(ImageError::InvalidPath(format!(
                                "entry name {:?} under {:?} exceeds {MAX_NAME_LEN} bytes",
                                String::from_utf8_lossy(name),
                                String::from_utf8_lossy(&abs_path)
                            )));
                        }
                        let mut child_abs = abs_path.clone();
                        if child_abs.len() > 1 {
                            child_abs.push(b'/');
                        }
                        child_abs.extend_from_slice(name);
                        validate_debugfs_token(name, "path component", &child_abs)?;

                        let rec_len = ((8 + name.len() as u64) + 7) & !7;
                        dir_bytes = dir_bytes.saturating_add(rec_len);
                        child_items.push((child_idx, child_abs));
                    }
                    // Each 4 KiB directory block has 4084 usable bytes (12-byte metadata_csum tail).
                    // Multi-block directories use htree indexing (~50-75% fill + interior blocks).
                    let raw_blocks = dir_bytes.div_ceil(4084).max(1);
                    let est_blocks = if raw_blocks > 1 {
                        raw_blocks.saturating_mul(2)
                    } else {
                        1
                    };
                    summary.dir_blocks = summary.dir_blocks.saturating_add(est_blocks);

                    for item in child_items.into_iter().rev() {
                        stack.push(item);
                    }
                }
                NodePayload::ImageRegular { image_inode, size } => {
                    summary.logical_bytes = summary.logical_bytes.saturating_add(*size);
                    let img_ino = &image.inodes[(image_inode.0 - 1) as usize];
                    let start = img_ino.data_start as usize;
                    let end = start + img_ino.data_len as usize;
                    let extents = &image.extents[start..end];
                    summary.extent_count =
                        summary.extent_count.saturating_add(extents.len() as u64);
                    summary.data_blocks = summary
                        .data_blocks
                        .saturating_add(count_extent_blocks(extents));
                }
                NodePayload::OverlayRegular(bytes) => {
                    let len = bytes.len() as u64;
                    summary.logical_bytes = summary.logical_bytes.saturating_add(len);
                    summary.data_blocks = summary
                        .data_blocks
                        .saturating_add(len.div_ceil(ROOT_DISK_BLOCK_SIZE));
                }
                NodePayload::Symlink(target) => {
                    // No guest reads such a target back; one an overlay entry replaced is gone.
                    if target.is_empty() || target.contains(&0) {
                        return Err(ImageError::InvalidFormat(format!(
                            "symlink {:?} has an empty target or a NUL byte in it",
                            String::from_utf8_lossy(&abs_path)
                        )));
                    }
                    if target.len() > 60 {
                        summary.symlink_blocks += 1;
                    }
                }
                NodePayload::CharDevice { major, minor }
                | NodePayload::BlockDevice { major, minor } => {
                    if *major > MAX_DEV_MAJOR || *minor > MAX_DEV_MINOR {
                        return Err(ImageError::InvalidFormat(format!(
                            "device node {:?} has number {major}:{minor}; a root disk takes a major up to {MAX_DEV_MAJOR} and a minor up to {MAX_DEV_MINOR}",
                            String::from_utf8_lossy(&abs_path)
                        )));
                    }
                }
                NodePayload::Fifo => {}
            }
        }

        // Also check `sif <first_path> links_count <n>` line length for hard-linked special nodes.
        for (&node_idx, &count) in &special_link_counts {
            if count > 1 {
                let first_path = &special_first_path[&node_idx];
                let line_len = 4 + ss_quoted_len(first_path) + 25;
                if line_len > DEBUGFS_MAX_LINE_LEN {
                    return Err(ImageError::InvalidPath(format!(
                        "hard-linked special node or symlink path {:?} exceeds debugfs command line limit ({DEBUGFS_MAX_LINE_LEN} bytes)",
                        String::from_utf8_lossy(first_path)
                    )));
                }
            }
        }

        Ok(summary)
    }

    /// Stage all directories, regular files (with hard links and sparse holes preserved), and
    /// symlinks into `staging_dir` as the invoking user with readable/writable permissions.
    fn stage<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        image: &ImageIndex,
        staging_dir: &Path,
        size_bytes: u64,
    ) -> Result<HashMap<usize, Vec<Vec<u8>>>, ImageError> {
        let mut host_xattrs = HashMap::new();
        strip_host_xattrs(staging_dir, 0, &mut host_xattrs)?;
        let mut staged_first_path: Vec<Option<PathBuf>> = vec![None; self.nodes.len()];
        let mut scratch = vec![0u8; STAGE_BUF_SIZE];
        let mut written_bytes = 0u64;

        enum Frame {
            Dir(usize, PathBuf),
        }

        let mut stack = vec![Frame::Dir(0, staging_dir.to_path_buf())];

        while let Some(Frame::Dir(dir_idx, host_dir)) = stack.pop() {
            let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                unreachable!("Frame::Dir always refers to a directory");
            };

            let mut subdirs: Vec<(usize, PathBuf)> = Vec::new();

            for (name, &child_idx) in children {
                let child = &self.nodes[child_idx];
                if child.is_special() {
                    // Created in debugfs Phase 1 via `mknod`.
                    continue;
                }

                let child_host_path = host_dir.join(bytes_to_os_str(name)?);

                match &child.payload {
                    NodePayload::Directory(_) => {
                        create_private_dir(&child_host_path)?;
                        strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                        subdirs.push((child_idx, child_host_path));
                    }
                    NodePayload::ImageRegular { image_inode, size } => {
                        if let Some(first_path) = &staged_first_path[child_idx] {
                            fs::hard_link(first_path, &child_host_path)?;
                        } else {
                            let img_ino = &image.inodes[(image_inode.0 - 1) as usize];
                            let start = img_ino.data_start as usize;
                            let end = start + img_ino.data_len as usize;
                            let extents = &image.extents[start..end];
                            stage_image_regular(
                                store,
                                &image.refs,
                                extents,
                                *size,
                                &child_host_path,
                                &mut scratch,
                                &mut written_bytes,
                                size_bytes,
                            )?;
                            set_mode_unix(&child_host_path, 0o600)?;
                            strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                            staged_first_path[child_idx] = Some(child_host_path);
                        }
                    }
                    NodePayload::OverlayRegular(bytes) => {
                        if let Some(first_path) = &staged_first_path[child_idx] {
                            fs::hard_link(first_path, &child_host_path)?;
                        } else {
                            stage_overlay_regular(
                                bytes,
                                &child_host_path,
                                &mut written_bytes,
                                size_bytes,
                            )?;
                            set_mode_unix(&child_host_path, 0o600)?;
                            strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                            staged_first_path[child_idx] = Some(child_host_path);
                        }
                    }
                    NodePayload::Symlink(target) => {
                        // `mke2fs -d` does not keep a hard link between symlinks: only the
                        // first name is staged, and debugfs links the others to it.
                        if staged_first_path[child_idx].is_none() {
                            create_symlink_unix(target, &child_host_path)?;
                            strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                            staged_first_path[child_idx] = Some(child_host_path);
                        }
                    }
                    NodePayload::CharDevice { .. }
                    | NodePayload::BlockDevice { .. }
                    | NodePayload::Fifo => unreachable!("skipped above"),
                }
            }

            for (sub_idx, sub_path) in subdirs.into_iter().rev() {
                stack.push(Frame::Dir(sub_idx, sub_path));
            }
        }

        Ok(host_xattrs)
    }

    /// Generate the `debugfs -w -f` script in three deterministic phases:
    /// 1. Special inodes (`mknod`), plus `ln` + `links_count` for every further name of a
    ///    special inode or a symlink
    /// 2. Extended attributes (`ea_rm` for what the host added, `ea_set -f <seq> -- <target> <attr>`)
    /// 3. Inode metadata (`mode`, `uid`, `gid`, `atime`, `ctime`, `mtime`, `crtime`, `*_extra`)
    ///
    /// Uses `cd "./<dir>"` / `cd ".."` so per-file commands address `"./<name>"` (immune to
    /// leading `-`, `<inode>` syntax, and `BUFSIZ` path-length limits, and O(1) directory lookup).
    fn write_debugfs_script(
        &self,
        script_path: &Path,
        xattr_dir: &Path,
        host_xattrs: &HashMap<usize, Vec<Vec<u8>>>,
    ) -> Result<(u64, u64), ImageError> {
        let (has_special, has_xattr, relink) = self.compute_subtree_flags(host_xattrs);
        let file = File::create(script_path)?;
        let mut w = BufWriter::with_capacity(64 * 1024, file);

        // Phase 1: special nodes (`mknod` + `ln` + `links_count`).
        let mut special_inode_count = 0u64;
        if has_special[0] {
            let mut special_first_path: HashMap<usize, Vec<u8>> = HashMap::new();
            let mut deferred_links: Vec<(usize, Vec<u8>)> = Vec::new();
            let mut link_counts: HashMap<usize, u32> = HashMap::new();

            enum Walk {
                EnterDir(usize, Vec<u8>, Vec<u8>), // (node_idx, name, abs_path)
                DirBody(usize, Vec<u8>),           // (node_idx, abs_path)
                LeaveDir,
            }

            let mut stack = vec![Walk::DirBody(0, b"/".to_vec())];
            while let Some(frame) = stack.pop() {
                match frame {
                    Walk::EnterDir(dir_idx, name, abs_path) => {
                        w.write_all(b"cd ")?;
                        write_ss_quoted_dot_slash(&mut w, &name)?;
                        w.write_all(b"\n")?;
                        stack.push(Walk::LeaveDir);
                        stack.push(Walk::DirBody(dir_idx, abs_path));
                    }
                    Walk::LeaveDir => {
                        w.write_all(b"cd \"..\"\n")?;
                    }
                    Walk::DirBody(dir_idx, abs_path) => {
                        let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                            continue;
                        };
                        let mut subdirs = Vec::new();
                        for (name, &child_idx) in children {
                            let child = &self.nodes[child_idx];
                            if child.is_special() || relink[child_idx] {
                                let mut child_abs = abs_path.clone();
                                if child_abs.len() > 1 {
                                    child_abs.push(b'/');
                                }
                                child_abs.extend_from_slice(name);

                                if let std::collections::hash_map::Entry::Vacant(e) =
                                    special_first_path.entry(child_idx)
                                {
                                    // A symlink's first name is already there from staging.
                                    if child.is_special() {
                                        w.write_all(b"mknod ")?;
                                        write_ss_quoted(&mut w, name)?;
                                        match child.payload {
                                            NodePayload::CharDevice { major, minor } => {
                                                writeln!(w, " c {major} {minor}")?;
                                            }
                                            NodePayload::BlockDevice { major, minor } => {
                                                writeln!(w, " b {major} {minor}")?;
                                            }
                                            NodePayload::Fifo => {
                                                w.write_all(b" p\n")?;
                                            }
                                            _ => unreachable!("is_special"),
                                        }
                                        special_inode_count += 1;
                                    }
                                    e.insert(child_abs);
                                    link_counts.insert(child_idx, 1);
                                } else {
                                    deferred_links.push((child_idx, child_abs));
                                    *link_counts.entry(child_idx).or_insert(1) += 1;
                                }
                            } else if child.kind == InodeKind::Directory && has_special[child_idx] {
                                let mut child_abs = abs_path.clone();
                                if child_abs.len() > 1 {
                                    child_abs.push(b'/');
                                }
                                child_abs.extend_from_slice(name);
                                subdirs.push((child_idx, name.clone(), child_abs));
                            }
                        }
                        for (sub_idx, sub_name, sub_abs) in subdirs.into_iter().rev() {
                            stack.push(Walk::EnterDir(sub_idx, sub_name, sub_abs));
                        }
                    }
                }
            }

            if !deferred_links.is_empty() {
                w.write_all(b"cd \"/\"\n")?;
                for (node_idx, link_abs) in &deferred_links {
                    let first_abs = &special_first_path[node_idx];
                    w.write_all(b"ln ")?;
                    write_ss_quoted(&mut w, first_abs)?;
                    w.write_all(b" ")?;
                    write_ss_quoted(&mut w, link_abs)?;
                    w.write_all(b"\n")?;
                }
                let mut updated = vec![false; self.nodes.len()];
                for (node_idx, _) in &deferred_links {
                    if !updated[*node_idx] {
                        updated[*node_idx] = true;
                        let first_abs = &special_first_path[node_idx];
                        let nlink = link_counts[node_idx];
                        w.write_all(b"sif ")?;
                        write_ss_quoted(&mut w, first_abs)?;
                        writeln!(w, " links_count {nlink}")?;
                    }
                }
            }
        }

        // Phase 2: extended attributes (`ea_set -f <seq> -- <target> <attr>`).
        let mut xattr_count = 0u64;
        if has_xattr[0] {
            let mut xattr_visited = vec![false; self.nodes.len()];

            // Root xattrs first (if any).
            xattr_visited[0] = true;
            write_xattr_cmds(
                &mut w,
                xattr_dir,
                &mut xattr_count,
                None,
                &self.nodes[0],
                host_xattrs.get(&0),
            )?;

            enum Walk {
                EnterDir(usize, Vec<u8>),
                DirBody(usize),
                LeaveDir,
            }

            let mut stack = vec![Walk::DirBody(0)];
            while let Some(frame) = stack.pop() {
                match frame {
                    Walk::EnterDir(dir_idx, name) => {
                        w.write_all(b"cd ")?;
                        write_ss_quoted_dot_slash(&mut w, &name)?;
                        w.write_all(b"\n")?;
                        stack.push(Walk::LeaveDir);
                        stack.push(Walk::DirBody(dir_idx));
                    }
                    Walk::LeaveDir => {
                        w.write_all(b"cd \"..\"\n")?;
                    }
                    Walk::DirBody(dir_idx) => {
                        let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                            continue;
                        };
                        let mut subdirs = Vec::new();
                        for (name, &child_idx) in children {
                            let child = &self.nodes[child_idx];
                            if !xattr_visited[child_idx] {
                                xattr_visited[child_idx] = true;
                                write_xattr_cmds(
                                    &mut w,
                                    xattr_dir,
                                    &mut xattr_count,
                                    Some(name),
                                    child,
                                    host_xattrs.get(&child_idx),
                                )?;
                            }
                            if child.kind == InodeKind::Directory && has_xattr[child_idx] {
                                subdirs.push((child_idx, name.clone()));
                            }
                        }
                        for (sub_idx, sub_name) in subdirs.into_iter().rev() {
                            stack.push(Walk::EnterDir(sub_idx, sub_name));
                        }
                    }
                }
            }
        }

        // Phase 3: inode metadata (`mode`, `uid`, `gid`, timestamps) on every unique inode.
        {
            let mut meta_visited = vec![false; self.nodes.len()];
            let (fake_lo, fake_extra) = encode_ext4_time(E2FSPROGS_FAKE_TIME_SECS, 0);

            enum Walk {
                EnterDir(usize, Vec<u8>),
                DirBody(usize),
                LeaveDir,
            }

            let mut stack = vec![Walk::DirBody(0)];
            while let Some(frame) = stack.pop() {
                match frame {
                    Walk::EnterDir(dir_idx, name) => {
                        w.write_all(b"cd ")?;
                        write_ss_quoted_dot_slash(&mut w, &name)?;
                        w.write_all(b"\n")?;
                        stack.push(Walk::LeaveDir);
                        stack.push(Walk::DirBody(dir_idx));
                    }
                    Walk::LeaveDir => {
                        w.write_all(b"cd \"..\"\n")?;
                    }
                    Walk::DirBody(dir_idx) => {
                        let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                            continue;
                        };
                        let mut subdirs = Vec::new();
                        for (name, &child_idx) in children {
                            if !meta_visited[child_idx] {
                                meta_visited[child_idx] = true;
                                write_inode_meta_cmds(
                                    &mut w,
                                    Some(name),
                                    &self.nodes[child_idx],
                                    fake_lo,
                                    fake_extra,
                                )?;
                            }
                            if self.nodes[child_idx].kind == InodeKind::Directory {
                                subdirs.push((child_idx, name.clone()));
                            }
                        }
                        for (sub_idx, sub_name) in subdirs.into_iter().rev() {
                            stack.push(Walk::EnterDir(sub_idx, sub_name));
                        }
                    }
                }
            }

            // Root inode metadata last (cwd is back at "/").
            meta_visited[0] = true;
            write_inode_meta_cmds(&mut w, None, &self.nodes[0], fake_lo, fake_extra)?;
        }

        w.flush()?;
        Ok((xattr_count, special_inode_count))
    }

    /// Bottom-up pass marking which directory subtrees contain any special node or any xattr, so
    /// Phases 1 and 2 skip empty subtrees cleanly.
    ///
    /// The third list marks symlinks with more than one name: their further names are linked by
    /// the script, so their directories count as holding a special node.
    fn compute_subtree_flags(
        &self,
        host_xattrs: &HashMap<usize, Vec<Vec<u8>>>,
    ) -> (Vec<bool>, Vec<bool>, Vec<bool>) {
        let n = self.nodes.len();
        let mut names = vec![0u32; n];
        for node in &self.nodes {
            if let NodePayload::Directory(children) = &node.payload {
                for &child_idx in children.values() {
                    names[child_idx] += 1;
                }
            }
        }
        let relink: Vec<bool> = (0..n)
            .map(|idx| self.nodes[idx].kind == InodeKind::Symlink && names[idx] > 1)
            .collect();
        let mut order = Vec::new();
        let mut seen = vec![false; n];
        let mut stack = vec![0usize];
        while let Some(idx) = stack.pop() {
            if seen[idx] {
                continue;
            }
            seen[idx] = true;
            order.push(idx);
            if let NodePayload::Directory(children) = &self.nodes[idx].payload {
                for &child_idx in children.values() {
                    if !seen[child_idx] {
                        stack.push(child_idx);
                    }
                }
            }
        }

        // A node's own flags first: one with names in several directories is reached through
        // one of them only, and the others must see its flags whatever the order.
        let mut has_special: Vec<bool> = (0..n)
            .map(|idx| self.nodes[idx].is_special() || relink[idx])
            .collect();
        let mut has_xattr: Vec<bool> = (0..n)
            .map(|idx| !self.nodes[idx].xattrs.is_empty() || host_xattrs.contains_key(&idx))
            .collect();
        for &idx in order.iter().rev() {
            if let NodePayload::Directory(children) = &self.nodes[idx].payload {
                for &child_idx in children.values() {
                    has_special[idx] |= has_special[child_idx];
                    has_xattr[idx] |= has_xattr[child_idx];
                }
            }
        }
        (has_special, has_xattr, relink)
    }
}

// ---------------------------------------------------------------------------
// Staging helpers
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn stage_image_regular<S: BlobStore + ?Sized>(
    store: &S,
    refs: &[BlobId],
    extents: &[crate::format::ImageExtent],
    size: u64,
    dst: &Path,
    scratch: &mut [u8],
    written_bytes: &mut u64,
    size_bytes: u64,
) -> Result<(), ImageError> {
    let mut file = create_staged_file(dst)?;
    if size == 0 {
        return Ok(());
    }
    file.set_len(size)?;
    let mut file_pos = 0u64;

    for ext in extents {
        let blob_id = refs[ext.ref_index as usize];
        let mut remaining = ext.len as usize;
        let mut cur_blob_off = u64::from(ext.blob_offset);
        let mut cur_file_off = ext.file_offset;

        while remaining > 0 {
            let n = remaining.min(scratch.len());
            let buf = &mut scratch[..n];
            store.get_range_into(&blob_id, cur_blob_off, buf)?;
            write_sparse_slice(
                &mut file,
                &mut file_pos,
                cur_file_off,
                buf,
                written_bytes,
                size_bytes,
            )?;
            cur_blob_off += n as u64;
            cur_file_off += n as u64;
            remaining -= n;
        }
    }

    Ok(())
}

fn stage_overlay_regular(
    bytes: &[u8],
    dst: &Path,
    written_bytes: &mut u64,
    size_bytes: u64,
) -> Result<(), ImageError> {
    let mut file = create_staged_file(dst)?;
    if bytes.is_empty() {
        return Ok(());
    }
    file.set_len(bytes.len() as u64)?;
    let mut file_pos = 0u64;
    write_sparse_slice(
        &mut file,
        &mut file_pos,
        0,
        bytes,
        written_bytes,
        size_bytes,
    )
}

/// Write `data` to `file` at `file_offset`, skipping all-zero 4 KiB blocks so sparse holes stay
/// unallocated in staging, and enforcing `written_bytes <= size_bytes`.
fn write_sparse_slice(
    file: &mut File,
    file_pos: &mut u64,
    mut file_offset: u64,
    mut data: &[u8],
    written_bytes: &mut u64,
    size_bytes: u64,
) -> Result<(), ImageError> {
    while !data.is_empty() {
        // Split on 4 KiB boundaries when aligned so whole-block zero runs stay holes.
        let step = if file_offset.is_multiple_of(ROOT_DISK_BLOCK_SIZE)
            && data.len() >= ROOT_DISK_BLOCK_SIZE as usize
        {
            ROOT_DISK_BLOCK_SIZE as usize
        } else {
            let until_next = (ROOT_DISK_BLOCK_SIZE - (file_offset % ROOT_DISK_BLOCK_SIZE)) as usize;
            data.len().min(until_next)
        };
        let chunk = &data[..step];
        if !is_all_zero(chunk) {
            *written_bytes = written_bytes.saturating_add(step as u64);
            if *written_bytes > size_bytes {
                return Err(ImageError::RootDiskTooSmall {
                    requested: size_bytes,
                    required: *written_bytes,
                    detail: format!(
                        "staged data bytes ({}) would exceed size_bytes ({size_bytes})",
                        *written_bytes
                    ),
                });
            }
            if *file_pos != file_offset {
                file.seek(SeekFrom::Start(file_offset))?;
                *file_pos = file_offset;
            }
            file.write_all(chunk)?;
            *file_pos += step as u64;
        }
        file_offset += step as u64;
        data = &data[step..];
    }
    Ok(())
}

pub(crate) fn is_all_zero(bytes: &[u8]) -> bool {
    let (prefix, middle, suffix) = {
        let len = bytes.len();
        let mut i = 0;
        while i < len && i < 8 && !std::ptr::from_ref(&bytes[i]).addr().is_multiple_of(8) {
            i += 1;
        }
        let mid_end = i + ((len - i) / 8) * 8;
        (&bytes[..i], &bytes[i..mid_end], &bytes[mid_end..])
    };
    if prefix.iter().any(|&b| b != 0) || suffix.iter().any(|&b| b != 0) {
        return false;
    }
    let (chunks, _) = middle.as_chunks::<8>();
    chunks.iter().all(|c| u64::from_ne_bytes(*c) == 0)
}

// ---------------------------------------------------------------------------
// debugfs script formatting & quoting
// ---------------------------------------------------------------------------

fn validate_debugfs_token(
    bytes: &[u8],
    what: &'static str,
    context_path: &[u8],
) -> Result<(), ImageError> {
    if bytes.is_empty() {
        return Err(ImageError::InvalidPath(format!(
            "empty {what} at {:?}",
            String::from_utf8_lossy(context_path)
        )));
    }
    if bytes.contains(&0) {
        return Err(ImageError::InvalidPath(format!(
            "{what} at {:?} contains NUL byte",
            String::from_utf8_lossy(context_path)
        )));
    }
    if bytes.contains(&b'\n') || bytes.contains(&b'\r') {
        return Err(ImageError::InvalidPath(format!(
            "{what} at {:?} contains newline or carriage return, which debugfs cannot express",
            String::from_utf8_lossy(context_path)
        )));
    }
    Ok(())
}

/// Length of `bytes` when quoted for e2fsprogs `libss` (`ss_parse`): wrapped in `"..."` with
/// every `"` doubled to `""`.
fn ss_quoted_len(bytes: &[u8]) -> usize {
    2 + bytes.len() + bytes.iter().filter(|&&b| b == b'"').count()
}

/// Write `bytes` quoted for e2fsprogs `libss` (`ss_parse`): wrapped in `"..."` with every `"`
/// doubled to `""`. Backslashes are literal in `ss_parse` and MUST NOT be escaped.
fn write_ss_quoted<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    w.write_all(b"\"")?;
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            w.write_all(&bytes[start..=i])?;
            w.write_all(b"\"")?;
            start = i + 1;
        }
    }
    w.write_all(&bytes[start..])?;
    w.write_all(b"\"")
}

/// Write `"./<name>"` quoted for `libss` so names starting with `-` or `<` are always treated as
/// relative filenames in `cwd` rather than flags or `<inode>` references.
fn write_ss_quoted_dot_slash<W: Write>(w: &mut W, name: &[u8]) -> io::Result<()> {
    w.write_all(b"\"./")?;
    let mut start = 0;
    for (i, &b) in name.iter().enumerate() {
        if b == b'"' {
            w.write_all(&name[start..=i])?;
            w.write_all(b"\"")?;
            start = i + 1;
        }
    }
    w.write_all(&name[start..])?;
    w.write_all(b"\"")
}

fn write_xattr_cmd<W: Write>(
    w: &mut W,
    xattr_dir: &Path,
    xattr_seq: &mut u64,
    rel_name: Option<&[u8]>,
    xattr: &ImageXattr,
) -> Result<(), ImageError> {
    let seq = *xattr_seq;
    *xattr_seq += 1;
    let file_name = format!("{seq}");
    fs::write(xattr_dir.join(&file_name), &xattr.value)?;

    write!(w, "ea_set -f \"{file_name}\" -- ")?;
    match rel_name {
        Some(name) => write_ss_quoted_dot_slash(w, name)?,
        None => w.write_all(b"\"/\"")?,
    }
    w.write_all(b" ")?;
    write_ss_quoted(w, &xattr.name)?;
    w.write_all(b"\n")?;
    Ok(())
}

/// The xattr commands of one inode: `ea_rm` for what the host kept on its staged entry and the
/// image does not set, then one `ea_set` per attribute of the image.
fn write_xattr_cmds<W: Write>(
    w: &mut W,
    xattr_dir: &Path,
    xattr_seq: &mut u64,
    rel_name: Option<&[u8]>,
    node: &DiskNode,
    host: Option<&Vec<Vec<u8>>>,
) -> Result<(), ImageError> {
    for name in host.into_iter().flatten() {
        if node.xattrs.iter().any(|x| x.name == *name) {
            continue;
        }
        validate_debugfs_token(name, "host xattr name", rel_name.unwrap_or(b"/"))?;
        w.write_all(b"ea_rm ")?;
        match rel_name {
            Some(rel) => write_ss_quoted_dot_slash(w, rel)?,
            None => w.write_all(b"\"/\"")?,
        }
        w.write_all(b" ")?;
        write_ss_quoted(w, name)?;
        w.write_all(b"\n")?;
    }
    for x in &node.xattrs {
        write_xattr_cmd(w, xattr_dir, xattr_seq, rel_name, x)?;
    }
    Ok(())
}

fn write_inode_meta_cmds<W: Write>(
    w: &mut W,
    rel_name: Option<&[u8]>,
    node: &DiskNode,
    fake_lo: u32,
    fake_extra: u32,
) -> io::Result<()> {
    let (mtime_lo, mtime_extra) = encode_ext4_time(node.mtime_sec, node.mtime_nsec);
    let full_mode = node.full_mode();

    let mut write_field = |field: &[u8], val: &str| -> io::Result<()> {
        w.write_all(b"sif ")?;
        match rel_name {
            Some(name) => write_ss_quoted_dot_slash(w, name)?,
            None => w.write_all(b"\"/\"")?,
        }
        w.write_all(b" ")?;
        w.write_all(field)?;
        w.write_all(b" ")?;
        w.write_all(val.as_bytes())?;
        w.write_all(b"\n")
    };

    write_field(b"mode", &format!("0{full_mode:06o}"))?;
    write_field(b"uid", &node.uid.to_string())?;
    write_field(b"gid", &node.gid.to_string())?;
    write_field(b"atime", &format!("0x{mtime_lo:08x}"))?;
    write_field(b"ctime", &format!("0x{mtime_lo:08x}"))?;
    write_field(b"mtime", &format!("0x{mtime_lo:08x}"))?;
    write_field(b"crtime", &format!("0x{fake_lo:08x}"))?;
    // `sif <time> 0x<lo>` parses the value as an unsigned 64-bit timestamp, so bit 31 set
    // (pre-1970 negative timestamps) writes epoch=1 into `<time>_extra`; always write
    // `<time>_extra` whenever `mtime_extra != 0` or bit 31 of `mtime_lo` is set.
    if mtime_extra != 0 || (mtime_lo & 0x8000_0000) != 0 {
        let extra_hex = format!("0x{mtime_extra:08x}");
        write_field(b"atime_extra", &extra_hex)?;
        write_field(b"ctime_extra", &extra_hex)?;
        write_field(b"mtime_extra", &extra_hex)?;
    }
    if fake_extra != 0 || (fake_lo & 0x8000_0000) != 0 {
        write_field(b"crtime_extra", &format!("0x{fake_extra:08x}"))?;
    }
    Ok(())
}

/// Encode `(sec, nsec)` into ext4's `(i_mtime, i_mtime_extra)` pair, clamping seconds to ext4's
/// 34-bit signed range (`1901-12-13`..`2446-05-10`).
pub(crate) fn encode_ext4_time(sec: i64, nsec: u32) -> (u32, u32) {
    let clamped = sec.clamp(EXT4_MIN_TIME_SEC, EXT4_MAX_TIME_SEC);
    let lo = clamped as u32;
    let epoch = (((clamped - i64::from(clamped as i32)) >> 32) & 0x3) as u32;
    let extra = (nsec.min(999_999_999) << 2) | epoch;
    (lo, extra)
}

// ---------------------------------------------------------------------------
// Path parsing & size estimation
// ---------------------------------------------------------------------------

/// Parse an overlay entry path into validated raw path components (empty for `"/"`).
/// Refuses relative paths, NUL bytes, `.` / `..` segments, newlines/CR, and over-long names.
fn parse_overlay_path(raw: &str) -> Result<Vec<Vec<u8>>, ImageError> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Err(ImageError::InvalidPath(
            "overlay path must not be empty".into(),
        ));
    }
    if bytes.contains(&0) {
        return Err(ImageError::InvalidPath(format!(
            "overlay path {raw:?} contains NUL byte"
        )));
    }
    if !bytes.starts_with(b"/") {
        return Err(ImageError::InvalidPath(format!(
            "overlay path {raw:?} must be an absolute path starting with '/'"
        )));
    }

    let mut parts = Vec::new();
    for seg in bytes.split(|&b| b == b'/') {
        if seg.is_empty() {
            continue;
        }
        if seg == b"." || seg == b".." {
            return Err(ImageError::InvalidPath(format!(
                "overlay path {raw:?} escapes root or contains '.' / '..' segment"
            )));
        }
        if seg.len() > MAX_NAME_LEN {
            return Err(ImageError::InvalidPath(format!(
                "overlay path {raw:?} has component exceeding {MAX_NAME_LEN} bytes"
            )));
        }
        validate_debugfs_token(seg, "overlay path component", bytes)?;
        parts.push(seg.to_vec());
    }
    Ok(parts)
}

/// Count distinct 4 KiB blocks covered by a sorted, non-overlapping list of `ImageExtent`s.
fn count_extent_blocks(extents: &[crate::format::ImageExtent]) -> u64 {
    let mut blocks = 0u64;
    let mut last_end_block: Option<u64> = None;
    for ext in extents {
        if ext.len == 0 {
            continue;
        }
        let start_blk = ext.file_offset / ROOT_DISK_BLOCK_SIZE;
        let end_blk = (ext.file_offset + u64::from(ext.len) - 1) / ROOT_DISK_BLOCK_SIZE;
        let effective_start = match last_end_block {
            Some(prev) if start_blk <= prev => prev + 1,
            _ => start_blk,
        };
        if effective_start <= end_blk {
            blocks = blocks.saturating_add(end_blk - effective_start + 1);
            last_end_block = Some(end_blk);
        }
    }
    blocks
}

fn target_inode_count(reachable_inodes: u64) -> u64 {
    // 11 ext4 reserved inodes + /lost+found + headroom for guest writes.
    let headroom = (reachable_inodes / 10).max(64);
    reachable_inodes.saturating_add(16).saturating_add(headroom)
}

fn estimate_min_disk_bytes(summary: &TreeSummary) -> u64 {
    let extent_tree_blocks = summary.extent_count / 340;
    let content_blocks = summary
        .data_blocks
        .saturating_add(summary.dir_blocks)
        .saturating_add(summary.symlink_blocks)
        .saturating_add(summary.xattr_blocks)
        .saturating_add(extent_tree_blocks);
    let content_bytes = content_blocks.saturating_mul(ROOT_DISK_BLOCK_SIZE);

    let inodes_needed = target_inode_count(summary.inode_count);
    let inode_table_bytes = round_up_block(inodes_needed.saturating_mul(256));

    let base = content_bytes.saturating_add(inode_table_bytes);
    // 10% margin + 2 MiB for superblocks, group descriptors, bitmaps, and resize_inode.
    let tentative = base
        .saturating_add(base / 10)
        .saturating_add(2 * 1024 * 1024);

    // Account for mke2fs default ext4 journal size cliffs (measured on e2fsprogs 1.47.0):
    //   < 8 MiB: no journal
    //   8..128 MiB: 4 MiB journal
    //   128..512 MiB: 16 MiB journal
    //   512 MiB..2 GiB: 32 MiB journal
    //   >= 2 GiB: 128 MiB journal
    const MIB: u64 = 1024 * 1024;
    let journal_bytes = if tentative <= 4 * MIB {
        0
    } else if tentative + 4 * MIB < 128 * MIB {
        4 * MIB
    } else if tentative + 16 * MIB < 512 * MIB {
        16 * MIB
    } else if tentative + 32 * MIB < 2048 * MIB {
        32 * MIB
    } else {
        128 * MIB
    };

    // Extra 2% for default inode table if default bytes-per-inode exceeds `inodes_needed`.
    let total = tentative
        .saturating_add(journal_bytes)
        .saturating_add(tentative / 50);

    round_up_block(total.max(MIN_EXT4_DISK_BYTES))
}

const fn round_up_block(bytes: u64) -> u64 {
    let rem = bytes % ROOT_DISK_BLOCK_SIZE;
    if rem == 0 {
        bytes
    } else {
        bytes.saturating_add(ROOT_DISK_BLOCK_SIZE - rem)
    }
}

// ---------------------------------------------------------------------------
// Deterministic UUID derivation
// ---------------------------------------------------------------------------

fn derive_uuid_bytes(domain: &[u8], key: &Digest) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(domain);
    h.update(key);
    let digest: [u8; 32] = h.finalize().into();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    // Set RFC 4122 version 4 and variant 1 bits.
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    b
}

fn derive_uuid(domain: &[u8], key: &Digest) -> String {
    let b = derive_uuid_bytes(domain, key);
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

// ---------------------------------------------------------------------------
// External tool execution (mke2fs, debugfs) with timeout & cleanup
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn run_mke2fs(
    mke2fs: &Path,
    mke2fs_conf: &Path,
    staging_dir: &Path,
    img_path: &Path,
    fs_uuid: &str,
    hash_seed: &str,
    fake_time: &str,
    size_bytes: u64,
    reachable_inodes: u64,
    min_size: u64,
    timeout: Duration,
) -> Result<(), ImageError> {
    let mut cmd = Command::new(mke2fs);
    cmd.env_clear()
        .env("MKE2FS_CONFIG", mke2fs_conf)
        .env("E2FSPROGS_FAKE_TIME", fake_time)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args(["-t", "ext4", "-b", "4096", "-U", fs_uuid, "-E"])
        .arg(format!(
            "hash_seed={hash_seed},root_owner=0:0,lazy_itable_init=0,lazy_journal_init=0,nodiscard"
        ));

    // `MKE2FS_CONF` gives one inode per 16 KiB at every size. If the merged tree needs more
    // inodes than that, request an explicit inode count.
    let needed_inodes = target_inode_count(reachable_inodes);
    let default_inodes_floor = size_bytes / 16_384;
    if needed_inodes > default_inodes_floor {
        let n = u32::try_from(needed_inodes).map_err(|_| ImageError::RootDiskTooSmall {
            requested: size_bytes,
            required: min_size,
            detail: format!("inode count {needed_inodes} exceeds ext4 u32 limit"),
        })?;
        cmd.arg("-N").arg(n.to_string());
    }

    cmd.arg("-d").arg(staging_dir).arg("-F").arg(img_path);

    let (status, stderr) = run_command_with_timeout(cmd, "mke2fs", timeout)?;
    if !status.success() {
        let msg = stderr.trim().to_owned();
        if is_mke2fs_out_of_space(&msg) {
            return Err(ImageError::RootDiskTooSmall {
                requested: size_bytes,
                required: min_size.max(size_bytes.saturating_add(ROOT_DISK_BLOCK_SIZE)),
                detail: msg,
            });
        }
        return Err(ImageError::RootDiskToolFailed {
            tool: "mke2fs",
            detail: format!("exited with {status}: {msg}"),
        });
    }
    Ok(())
}

fn is_mke2fs_out_of_space(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "could not allocate block",
        "could not allocate inode",
        "not enough space",
        "no space left on device",
        "filesystem too small",
        "blocks_count too small",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn run_debugfs(
    debugfs: &Path,
    script_path: &Path,
    xattr_dir: &Path,
    img_path: &Path,
    fake_time: &str,
    timeout: Duration,
) -> Result<(), ImageError> {
    // It runs in `xattr_dir`, where a path relative to this process means something else.
    let mut cmd = Command::new(debugfs);
    cmd.current_dir(xattr_dir)
        .env_clear()
        .env("E2FSPROGS_FAKE_TIME", fake_time)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .arg("-w")
        .arg("-f")
        .arg(path::absolute(script_path)?)
        .arg(path::absolute(img_path)?);

    let (status, stderr) = run_command_with_timeout(cmd, "debugfs", timeout)?;
    let unexpected: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("debugfs "))
        .collect();
    if !status.success() || !unexpected.is_empty() {
        let detail = if unexpected.is_empty() {
            format!("exited with {status}: {}", stderr.trim())
        } else {
            format!("exited with {status}: {}", unexpected.join("; "))
        };
        return Err(ImageError::RootDiskToolFailed {
            tool: "debugfs",
            detail,
        });
    }
    Ok(())
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still active")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_command_with_timeout(
    mut cmd: Command,
    tool: &'static str,
    timeout: Duration,
) -> Result<(ExitStatus, String), ImageError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| ImageError::RootDiskToolFailed {
        tool,
        detail: format!("failed to spawn: {e}"),
    })?;

    let stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stderr_thread = thread::spawn(move || read_capped(stderr_pipe, MAX_CAPTURED_STDERR_BYTES));

    let mut guard = ChildGuard::new(child);
    let deadline = Instant::now() + timeout;
    let mut poll_sleep = Duration::from_millis(2);

    let status = loop {
        match guard.as_mut().try_wait() {
            Ok(Some(status)) => {
                guard.disarm();
                break status;
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = guard.as_mut().kill();
                    let _ = guard.as_mut().wait();
                    guard.disarm();
                    let _ = stderr_thread.join();
                    return Err(ImageError::RootDiskToolFailed {
                        tool,
                        detail: format!("timed out after {timeout:?}"),
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(poll_sleep.min(remaining));
                poll_sleep = (poll_sleep * 2).min(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(ImageError::RootDiskToolFailed {
                    tool,
                    detail: format!("failed while waiting: {e}"),
                });
            }
        }
    };

    let stderr_bytes = stderr_thread.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    Ok((status, stderr))
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = n.min(cap - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tool discovery, unique paths, RAII guards, Unix helpers
// ---------------------------------------------------------------------------

fn find_executable_in(name: &str, path_dirs: &[PathBuf], extra_dirs: &[&Path]) -> Option<PathBuf> {
    for dir in path_dirs
        .iter()
        .map(PathBuf::as_path)
        .chain(extra_dirs.iter().copied())
    {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

#[cfg(unix)]
fn bytes_to_os_str(bytes: &[u8]) -> Result<&OsStr, ImageError> {
    Ok(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn bytes_to_os_str(bytes: &[u8]) -> Result<&OsStr, ImageError> {
    let s = std::str::from_utf8(bytes)
        .map_err(|_| ImageError::InvalidPath("non-UTF-8 path not supported on non-Unix".into()))?;
    Ok(OsStr::new(s))
}

#[cfg(unix)]
fn set_mode_unix(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode_unix(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn create_symlink_unix(target: &[u8], dst: &Path) -> Result<(), ImageError> {
    symlink(OsStr::from_bytes(target), dst)?;
    Ok(())
}

#[cfg(not(unix))]
fn create_symlink_unix(_target: &[u8], _dst: &Path) -> Result<(), ImageError> {
    Err(ImageError::InvalidFormat(
        "symlinks are only supported on Unix".into(),
    ))
}

#[cfg(unix)]
fn allocated_file_bytes(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.blocks().saturating_mul(512))
}

#[cfg(not(unix))]
fn allocated_file_bytes(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.len())
}

/// A directory nobody else on the host can enter, from the moment it exists.
#[cfg(unix)]
fn create_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    set_mode_unix(path, 0o700)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

/// A new file for the owner only; an entry already at `path` is an error, never followed.
#[cfg(unix)]
fn create_staged_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_staged_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Removes the extended attributes the host gave a staged entry, such as an ACL inherited from
/// the work directory: `mke2fs -d` would copy them onto the disk. What the host will not let go
/// of (a security label) is recorded for the script to remove from the disk instead.
fn strip_host_xattrs(
    path: &Path,
    node_idx: usize,
    kept: &mut HashMap<usize, Vec<Vec<u8>>>,
) -> io::Result<()> {
    let names = remove_host_xattrs(path)?;
    if !names.is_empty() {
        kept.insert(node_idx, names);
    }
    Ok(())
}

/// The names that could not be removed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_host_xattrs(path: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut buf = vec![0u8; 1024];
    let len = loop {
        match rustix::fs::llistxattr(path, buf.as_mut_slice()) {
            Ok(len) => break len,
            Err(rustix::io::Errno::RANGE) => buf.resize(buf.len() * 4, 0),
            Err(rustix::io::Errno::NOTSUP) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        }
    };
    Ok(buf[..len]
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .filter(|name| rustix::fs::lremovexattr(path, *name).is_err())
        .map(<[u8]>::to_vec)
        .collect())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn remove_host_xattrs(_path: &Path) -> io::Result<Vec<Vec<u8>>> {
    Ok(Vec::new())
}

fn create_unique_work_dir(parent: &Path) -> io::Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!(".vd-{pid}-{seq}"));
        match create_private_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "failed to allocate unique vivid disk work directory",
    ))
}

fn unique_sibling_tmp_path(out: &Path) -> Result<PathBuf, ImageError> {
    let file_name = out
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| ImageError::InvalidPath(format!("invalid output path {}", out.display())))?;
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!("{}{pid}-{seq}", sibling_tmp_prefix(file_name))))
}

fn sibling_tmp_prefix(file_name: &str) -> String {
    format!(".{file_name}.tmp-")
}

struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RemoveFileOnDrop(Option<PathBuf>);

impl RemoveFileOnDrop {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

// Keep ROOT_INODE_ID referenced for clarity in unit tests.
const _ROOT_ID_CHECK: ImageInodeId = ROOT_INODE_ID;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_ext4_time_handles_negative_zero_2038_and_clamping() {
        assert_eq!(encode_ext4_time(0, 0), (0, 0));
        assert_eq!(encode_ext4_time(-1, 0), (0xffff_ffff, 0));
        assert_eq!(encode_ext4_time(-86_400, 0), (0xfffe_ae80, 0));
        assert_eq!(encode_ext4_time(i64::from(i32::MAX), 0), (0x7fff_ffff, 0));
        assert_eq!(
            encode_ext4_time(i64::from(i32::MAX) + 1, 0),
            (0x8000_0000, 1)
        );
        assert_eq!(
            encode_ext4_time(4_102_444_800, 123_456_789),
            (0xf486_5700, (123_456_789 << 2) | 1)
        );
        assert_eq!(encode_ext4_time(EXT4_MAX_TIME_SEC, 0), (0x7fff_ffff, 3));
        assert_eq!(encode_ext4_time(i64::MAX, 0), (0x7fff_ffff, 3));
        assert_eq!(encode_ext4_time(i64::MIN, 0), (0x8000_0000, 0));
    }

    #[test]
    fn host_attributes_the_image_does_not_set_are_removed_by_the_script() {
        let dir = env::temp_dir().join(format!(
            "rvisor-vdisk-unit-{}-{}",
            std::process::id(),
            UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let _guard = RemoveDirOnDrop(dir.clone());
        let node = DiskNode {
            kind: InodeKind::Regular,
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            payload: NodePayload::OverlayRegular(Vec::new()),
            xattrs: vec![ImageXattr {
                name: b"user.keep".to_vec(),
                value: b"v".to_vec(),
            }],
        };
        let host = vec![b"security.selinux".to_vec(), b"user.keep".to_vec()];
        let mut script = Vec::new();
        let mut seq = 0;
        write_xattr_cmds(&mut script, &dir, &mut seq, Some(b"f"), &node, Some(&host)).unwrap();
        write_xattr_cmds(&mut script, &dir, &mut seq, None, &node, Some(&host)).unwrap();
        assert_eq!(
            String::from_utf8(script).unwrap(),
            "ea_rm \"./f\" \"security.selinux\"\n\
             ea_set -f \"0\" -- \"./f\" \"user.keep\"\n\
             ea_rm \"/\" \"security.selinux\"\n\
             ea_set -f \"1\" -- \"/\" \"user.keep\"\n"
        );
    }

    #[test]
    fn ss_quoting_doubles_quotes_and_preserves_backslashes() {
        let quote = |b: &[u8]| {
            let mut out = Vec::new();
            write_ss_quoted(&mut out, b).unwrap();
            assert_eq!(out.len(), ss_quoted_len(b));
            out
        };
        assert_eq!(quote(b"/a b"), b"\"/a b\"");
        assert_eq!(quote(b"/with\"quote"), b"\"/with\"\"quote\"");
        assert_eq!(quote(b"/with\\slash"), b"\"/with\\slash\"");
        assert_eq!(quote(b"/with\\\"both"), b"\"/with\\\"\"both\"");
    }

    #[test]
    fn out_of_space_classifier_matches_mke2fs_messages() {
        assert!(is_mke2fs_out_of_space(
            "mke2fs: Could not allocate block in ext2 filesystem while populating file system"
        ));
        assert!(is_mke2fs_out_of_space(
            "__populate_fs: Could not allocate inode in ext2 filesystem while writing file \"f\""
        ));
        assert!(is_mke2fs_out_of_space(
            "mke2fs: Not enough space to build proposed filesystem"
        ));
        assert!(!is_mke2fs_out_of_space("mke2fs: Permission denied"));
    }

    #[test]
    fn parse_overlay_path_rejects_escapes_and_newlines() {
        assert!(parse_overlay_path("").is_err());
        assert!(parse_overlay_path("relative/path").is_err());
        assert!(parse_overlay_path("/../escape").is_err());
        assert!(parse_overlay_path("/a/../../escape").is_err());
        assert!(parse_overlay_path("/a/./b").is_err());
        assert!(parse_overlay_path("/bad\nname").is_err());
        assert!(parse_overlay_path("/bad\rname").is_err());
        assert!(parse_overlay_path("/bad\0name").is_err());
        assert_eq!(parse_overlay_path("/").unwrap(), Vec::<Vec<u8>>::new());
        assert_eq!(
            parse_overlay_path("/sbin/vivid-init").unwrap(),
            vec![b"sbin".to_vec(), b"vivid-init".to_vec()]
        );
    }

    #[test]
    fn parse_lower_file_and_tmp_key_accepts_only_64_hex_names() {
        let key = "0123456789abcdef".repeat(4);
        assert_eq!(
            parse_lower_file_key(&format!("{key}.erofs")),
            Some(key.as_str())
        );
        assert_eq!(parse_lower_file_key(&format!("{key}.lock")), None);
        assert_eq!(parse_lower_file_key("short.erofs"), None);
        assert_eq!(
            parse_lower_file_key(&format!("{}.erofs", key.to_uppercase())),
            None
        );

        assert_eq!(
            parse_lower_tmp_key(&format!(".{key}.erofs.tmp-1234-5")),
            Some(key.as_str())
        );
        assert_eq!(parse_lower_tmp_key(&format!(".{key}.erofs.tmp-")), None);
        assert_eq!(parse_lower_tmp_key(&format!("{key}.erofs.tmp-1-0")), None);
        assert_eq!(parse_lower_tmp_key(".short.erofs.tmp-1-0"), None);
    }
}
