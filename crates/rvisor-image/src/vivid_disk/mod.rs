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

mod lower;
mod stage;
#[cfg(test)]
mod tests;
mod tools;
mod tree;

use std::env;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, Digest};
use sha2::{Digest as _, Sha256};

use crate::error::ImageError;
use crate::ext4_writer::{Ext4Params, write_ext4};
use crate::format::ImageIndex;
use crate::ingest::{DEFAULT_MAX_TOTAL_INODES, DEFAULT_MAX_TOTAL_UNCOMPRESSED_BYTES};
use crate::reader::ImageReader;

pub use lower::{
    EvictRootLowersStats, RootLower, RootLowerCacheOptions, RootLowerStats, build_root_lower,
    build_root_upper, ensure_root_lower, ensure_root_lower_with_options, evict_root_lowers,
    root_lower_key,
};
pub(crate) use stage::{encode_ext4_time, is_all_zero};
pub(crate) use tree::{DiskNode, MergedTree, NodePayload};

use tools::{
    RemoveDirOnDrop, RemoveFileOnDrop, allocated_file_bytes, create_private_dir,
    create_unique_work_dir, derive_uuid, derive_uuid_bytes, find_executable_in, run_debugfs,
    run_mke2fs, unique_sibling_tmp_path,
};
use tree::{estimate_min_disk_bytes, target_inode_count};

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
pub(super) const E2FSPROGS_FAKE_TIME_SECS: i64 = 1_700_000_000;

/// Minimum signed 34-bit ext4 inode timestamp (`-2^31`, 1901-12-13).
pub(super) const EXT4_MIN_TIME_SEC: i64 = i32::MIN as i64;
/// Maximum signed 34-bit ext4 inode timestamp (`3 * 2^32 + 2^31 - 1`, 2446-05-10).
pub(super) const EXT4_MAX_TIME_SEC: i64 = (3i64 << 32) + (i32::MAX as i64);

/// Maximum `debugfs -f` script line length safely below glibc `BUFSIZ` (8192).
pub(super) const DEBUGFS_MAX_LINE_LEN: usize = 8000;

/// Minimum disk size returned by [`min_root_disk_size`] (2 MiB).
pub(super) const MIN_EXT4_DISK_BYTES: u64 = 2 * 1024 * 1024;

/// Scratch buffer size when streaming regular file extents into staging (256 KiB, block-aligned).
pub(super) const STAGE_BUF_SIZE: usize = 256 * 1024;

/// Cap captured tool stderr in memory so a verbose failure cannot exhaust RAM.
pub(super) const MAX_CAPTURED_STDERR_BYTES: usize = 1024 * 1024;

pub(super) const ROOT_DISK_KEY_DOMAIN: &[u8] = b"rvisor-vivid-root-disk-v1\0";
pub(super) const FS_UUID_DOMAIN: &[u8] = b"rvisor-vivid-fs-uuid-v1\0";
pub(super) const HASH_SEED_DOMAIN: &[u8] = b"rvisor-vivid-hash-seed-v1\0";
pub(super) const ROOT_LOWER_KEY_DOMAIN: &[u8] = b"rvisor-vivid-root-lower-erofs-v3\0";
/// What the guest's init mounts over. It creates nothing in the image, so a lower has them.
pub(super) const ROOT_LOWER_MOUNTPOINTS: [&[u8]; 4] = [b"dev", b"proc", b"run", b"sys"];
pub(super) const ROOT_UPPER_KEY_DOMAIN: &[u8] = b"rvisor-vivid-root-upper-ext4-v1\0";

/// What `mke2fs` reads instead of the host's `mke2fs.conf`. One inode ratio at every size, so
/// the inode count is `size / 16384` unless `-N` asks for more.
pub(super) const MKE2FS_CONF: &str = "\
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
pub(super) const MAX_DEV_MAJOR: u32 = 4095;
/// `debugfs mknod` takes no larger minor.
pub(super) const MAX_DEV_MINOR: u32 = 65_535;
pub(super) const HOST_PATH_MAX: usize = 4096;

pub(super) static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(0);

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
