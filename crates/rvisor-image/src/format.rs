//! Image-local ID binary format (`RVIM`) stored inside an [`IndexEnvelope`] of kind
//! [`IndexKind::ImageIndex`].
//!
//! Every image uses self-contained, image-local inode IDs (`ImageInodeId(1..=N)` with root
//! directory `ImageInodeId(1)`) so multiple images can be mounted side-by-side in one sandbox
//! without colliding on kernel table indices, and stored images remain decoupled from warden
//! kernel table layouts.
//!
//! Every data blob referenced by any file extent MUST appear in the enclosing
//! [`IndexEnvelope::refs`] table and be addressed strictly by `u32` `ref_index` inside the
//! payload, allowing garbage collection and replication to discover 100% of an image's data
//! blobs from envelope headers alone.
//!
//! # Wire Layout (all integers little-endian)
//!
//! ```text
//! Header (32 bytes, 8-byte aligned):
//!   0..4   magic           = b"RVIM"
//!   4..6   version         = 1u16 (no xattrs) or 2u16 (with trailing xattrs section)
//!   6..8   flags           = 0u16 (reserved)
//!   8..12  root_inode      = 1u32
//!   12..16 inode_count     : u32 (>= 1)
//!   16..20 dirent_count    : u32
//!   20..24 extent_count    : u32
//!   24..28 string_pool_len : u32
//!   28..32 config_len      : u32
//!
//! Fixed tables (contiguous, 8-byte aligned):
//!   inodes      : inode_count  * 64 bytes (ImageInode, ids strictly 1..=inode_count)
//!   dirents     : dirent_count * 16 bytes (ImageDirent, per-dir slices strictly sorted by name)
//!   extents     : extent_count * 24 bytes (ImageExtent, per-file slices sorted, non-overlapping)
//!
//! Variable tail:
//!   string_pool : string_pool_len bytes (raw POSIX names and symlink targets)
//!   config      : config_len bytes (ImageConfig UTF-8 length-prefixed lists and strings)
//!   xattrs      : (version == 2 only) length-prefixed per-inode extended attributes table,
//!                 strictly sorted by ascending inode_id and ascending unique xattr name
//! ```

use std::collections::BTreeMap;
use std::fmt;

use rvisor_blob::{BlobClass, BlobId, IndexEnvelope, IndexKind};

use crate::error::ImageError;

/// Binary magic header identifying an `ImageIndex` payload (`"RVIM"`).
pub const IMAGE_MAGIC: [u8; 4] = *b"RVIM";

/// Current `ImageIndex` binary payload format version (`2`, adding optional trailing xattrs).
///
/// Images with no extended attributes continue to encode as version `1` for 100% byte-level
/// compatibility with existing `RVIM` v1 digests and readers.
pub const IMAGE_VERSION: u16 = 2;

/// Minimum supported `ImageIndex` binary payload format version.
pub const MIN_IMAGE_VERSION: u16 = 1;

/// Standard Linux extended attribute name for file capabilities (`security.capability`).
pub const XATTR_SECURITY_CAPABILITY: &[u8] = b"security.capability";

/// Maximum length of a single extended attribute name in bytes (matching Linux `XATTR_NAME_MAX`).
pub const MAX_XATTR_NAME_LEN: usize = 255;

/// Maximum length of a single extended attribute value in bytes (matching Linux `XATTR_SIZE_MAX`).
pub const MAX_XATTR_VALUE_LEN: usize = 64 * 1024;

/// Maximum number of extended attributes attached to a single inode.
pub const MAX_XATTRS_PER_INODE: usize = 64;

/// Maximum total extended attribute bytes (`sum(name.len() + value.len())`) across one image.
pub const MAX_TOTAL_XATTR_BYTES_PER_IMAGE: usize = 4 * 1024 * 1024;

/// Fixed byte length of the `ImageIndex` payload header.
pub const IMAGE_HEADER_LEN: usize = 32;

/// Fixed byte length of one encoded [`ImageInode`] record.
pub const INODE_RECORD_LEN: usize = 64;

/// Fixed byte length of one encoded [`ImageDirent`] record.
pub const DIRENT_RECORD_LEN: usize = 16;

/// Fixed byte length of one encoded [`ImageExtent`] record.
pub const EXTENT_RECORD_LEN: usize = 24;

/// Mask for POSIX permission + special (`setuid`/`setgid`/`sticky`) mode bits.
pub const MODE_PERM_MASK: u32 = 0o7777;

/// Root directory image-local inode ID (`1`).
pub const ROOT_INODE_ID: ImageInodeId = ImageInodeId(1);

const MAX_NSEC: u32 = 999_999_999;

/// Longest entry name an image may hold, in bytes (Linux `NAME_MAX`).
pub const MAX_NAME_LEN: usize = 255;

/// Longest absolute path or symlink target an archive entry may name at ingest, in bytes (Linux
/// `PATH_MAX` less its NUL). A stored image may be deeper: a guest can build such a tree with
/// relative operations, so [`ImageIndex::validate`] does not bound depth.
pub const MAX_PATH_LEN: usize = 4095;

/// Image-local inode identifier (`1..=N`, with `ImageInodeId(1)` always the root directory).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct ImageInodeId(pub u32);

impl ImageInodeId {
    /// The root directory inode ID (`1`).
    pub const ROOT: Self = ROOT_INODE_ID;

    /// Return the raw `u32` value.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Return `true` if this ID is non-zero (valid image-local inode IDs start at `1`).
    pub const fn is_valid(self) -> bool {
        self.0 != 0
    }
}

impl fmt::Display for ImageInodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Filesystem inode kind stored in an [`ImageInode`] and cached in [`ImageDirent`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum InodeKind {
    Regular = 1,
    Directory = 2,
    Symlink = 3,
    CharDevice = 4,
    BlockDevice = 5,
    Fifo = 6,
}

impl InodeKind {
    /// Decode an [`InodeKind`] from its wire `u8` discriminant.
    pub const fn from_u8(v: u8) -> Result<Self, ImageError> {
        match v {
            1 => Ok(Self::Regular),
            2 => Ok(Self::Directory),
            3 => Ok(Self::Symlink),
            4 => Ok(Self::CharDevice),
            5 => Ok(Self::BlockDevice),
            6 => Ok(Self::Fifo),
            other => Err(ImageError::InvalidDiscriminant {
                field: "inode.kind",
                value: other as u64,
            }),
        }
    }

    /// Return the POSIX `S_IFMT` file-type mode bits for this kind.
    pub const fn mode_type_bits(self) -> u32 {
        match self {
            Self::Regular => 0o100_000,
            Self::Directory => 0o040_000,
            Self::Symlink => 0o120_000,
            Self::CharDevice => 0o020_000,
            Self::BlockDevice => 0o060_000,
            Self::Fifo => 0o010_000,
        }
    }

    /// Return `true` if this inode is a directory.
    pub const fn is_dir(self) -> bool {
        matches!(self, Self::Directory)
    }

    /// Return `true` if this inode is a regular file.
    pub const fn is_regular(self) -> bool {
        matches!(self, Self::Regular)
    }

    /// Return `true` if this inode is a symbolic link.
    pub const fn is_symlink(self) -> bool {
        matches!(self, Self::Symlink)
    }
}

/// Encode `(major, minor)` into the Linux userspace 64-bit `stat::st_rdev` format
/// (matching glibc/musl `makedev` and `ingest::decode_rdev`).
pub const fn encode_linux_rdev(major: u32, minor: u32) -> u64 {
    let maj = major as u64;
    let min = minor as u64;
    (min & 0xff) | ((maj & 0xfff) << 8) | ((min & !0xff) << 12) | ((maj & !0xfff) << 32)
}

/// One extended attribute `(name, value)` pair attached to an [`ImageInode`].
///
/// Attribute names are raw non-empty byte strings without embedded NUL bytes (following Linux's
/// namespace convention such as `security.capability` or `user.key`). Attribute values may carry
/// arbitrary binary payloads (for example Linux v2/v3 `vfs_cap_data`).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ImageXattr {
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

impl ImageXattr {
    /// Construct a new [`ImageXattr`] from raw name and value bytes.
    pub fn new(name: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// Validate a single extended attribute name (non-empty, bounded by [`MAX_XATTR_NAME_LEN`], no
/// embedded NUL bytes).
pub fn validate_xattr_name(name: &[u8]) -> Result<(), ImageError> {
    if name.is_empty() {
        return Err(ImageError::InvalidFormat(
            "xattr name must not be empty".into(),
        ));
    }
    if name.len() > MAX_XATTR_NAME_LEN {
        return Err(ImageError::InvalidFormat(format!(
            "xattr name length {} exceeds MAX_XATTR_NAME_LEN ({MAX_XATTR_NAME_LEN})",
            name.len()
        )));
    }
    if name.contains(&0) {
        return Err(ImageError::InvalidFormat(
            "xattr name must not contain NUL bytes".into(),
        ));
    }
    Ok(())
}

/// Validate a single extended attribute value (bounded by [`MAX_XATTR_VALUE_LEN`]).
pub fn validate_xattr_value(value: &[u8]) -> Result<(), ImageError> {
    if value.len() > MAX_XATTR_VALUE_LEN {
        return Err(ImageError::InvalidFormat(format!(
            "xattr value length {} exceeds MAX_XATTR_VALUE_LEN ({MAX_XATTR_VALUE_LEN})",
            value.len()
        )));
    }
    Ok(())
}

/// Validate a per-inode xattr list (bounded count, valid names/values, strictly ascending unique
/// names) and return the total `name.len() + value.len()` bytes.
pub(crate) fn validate_inode_xattrs(
    ino: ImageInodeId,
    xattrs: &[ImageXattr],
) -> Result<usize, ImageError> {
    if xattrs.len() > MAX_XATTRS_PER_INODE {
        return Err(ImageError::InvalidFormat(format!(
            "inode {ino} has {} xattrs, exceeding MAX_XATTRS_PER_INODE ({MAX_XATTRS_PER_INODE})",
            xattrs.len()
        )));
    }
    let mut prev_name: Option<&[u8]> = None;
    let mut bytes = 0usize;
    for x in xattrs {
        validate_xattr_name(&x.name)?;
        validate_xattr_value(&x.value)?;
        if let Some(prev) = prev_name
            && prev >= x.name.as_slice()
        {
            return Err(ImageError::InvalidFormat(format!(
                "inode {ino} xattrs are not strictly sorted with unique names"
            )));
        }
        prev_name = Some(&x.name);
        bytes = bytes
            .checked_add(x.name.len())
            .and_then(|n| n.checked_add(x.value.len()))
            .ok_or_else(|| ImageError::InvalidFormat("xattr byte count overflow".into()))?;
    }
    Ok(bytes)
}

/// Runtime container configuration extracted from an OCI or Docker image config.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImageConfig {
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: String,
    pub user: String,
}

/// Flat fixed-layout inode record in an [`ImageIndex`].
///
/// The `(data_start, data_len)` slice pair is interpreted according to `kind`:
/// - [`InodeKind::Directory`]: `(dirent_start, dirent_count)` into `ImageIndex::dirents`
/// - [`InodeKind::Regular`]: `(extent_start, extent_count)` into `ImageIndex::extents`
/// - [`InodeKind::Symlink`]: `(target_offset, target_len)` into `ImageIndex::string_pool`
/// - Device / FIFO nodes: `(0, 0)`
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ImageInode {
    pub id: ImageInodeId,
    pub kind: InodeKind,
    /// POSIX permission and special bits (`0..=0o7777`).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub nlink: u32,
    pub rdev_major: u32,
    pub rdev_minor: u32,
    /// Kind-specific start index/offset (`dirent_start`, `extent_start`, or `target_offset`).
    pub data_start: u32,
    /// Kind-specific entry count/byte length (`dirent_count`, `extent_count`, or `target_len`).
    pub data_len: u32,
}

impl ImageInode {
    /// Return the combined POSIX `st_mode` value (`S_IFMT | perm`).
    pub const fn full_mode(&self) -> u32 {
        self.kind.mode_type_bits() | (self.mode & MODE_PERM_MASK)
    }

    /// Encode `(rdev_major, rdev_minor)` into the Linux userspace 64-bit `stat::st_rdev` format
    /// (matching glibc/musl `makedev` and `ingest::decode_rdev`).
    pub const fn linux_rdev(&self) -> u64 {
        encode_linux_rdev(self.rdev_major, self.rdev_minor)
    }

    /// If this inode is a directory, return `(dirent_start, dirent_count)`.
    pub const fn dirent_range(&self) -> Option<(u32, u32)> {
        if matches!(self.kind, InodeKind::Directory) {
            Some((self.data_start, self.data_len))
        } else {
            None
        }
    }

    /// If this inode is a regular file, return `(extent_start, extent_count)`.
    pub const fn extent_range(&self) -> Option<(u32, u32)> {
        if matches!(self.kind, InodeKind::Regular) {
            Some((self.data_start, self.data_len))
        } else {
            None
        }
    }

    /// If this inode is a symlink, return `(target_offset, target_len)` in `string_pool`.
    pub const fn symlink_target_range(&self) -> Option<(u32, u32)> {
        if matches!(self.kind, InodeKind::Symlink) {
            Some((self.data_start, self.data_len))
        } else {
            None
        }
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.id.0.to_le_bytes());
        out.push(self.kind as u8);
        out.extend_from_slice(&[0u8; 3]); // reserved0
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.uid.to_le_bytes());
        out.extend_from_slice(&self.gid.to_le_bytes());
        out.extend_from_slice(&self.nlink.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.mtime_sec.to_le_bytes());
        out.extend_from_slice(&self.mtime_nsec.to_le_bytes());
        out.extend_from_slice(&self.rdev_major.to_le_bytes());
        out.extend_from_slice(&self.rdev_minor.to_le_bytes());
        out.extend_from_slice(&self.data_start.to_le_bytes());
        out.extend_from_slice(&self.data_len.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved1
    }

    fn decode_from(rec: &[u8; INODE_RECORD_LEN]) -> Result<Self, ImageError> {
        let id = ImageInodeId(u32::from_le_bytes(rec[0..4].try_into().expect("4 bytes")));
        let kind = InodeKind::from_u8(rec[4])?;
        if rec[5..8] != [0, 0, 0] {
            let val = u32::from_le_bytes([rec[5], rec[6], rec[7], 0]);
            return Err(ImageError::NonZeroReserved {
                field: "inode.reserved0",
                value: val,
            });
        }
        let mode = u32::from_le_bytes(rec[8..12].try_into().expect("4 bytes"));
        let uid = u32::from_le_bytes(rec[12..16].try_into().expect("4 bytes"));
        let gid = u32::from_le_bytes(rec[16..20].try_into().expect("4 bytes"));
        let nlink = u32::from_le_bytes(rec[20..24].try_into().expect("4 bytes"));
        let size = u64::from_le_bytes(rec[24..32].try_into().expect("8 bytes"));
        let mtime_sec = i64::from_le_bytes(rec[32..40].try_into().expect("8 bytes"));
        let mtime_nsec = u32::from_le_bytes(rec[40..44].try_into().expect("4 bytes"));
        let rdev_major = u32::from_le_bytes(rec[44..48].try_into().expect("4 bytes"));
        let rdev_minor = u32::from_le_bytes(rec[48..52].try_into().expect("4 bytes"));
        let data_start = u32::from_le_bytes(rec[52..56].try_into().expect("4 bytes"));
        let data_len = u32::from_le_bytes(rec[56..60].try_into().expect("4 bytes"));
        let reserved1 = u32::from_le_bytes(rec[60..64].try_into().expect("4 bytes"));
        if reserved1 != 0 {
            return Err(ImageError::NonZeroReserved {
                field: "inode.reserved1",
                value: reserved1,
            });
        }
        Ok(Self {
            id,
            kind,
            mode,
            uid,
            gid,
            size,
            mtime_sec,
            mtime_nsec,
            nlink,
            rdev_major,
            rdev_minor,
            data_start,
            data_len,
        })
    }
}

/// Flat fixed-layout directory entry in an [`ImageIndex`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ImageDirent {
    pub name_offset: u32,
    pub name_len: u32,
    pub child: ImageInodeId,
    pub kind: InodeKind,
}

impl ImageDirent {
    fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.name_offset.to_le_bytes());
        out.extend_from_slice(&self.name_len.to_le_bytes());
        out.extend_from_slice(&self.child.0.to_le_bytes());
        out.push(self.kind as u8);
        out.extend_from_slice(&[0u8; 3]); // reserved
    }

    fn decode_from(rec: &[u8; DIRENT_RECORD_LEN]) -> Result<Self, ImageError> {
        let name_offset = u32::from_le_bytes(rec[0..4].try_into().expect("4 bytes"));
        let name_len = u32::from_le_bytes(rec[4..8].try_into().expect("4 bytes"));
        let child = ImageInodeId(u32::from_le_bytes(rec[8..12].try_into().expect("4 bytes")));
        let kind = InodeKind::from_u8(rec[12])?;
        if rec[13..16] != [0, 0, 0] {
            let val = u32::from_le_bytes([rec[13], rec[14], rec[15], 0]);
            return Err(ImageError::NonZeroReserved {
                field: "dirent.reserved",
                value: val,
            });
        }
        Ok(Self {
            name_offset,
            name_len,
            child,
            kind,
        })
    }
}

/// Flat fixed-layout file data extent referencing a blob in [`IndexEnvelope::refs`].
///
/// Gaps between extents (or beyond the last extent up to `inode.size`) represent zero-filled
/// sparse holes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ImageExtent {
    pub file_offset: u64,
    /// Index into the enclosing [`IndexEnvelope::refs`] list.
    pub ref_index: u32,
    pub blob_offset: u32,
    pub len: u32,
}

impl ImageExtent {
    fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.file_offset.to_le_bytes());
        out.extend_from_slice(&self.ref_index.to_le_bytes());
        out.extend_from_slice(&self.blob_offset.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    }

    fn decode_from(rec: &[u8; EXTENT_RECORD_LEN]) -> Result<Self, ImageError> {
        let file_offset = u64::from_le_bytes(rec[0..8].try_into().expect("8 bytes"));
        let ref_index = u32::from_le_bytes(rec[8..12].try_into().expect("4 bytes"));
        let blob_offset = u32::from_le_bytes(rec[12..16].try_into().expect("4 bytes"));
        let len = u32::from_le_bytes(rec[16..20].try_into().expect("4 bytes"));
        let reserved = u32::from_le_bytes(rec[20..24].try_into().expect("4 bytes"));
        if reserved != 0 {
            return Err(ImageError::NonZeroReserved {
                field: "extent.reserved",
                value: reserved,
            });
        }
        Ok(Self {
            file_offset,
            ref_index,
            blob_offset,
            len,
        })
    }
}

/// Decoded image index containing flat metadata tables, runtime config, and data-blob refs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageIndex {
    pub config: ImageConfig,
    /// Data blobs referenced by `extents[i].ref_index` (stored in `IndexEnvelope.refs`).
    pub refs: Vec<BlobId>,
    /// Flat inode table indexed by `id.0 - 1` (`id` strictly `1..=inodes.len()`).
    pub inodes: Vec<ImageInode>,
    /// Flat directory entry table (each directory's slice is strictly sorted by name bytes).
    pub dirents: Vec<ImageDirent>,
    /// Flat extent table (each file's slice is sorted and non-overlapping by `file_offset`).
    pub extents: Vec<ImageExtent>,
    /// Raw byte pool storing directory entry names and symlink targets.
    pub string_pool: Vec<u8>,
    /// Optional per-inode extended attributes, keyed by `ImageInodeId` (`1..=inodes.len()`),
    /// with each inode's list strictly sorted by unique `name` bytes.
    pub xattrs: BTreeMap<ImageInodeId, Vec<ImageXattr>>,
}

impl ImageIndex {
    /// Return `true` if any inode in this image carries at least one extended attribute.
    pub fn has_xattrs(&self) -> bool {
        self.xattrs.values().any(|list| !list.is_empty())
    }
    /// Validate every structural invariant of this [`ImageIndex`].
    pub fn validate(&self) -> Result<(), ImageError> {
        if self.inodes.is_empty() {
            return Err(ImageError::InvalidFormat(
                "image has no inodes (missing root directory)".into(),
            ));
        }

        let _ = u32::try_from(self.inodes.len())
            .map_err(|_| ImageError::InvalidFormat("inode_count exceeds u32".into()))?;
        let _ = u32::try_from(self.dirents.len())
            .map_err(|_| ImageError::InvalidFormat("dirent_count exceeds u32".into()))?;
        let _ = u32::try_from(self.extents.len())
            .map_err(|_| ImageError::InvalidFormat("extent_count exceeds u32".into()))?;
        let _ = u32::try_from(self.string_pool.len())
            .map_err(|_| ImageError::InvalidFormat("string_pool exceeds u32".into()))?;
        let _ = u32::try_from(self.refs.len())
            .map_err(|_| ImageError::InvalidFormat("refs count exceeds u32".into()))?;

        // Validate every referenced BlobId is a valid Data blob.
        for (idx, id) in self.refs.iter().enumerate() {
            if id.is_zero() {
                return Err(ImageError::InvalidFormat(format!(
                    "refs[{idx}] is a zero BlobId"
                )));
            }
            let _alg = id.tag.algorithm().map_err(|e| {
                ImageError::InvalidFormat(format!("refs[{idx}] has invalid tag: {e}"))
            })?;
            if id.tag.class() != BlobClass::Data {
                return Err(ImageError::InvalidFormat(format!(
                    "refs[{idx}] must have BlobClass::Data, got {:?}",
                    id.tag.class()
                )));
            }
        }

        // Root inode must exist at index 0 with ID 1 and kind Directory.
        if self.inodes[0].id != ROOT_INODE_ID || self.inodes[0].kind != InodeKind::Directory {
            return Err(ImageError::InvalidFormat(
                "root inode (id 1) must be a directory".into(),
            ));
        }

        let inode_count = self.inodes.len();
        let dirent_count = self.dirents.len();
        let extent_count = self.extents.len();
        let pool_len = self.string_pool.len();

        // Validate individual inodes and slice bounds.
        for (idx, inode) in self.inodes.iter().enumerate() {
            let expected_id = ImageInodeId((idx + 1) as u32);
            if inode.id != expected_id {
                return Err(ImageError::InvalidFormat(format!(
                    "inodes[{idx}] has id {}, expected {expected_id}",
                    inode.id
                )));
            }
            if inode.mode & !MODE_PERM_MASK != 0 {
                return Err(ImageError::InvalidFormat(format!(
                    "inode {} mode {:#o} contains non-permission bits",
                    inode.id, inode.mode
                )));
            }
            if inode.size > i64::MAX as u64 {
                return Err(ImageError::InvalidFormat(format!(
                    "inode {} size {} exceeds i64::MAX",
                    inode.id, inode.size
                )));
            }
            if inode.mtime_nsec > MAX_NSEC {
                return Err(ImageError::InvalidFormat(format!(
                    "inode {} mtime_nsec {} exceeds {MAX_NSEC}",
                    inode.id, inode.mtime_nsec
                )));
            }
            if !matches!(inode.kind, InodeKind::CharDevice | InodeKind::BlockDevice)
                && (inode.rdev_major != 0 || inode.rdev_minor != 0)
            {
                return Err(ImageError::InvalidFormat(format!(
                    "non-device inode {} carries non-zero rdev ({}, {})",
                    inode.id, inode.rdev_major, inode.rdev_minor
                )));
            }

            let start = inode.data_start as usize;
            let len = inode.data_len as usize;
            let end = start.checked_add(len).ok_or_else(|| {
                ImageError::InvalidFormat(format!("inode {} data slice overflow", inode.id))
            })?;

            match inode.kind {
                InodeKind::Directory => {
                    if end > dirent_count {
                        return Err(ImageError::InvalidFormat(format!(
                            "directory inode {} dirent slice {start}..{end} out of bounds (dirent_count = {dirent_count})",
                            inode.id
                        )));
                    }
                }
                InodeKind::Regular => {
                    if end > extent_count {
                        return Err(ImageError::InvalidFormat(format!(
                            "regular inode {} extent slice {start}..{end} out of bounds (extent_count = {extent_count})",
                            inode.id
                        )));
                    }
                }
                InodeKind::Symlink => {
                    if end > pool_len {
                        return Err(ImageError::InvalidFormat(format!(
                            "symlink inode {} target slice {start}..{end} out of bounds (string_pool = {pool_len})",
                            inode.id
                        )));
                    }
                    if inode.size != u64::from(inode.data_len) {
                        return Err(ImageError::InvalidFormat(format!(
                            "symlink inode {} size {} does not match target_len {}",
                            inode.id, inode.size, inode.data_len
                        )));
                    }
                }
                InodeKind::CharDevice | InodeKind::BlockDevice | InodeKind::Fifo => {
                    if inode.data_start != 0 || inode.data_len != 0 || inode.size != 0 {
                        return Err(ImageError::InvalidFormat(format!(
                            "special inode {} must have zero size and data slice",
                            inode.id
                        )));
                    }
                }
            }
        }

        // Validate every dirent.
        for (idx, d) in self.dirents.iter().enumerate() {
            if d.name_len == 0 {
                return Err(ImageError::InvalidFormat(format!(
                    "dirents[{idx}] has empty name"
                )));
            }
            let start = d.name_offset as usize;
            let end = start.checked_add(d.name_len as usize).ok_or_else(|| {
                ImageError::InvalidFormat(format!("dirents[{idx}] name slice overflow"))
            })?;
            if end > pool_len {
                return Err(ImageError::InvalidFormat(format!(
                    "dirents[{idx}] name slice {start}..{end} out of bounds (string_pool = {pool_len})"
                )));
            }
            let name = &self.string_pool[start..end];
            if name == b"."
                || name == b".."
                || name.len() > MAX_NAME_LEN
                || name.contains(&b'/')
                || name.contains(&0)
            {
                return Err(ImageError::InvalidFormat(format!(
                    "dirents[{idx}] contains invalid entry name"
                )));
            }
            if !d.child.is_valid() || (d.child.0 as usize) > inode_count {
                return Err(ImageError::InvalidFormat(format!(
                    "dirents[{idx}] child inode {} out of bounds (1..={inode_count})",
                    d.child
                )));
            }
            let target = &self.inodes[(d.child.0 - 1) as usize];
            if target.kind != d.kind {
                return Err(ImageError::InvalidFormat(format!(
                    "dirents[{idx}] kind {:?} does not match child inode {} kind {:?}",
                    d.kind, d.child, target.kind
                )));
            }
        }

        // Validate every extent.
        for (idx, ext) in self.extents.iter().enumerate() {
            if ext.len == 0 {
                return Err(ImageError::InvalidFormat(format!(
                    "extents[{idx}] has zero length"
                )));
            }
            if (ext.ref_index as usize) >= self.refs.len() {
                return Err(ImageError::InvalidFormat(format!(
                    "extents[{idx}] ref_index {} out of bounds (refs.len() = {})",
                    ext.ref_index,
                    self.refs.len()
                )));
            }
            if ext.blob_offset.checked_add(ext.len).is_none() {
                return Err(ImageError::InvalidFormat(format!(
                    "extents[{idx}] blob_offset + len overflows u32"
                )));
            }
            if ext.file_offset.checked_add(u64::from(ext.len)).is_none() {
                return Err(ImageError::InvalidFormat(format!(
                    "extents[{idx}] file_offset + len overflows u64"
                )));
            }
        }

        // Validate per-directory strict sorting (required for binary search & uniqueness),
        // directories linked at most once and never to the root (so reachable directories form a
        // tree), and per-file sorted non-overlapping extents within inode.size.
        let mut dir_linked = vec![false; inode_count];
        dir_linked[0] = true;
        for inode in &self.inodes {
            let start = inode.data_start as usize;
            let end = start + inode.data_len as usize;
            match inode.kind {
                InodeKind::Directory => {
                    let mut prev_name: Option<&[u8]> = None;
                    for d in &self.dirents[start..end] {
                        let ns = d.name_offset as usize;
                        let name = &self.string_pool[ns..ns + d.name_len as usize];
                        if d.kind == InodeKind::Directory {
                            let linked = &mut dir_linked[(d.child.0 - 1) as usize];
                            if *linked {
                                return Err(ImageError::InvalidFormat(format!(
                                    "directory inode {} is linked more than once or is the root",
                                    d.child
                                )));
                            }
                            *linked = true;
                        }
                        if let Some(prev) = prev_name
                            && prev >= name
                        {
                            return Err(ImageError::InvalidFormat(format!(
                                "directory inode {} dirents are not strictly sorted by name",
                                inode.id
                            )));
                        }
                        prev_name = Some(name);
                    }
                }
                InodeKind::Regular => {
                    let mut prev_end = 0u64;
                    for (i, ext) in self.extents[start..end].iter().enumerate() {
                        if i > 0 && ext.file_offset < prev_end {
                            return Err(ImageError::InvalidFormat(format!(
                                "regular inode {} extents overlap or are unsorted at extent {i}",
                                inode.id
                            )));
                        }
                        let ext_end = ext.file_offset + u64::from(ext.len);
                        if ext_end > inode.size {
                            return Err(ImageError::InvalidFormat(format!(
                                "regular inode {} extent end {ext_end} exceeds file size {}",
                                inode.id, inode.size
                            )));
                        }
                        prev_end = ext_end;
                    }
                }
                _ => {}
            }
        }

        // Validate extended attributes (bounded sizes/counts, sorted unique names, valid inode IDs).
        let mut total_xattr_bytes = 0usize;
        for (&ino, list) in &self.xattrs {
            if !ino.is_valid() || (ino.0 as usize) > inode_count {
                return Err(ImageError::InvalidFormat(format!(
                    "xattrs entry references out-of-bounds inode {ino} (1..={inode_count})"
                )));
            }
            let inode_bytes = validate_inode_xattrs(ino, list)?;
            total_xattr_bytes = total_xattr_bytes.checked_add(inode_bytes).ok_or_else(|| {
                ImageError::InvalidFormat("total xattr byte count overflow".into())
            })?;
            if total_xattr_bytes > MAX_TOTAL_XATTR_BYTES_PER_IMAGE {
                return Err(ImageError::InvalidFormat(format!(
                    "total xattr bytes {total_xattr_bytes} exceeds MAX_TOTAL_XATTR_BYTES_PER_IMAGE ({MAX_TOTAL_XATTR_BYTES_PER_IMAGE})"
                )));
            }
        }

        self.validate_tree()
    }

    /// Every directory is reached from the root by exactly one dirent and every inode by at least
    /// one, so a walk from the root ends. Linear time; the depth of the tree is not bounded.
    fn validate_tree(&self) -> Result<(), ImageError> {
        let mut reached = vec![false; self.inodes.len()];
        reached[0] = true;
        let mut dirs = vec![0usize];
        while let Some(dir) = dirs.pop() {
            let inode = &self.inodes[dir];
            let start = inode.data_start as usize;
            for d in &self.dirents[start..start + inode.data_len as usize] {
                let child = (d.child.0 - 1) as usize;
                if d.kind == InodeKind::Directory {
                    if reached[child] {
                        return Err(ImageError::InvalidFormat(format!(
                            "directory inode {} is reached more than once (a cycle or an alias)",
                            d.child
                        )));
                    }
                    dirs.push(child);
                }
                reached[child] = true;
            }
        }
        match reached.iter().position(|r| !r) {
            Some(idx) => Err(ImageError::InvalidFormat(format!(
                "inode {} is not reachable from the root",
                idx + 1
            ))),
            None => Ok(()),
        }
    }

    /// Encode this image index into its binary `RVIM` payload (excluding the `RVIX` envelope).
    ///
    /// When no inode carries extended attributes, emits `version = 1` (100% byte-identical to
    /// `RVIM` v1). When at least one inode carries extended attributes, emits `version = 2` with
    /// the deterministic trailing xattrs section appended after `config`.
    pub fn encode_payload(&self) -> Result<Vec<u8>, ImageError> {
        self.validate()?;

        let mut config_bytes = Vec::new();
        encode_config(&mut config_bytes, &self.config)?;
        let config_len = u32::try_from(config_bytes.len())
            .map_err(|_| ImageError::InvalidFormat("encoded config exceeds u32".into()))?;

        let has_xattrs = self.has_xattrs();
        let version: u16 = if has_xattrs {
            IMAGE_VERSION
        } else {
            MIN_IMAGE_VERSION
        };
        let mut xattr_bytes = Vec::new();
        if has_xattrs {
            encode_xattrs(&mut xattr_bytes, &self.xattrs)?;
        }

        let inode_count = self.inodes.len() as u32;
        let dirent_count = self.dirents.len() as u32;
        let extent_count = self.extents.len() as u32;
        let string_pool_len = self.string_pool.len() as u32;

        let total_len = IMAGE_HEADER_LEN
            .checked_add(self.inodes.len() * INODE_RECORD_LEN)
            .and_then(|n| n.checked_add(self.dirents.len() * DIRENT_RECORD_LEN))
            .and_then(|n| n.checked_add(self.extents.len() * EXTENT_RECORD_LEN))
            .and_then(|n| n.checked_add(self.string_pool.len()))
            .and_then(|n| n.checked_add(config_bytes.len()))
            .and_then(|n| n.checked_add(xattr_bytes.len()))
            .ok_or_else(|| ImageError::InvalidFormat("image payload size overflow".into()))?;

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&IMAGE_MAGIC);
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&ROOT_INODE_ID.0.to_le_bytes());
        out.extend_from_slice(&inode_count.to_le_bytes());
        out.extend_from_slice(&dirent_count.to_le_bytes());
        out.extend_from_slice(&extent_count.to_le_bytes());
        out.extend_from_slice(&string_pool_len.to_le_bytes());
        out.extend_from_slice(&config_len.to_le_bytes());

        for inode in &self.inodes {
            inode.encode_into(&mut out);
        }
        for dirent in &self.dirents {
            dirent.encode_into(&mut out);
        }
        for extent in &self.extents {
            extent.encode_into(&mut out);
        }
        out.extend_from_slice(&self.string_pool);
        out.extend_from_slice(&config_bytes);
        if has_xattrs {
            out.extend_from_slice(&xattr_bytes);
        }

        debug_assert_eq!(out.len(), total_len);
        Ok(out)
    }

    /// Wrap this image index in an [`IndexEnvelope`] of kind [`IndexKind::ImageIndex`].
    pub fn to_envelope(&self) -> Result<IndexEnvelope, ImageError> {
        let payload = self.encode_payload()?;
        Ok(IndexEnvelope::new(
            IndexKind::ImageIndex,
            self.refs.clone(),
            payload,
        ))
    }

    /// Decode and strictly validate an [`ImageIndex`] from its `RVIM` payload and ref table.
    pub fn decode_payload(refs: Vec<BlobId>, payload: &[u8]) -> Result<Self, ImageError> {
        if payload.len() < IMAGE_HEADER_LEN {
            return Err(ImageError::BufferTooShort {
                expected: IMAGE_HEADER_LEN,
                actual: payload.len(),
            });
        }

        let magic: [u8; 4] = payload[0..4].try_into().expect("4 bytes");
        if magic != IMAGE_MAGIC {
            return Err(ImageError::InvalidMagic {
                expected: IMAGE_MAGIC,
                actual: magic,
            });
        }

        let version = u16::from_le_bytes([payload[4], payload[5]]);
        if !(MIN_IMAGE_VERSION..=IMAGE_VERSION).contains(&version) {
            return Err(ImageError::UnsupportedVersion(version));
        }

        let flags = u16::from_le_bytes([payload[6], payload[7]]);
        if flags != 0 {
            return Err(ImageError::NonZeroReserved {
                field: "header.flags",
                value: u32::from(flags),
            });
        }

        let root_inode = u32::from_le_bytes(payload[8..12].try_into().expect("4 bytes"));
        if root_inode != ROOT_INODE_ID.0 {
            return Err(ImageError::InvalidFormat(format!(
                "invalid root_inode {root_inode}, expected {}",
                ROOT_INODE_ID.0
            )));
        }

        let inode_count = u32::from_le_bytes(payload[12..16].try_into().expect("4 bytes")) as usize;
        let dirent_count =
            u32::from_le_bytes(payload[16..20].try_into().expect("4 bytes")) as usize;
        let extent_count =
            u32::from_le_bytes(payload[20..24].try_into().expect("4 bytes")) as usize;
        let string_pool_len =
            u32::from_le_bytes(payload[24..28].try_into().expect("4 bytes")) as usize;
        let config_len = u32::from_le_bytes(payload[28..32].try_into().expect("4 bytes")) as usize;

        if inode_count == 0 {
            return Err(ImageError::InvalidFormat(
                "image header has inode_count == 0".into(),
            ));
        }

        // Compute exact section offsets with checked arithmetic BEFORE allocating any Vec.
        let inodes_bytes = inode_count
            .checked_mul(INODE_RECORD_LEN)
            .ok_or_else(|| ImageError::InvalidFormat("inodes section size overflow".into()))?;
        let dirents_bytes = dirent_count
            .checked_mul(DIRENT_RECORD_LEN)
            .ok_or_else(|| ImageError::InvalidFormat("dirents section size overflow".into()))?;
        let extents_bytes = extent_count
            .checked_mul(EXTENT_RECORD_LEN)
            .ok_or_else(|| ImageError::InvalidFormat("extents section size overflow".into()))?;

        let inodes_start = IMAGE_HEADER_LEN;
        let dirents_start = inodes_start
            .checked_add(inodes_bytes)
            .ok_or_else(|| ImageError::InvalidFormat("section offset overflow".into()))?;
        let extents_start = dirents_start
            .checked_add(dirents_bytes)
            .ok_or_else(|| ImageError::InvalidFormat("section offset overflow".into()))?;
        let pool_start = extents_start
            .checked_add(extents_bytes)
            .ok_or_else(|| ImageError::InvalidFormat("section offset overflow".into()))?;
        let config_start = pool_start
            .checked_add(string_pool_len)
            .ok_or_else(|| ImageError::InvalidFormat("section offset overflow".into()))?;
        let expected_total = config_start
            .checked_add(config_len)
            .ok_or_else(|| ImageError::InvalidFormat("section offset overflow".into()))?;

        if payload.len() < expected_total {
            return Err(ImageError::BufferTooShort {
                expected: expected_total,
                actual: payload.len(),
            });
        }
        if version == MIN_IMAGE_VERSION && payload.len() > expected_total {
            return Err(ImageError::InvalidFormat(format!(
                "image payload has {} trailing bytes",
                payload.len() - expected_total
            )));
        }

        let mut inodes = Vec::with_capacity(inode_count);
        let (inode_chunks, _) =
            payload[inodes_start..dirents_start].as_chunks::<INODE_RECORD_LEN>();
        for rec in inode_chunks {
            inodes.push(ImageInode::decode_from(rec)?);
        }

        let mut dirents = Vec::with_capacity(dirent_count);
        let (dirent_chunks, _) =
            payload[dirents_start..extents_start].as_chunks::<DIRENT_RECORD_LEN>();
        for rec in dirent_chunks {
            dirents.push(ImageDirent::decode_from(rec)?);
        }

        let mut extents = Vec::with_capacity(extent_count);
        let (extent_chunks, _) =
            payload[extents_start..pool_start].as_chunks::<EXTENT_RECORD_LEN>();
        for rec in extent_chunks {
            extents.push(ImageExtent::decode_from(rec)?);
        }

        let string_pool = payload[pool_start..config_start].to_vec();
        let config = decode_config(&payload[config_start..expected_total])?;
        let xattrs = if version == IMAGE_VERSION {
            decode_xattrs(&payload[expected_total..], inode_count)?
        } else {
            BTreeMap::new()
        };

        let index = Self {
            config,
            refs,
            inodes,
            dirents,
            extents,
            string_pool,
            xattrs,
        };
        index.validate()?;
        Ok(index)
    }

    /// Decode and validate an [`ImageIndex`] from an [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, ImageError> {
        if env.kind != IndexKind::ImageIndex {
            return Err(ImageError::UnexpectedIndexKind(env.kind));
        }
        Self::decode_payload(env.refs.clone(), &env.payload)
    }
}

fn encode_config(out: &mut Vec<u8>, cfg: &ImageConfig) -> Result<(), ImageError> {
    encode_string_list(out, &cfg.entrypoint, "entrypoint")?;
    encode_string_list(out, &cfg.cmd, "cmd")?;
    encode_string_list(out, &cfg.env, "env")?;
    encode_string(out, &cfg.working_dir, "working_dir")?;
    encode_string(out, &cfg.user, "user")?;
    Ok(())
}

fn decode_config(bytes: &[u8]) -> Result<ImageConfig, ImageError> {
    let mut cursor = 0usize;
    let entrypoint = decode_string_list(bytes, &mut cursor, "entrypoint")?;
    let cmd = decode_string_list(bytes, &mut cursor, "cmd")?;
    let env = decode_string_list(bytes, &mut cursor, "env")?;
    let working_dir = decode_string(bytes, &mut cursor, "working_dir")?;
    let user = decode_string(bytes, &mut cursor, "user")?;
    if cursor != bytes.len() {
        return Err(ImageError::InvalidFormat(format!(
            "image config section has {} trailing bytes",
            bytes.len() - cursor
        )));
    }
    Ok(ImageConfig {
        entrypoint,
        cmd,
        env,
        working_dir,
        user,
    })
}

fn encode_string(out: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), ImageError> {
    let len = u32::try_from(s.len())
        .map_err(|_| ImageError::InvalidFormat(format!("{field} length exceeds u32")))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn encode_string_list(
    out: &mut Vec<u8>,
    items: &[String],
    field: &'static str,
) -> Result<(), ImageError> {
    let count = u32::try_from(items.len())
        .map_err(|_| ImageError::InvalidFormat(format!("{field} count exceeds u32")))?;
    out.extend_from_slice(&count.to_le_bytes());
    for item in items {
        encode_string(out, item, field)?;
    }
    Ok(())
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, ImageError> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| ImageError::InvalidFormat("config cursor overflow".into()))?;
    if end > bytes.len() {
        return Err(ImageError::BufferTooShort {
            expected: end,
            actual: bytes.len(),
        });
    }
    let val = u32::from_le_bytes(bytes[*cursor..end].try_into().expect("4 bytes"));
    *cursor = end;
    Ok(val)
}

fn decode_string(
    bytes: &[u8],
    cursor: &mut usize,
    field: &'static str,
) -> Result<String, ImageError> {
    let len = read_u32(bytes, cursor)? as usize;
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| ImageError::InvalidFormat(format!("{field} length overflow")))?;
    if end > bytes.len() {
        return Err(ImageError::BufferTooShort {
            expected: end,
            actual: bytes.len(),
        });
    }
    let s = std::str::from_utf8(&bytes[*cursor..end])
        .map_err(|_| ImageError::InvalidFormat(format!("invalid UTF-8 in config.{field}")))?;
    *cursor = end;
    Ok(s.to_owned())
}

fn decode_string_list(
    bytes: &[u8],
    cursor: &mut usize,
    field: &'static str,
) -> Result<Vec<String>, ImageError> {
    let count = read_u32(bytes, cursor)? as usize;
    let remaining = bytes.len() - *cursor;
    if count > remaining / 4 {
        return Err(ImageError::BufferTooShort {
            expected: *cursor + count.saturating_mul(4),
            actual: bytes.len(),
        });
    }
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        items.push(decode_string(bytes, cursor, field)?);
    }
    Ok(items)
}

fn encode_xattrs(
    out: &mut Vec<u8>,
    xattrs: &BTreeMap<ImageInodeId, Vec<ImageXattr>>,
) -> Result<(), ImageError> {
    let non_empty_count = xattrs.values().filter(|list| !list.is_empty()).count();
    let inode_xattr_count = u32::try_from(non_empty_count)
        .map_err(|_| ImageError::InvalidFormat("xattrs inode count exceeds u32".into()))?;
    out.extend_from_slice(&inode_xattr_count.to_le_bytes());

    for (&ino, list) in xattrs {
        if list.is_empty() {
            continue;
        }
        let entry_count = u32::try_from(list.len())
            .map_err(|_| ImageError::InvalidFormat("inode xattr count exceeds u32".into()))?;
        out.extend_from_slice(&ino.0.to_le_bytes());
        out.extend_from_slice(&entry_count.to_le_bytes());
        for entry in list {
            let name_len = u32::try_from(entry.name.len())
                .map_err(|_| ImageError::InvalidFormat("xattr name length exceeds u32".into()))?;
            let value_len = u32::try_from(entry.value.len())
                .map_err(|_| ImageError::InvalidFormat("xattr value length exceeds u32".into()))?;
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&value_len.to_le_bytes());
            out.extend_from_slice(&entry.name);
            out.extend_from_slice(&entry.value);
        }
    }
    Ok(())
}

fn decode_xattrs(
    bytes: &[u8],
    inode_count: usize,
) -> Result<BTreeMap<ImageInodeId, Vec<ImageXattr>>, ImageError> {
    let mut cursor = 0usize;
    let inode_xattr_count = read_u32(bytes, &mut cursor)? as usize;
    if inode_xattr_count == 0 {
        return Err(ImageError::InvalidFormat(
            "v2 image xattrs section must contain at least one inode entry".into(),
        ));
    }
    if inode_xattr_count > inode_count {
        return Err(ImageError::InvalidFormat(format!(
            "xattrs inode count {inode_xattr_count} exceeds inode_count {inode_count}"
        )));
    }
    let remaining = bytes.len() - cursor;
    if inode_xattr_count > remaining / 8 {
        return Err(ImageError::BufferTooShort {
            expected: cursor.saturating_add(inode_xattr_count.saturating_mul(8)),
            actual: bytes.len(),
        });
    }

    let mut map = BTreeMap::new();
    let mut prev_ino: Option<u32> = None;
    let mut total_bytes = 0usize;

    for _ in 0..inode_xattr_count {
        let raw_ino = read_u32(bytes, &mut cursor)?;
        let ino = ImageInodeId(raw_ino);
        if !ino.is_valid() || (raw_ino as usize) > inode_count {
            return Err(ImageError::InvalidFormat(format!(
                "xattrs entry references out-of-bounds inode {ino} (1..={inode_count})"
            )));
        }
        if let Some(prev) = prev_ino
            && raw_ino <= prev
        {
            return Err(ImageError::InvalidFormat(format!(
                "xattrs inode IDs are not strictly ascending at inode {ino}"
            )));
        }
        prev_ino = Some(raw_ino);

        let entry_count = read_u32(bytes, &mut cursor)? as usize;
        if entry_count == 0 {
            return Err(ImageError::InvalidFormat(format!(
                "xattrs entry for inode {ino} has zero attributes"
            )));
        }
        if entry_count > MAX_XATTRS_PER_INODE {
            return Err(ImageError::InvalidFormat(format!(
                "inode {ino} has {entry_count} xattrs, exceeding MAX_XATTRS_PER_INODE ({MAX_XATTRS_PER_INODE})"
            )));
        }
        let rem = bytes.len() - cursor;
        if entry_count > rem / 8 {
            return Err(ImageError::BufferTooShort {
                expected: cursor.saturating_add(entry_count.saturating_mul(8)),
                actual: bytes.len(),
            });
        }

        let mut list = Vec::with_capacity(entry_count);
        let mut prev_name: Option<Vec<u8>> = None;
        for _ in 0..entry_count {
            let name_len = read_u32(bytes, &mut cursor)? as usize;
            let value_len = read_u32(bytes, &mut cursor)? as usize;
            if name_len == 0 {
                return Err(ImageError::InvalidFormat(
                    "xattr name must not be empty".into(),
                ));
            }
            if name_len > MAX_XATTR_NAME_LEN {
                return Err(ImageError::InvalidFormat(format!(
                    "xattr name length {name_len} exceeds MAX_XATTR_NAME_LEN ({MAX_XATTR_NAME_LEN})"
                )));
            }
            if value_len > MAX_XATTR_VALUE_LEN {
                return Err(ImageError::InvalidFormat(format!(
                    "xattr value length {value_len} exceeds MAX_XATTR_VALUE_LEN ({MAX_XATTR_VALUE_LEN})"
                )));
            }
            total_bytes = total_bytes
                .checked_add(name_len)
                .and_then(|n| n.checked_add(value_len))
                .ok_or_else(|| {
                    ImageError::InvalidFormat("total xattr byte count overflow".into())
                })?;
            if total_bytes > MAX_TOTAL_XATTR_BYTES_PER_IMAGE {
                return Err(ImageError::InvalidFormat(format!(
                    "total xattr bytes {total_bytes} exceeds MAX_TOTAL_XATTR_BYTES_PER_IMAGE ({MAX_TOTAL_XATTR_BYTES_PER_IMAGE})"
                )));
            }

            let name_end = cursor
                .checked_add(name_len)
                .ok_or_else(|| ImageError::InvalidFormat("xattr name offset overflow".into()))?;
            let value_end = name_end
                .checked_add(value_len)
                .ok_or_else(|| ImageError::InvalidFormat("xattr value offset overflow".into()))?;
            if value_end > bytes.len() {
                return Err(ImageError::BufferTooShort {
                    expected: value_end,
                    actual: bytes.len(),
                });
            }

            let name = &bytes[cursor..name_end];
            if name.contains(&0) {
                return Err(ImageError::InvalidFormat(
                    "xattr name must not contain NUL bytes".into(),
                ));
            }
            if let Some(prev) = prev_name.as_deref()
                && prev >= name
            {
                return Err(ImageError::InvalidFormat(format!(
                    "inode {ino} xattrs are not strictly sorted with unique names"
                )));
            }
            let name_vec = name.to_vec();
            let value_vec = bytes[name_end..value_end].to_vec();
            cursor = value_end;

            prev_name = Some(name_vec.clone());
            list.push(ImageXattr {
                name: name_vec,
                value: value_vec,
            });
        }
        map.insert(ino, list);
    }

    if cursor != bytes.len() {
        return Err(ImageError::InvalidFormat(format!(
            "image xattrs section has {} trailing bytes",
            bytes.len() - cursor
        )));
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(id: u32, data_start: u32, data_len: u32) -> ImageInode {
        ImageInode {
            id: ImageInodeId(id),
            kind: InodeKind::Directory,
            mode: 0o755,
            uid: 0,
            gid: 0,
            size: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            nlink: 2,
            rdev_major: 0,
            rdev_minor: 0,
            data_start,
            data_len,
        }
    }

    fn entry(name_offset: u32, child: u32, kind: InodeKind) -> ImageDirent {
        ImageDirent {
            name_offset,
            name_len: 1,
            child: ImageInodeId(child),
            kind,
        }
    }

    /// `/a` (dir 2) and `/b` (empty regular file 3).
    fn index() -> ImageIndex {
        let mut file = dir(3, 0, 0);
        file.kind = InodeKind::Regular;
        ImageIndex {
            config: ImageConfig::default(),
            refs: Vec::new(),
            inodes: vec![dir(1, 0, 2), dir(2, 2, 0), file],
            dirents: vec![
                entry(0, 2, InodeKind::Directory),
                entry(1, 3, InodeKind::Regular),
            ],
            extents: Vec::new(),
            string_pool: b"abc".to_vec(),
            xattrs: BTreeMap::new(),
        }
    }

    #[test]
    fn validate_rejects_sizes_above_i64_max() {
        let mut idx = index();
        idx.validate().unwrap();
        idx.inodes[2].size = i64::MAX as u64;
        idx.validate().unwrap();
        idx.inodes[2].size = i64::MAX as u64 + 1;
        assert!(idx.validate().is_err());
    }

    #[test]
    fn validate_rejects_directory_aliases() {
        let mut twice = index();
        twice.dirents.push(entry(2, 2, InodeKind::Directory));
        twice.inodes[0].data_len = 3;
        assert!(twice.validate().is_err());

        let mut root_alias = index();
        root_alias.dirents.push(entry(2, 1, InodeKind::Directory));
        root_alias.inodes[1].data_len = 1;
        assert!(root_alias.validate().is_err());

        let mut shared_slice = index();
        shared_slice.inodes[1] = dir(2, 0, 1);
        assert!(shared_slice.validate().is_err());
    }
}
