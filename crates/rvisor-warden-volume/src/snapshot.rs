//! Manifest snapshot serialization and resume/clone state representation (`A:F9.4`).
//!
//! [`VolumeMountSnapshot`] captures everything needed to embed a mounted shared volume's
//! state inside a sandbox manifest:
//! - Volume reference, owning [`JobId`], and [`PlacementEpoch`].
//! - Held file and directory lease epochs.
//! - Unpublished dirty extents carrying their original `base_extent_version`s.
//! - Active local advisory locks held under exclusive leases and open file handles.
//!
//! Restore semantics:
//! - **Resume (`SharedVolumeMount::restore_resume`):** preserves identity, leases, local
//!   locks, and dirty deltas, reconnects the session at `new_epoch`, and re-presents leases.
//! - **Clone (`SharedVolumeMount::restore_clone`):** assigns `new_job_id`, **strips ALL
//!   inherited leases and locks**, and turns unpublished dirty deltas into ordinary unleased
//!   local dirty data preserving `base_extent_version` with strict conditional version checks
//!   so any subsequent publish must acquire a fresh lease and fails cleanly if the underlying
//!   extent changed (`A:F9.4`).

use rvisor_protocol::{BlobId, JobId, PlacementEpoch, WireError};

use crate::cache::PAGE_SIZE;
use crate::dir_lease::SnapshotDirLease;
use crate::proto::{
    BinReader, BinWriter, ByteRangeLock, ExtentVersion, HeldLease, InodeAttr, InodeId, LeaseEpoch,
    LeaseMode, OpenFlags, OpenHandle, VolumeFsyncMode, VolumeId, decode_byte_range_lock,
    decode_dir_batch_op, decode_inode_attr, encode_byte_range_lock, encode_dir_batch_op,
    encode_inode_attr,
};

/// Magic header for serialized [`VolumeMountSnapshot`] blobs (`"RVVS"`).
pub const VOLUME_SNAPSHOT_MAGIC: [u8; 4] = *b"RVVS";

/// Current [`VolumeMountSnapshot`] binary schema version.
pub const VOLUME_SNAPSHOT_VERSION: u16 = 2;

/// Magic header for serialized [`StatelessVolumeStopState`] blobs (`"RVSS"`).
pub const STATELESS_STOP_MAGIC: [u8; 4] = *b"RVSS";

/// Current [`StatelessVolumeStopState`] binary schema version.
pub const STATELESS_STOP_VERSION: u16 = 1;

/// Maximum mount path length accepted by [`StatelessVolumeStopState`] (`PATH_MAX`).
const MAX_MOUNT_PATH_BYTES: usize = 4096;

/// Linux `O_ACCMODE` / `O_WRONLY` / `O_RDWR` / `O_APPEND` bit values for [`OpenVolumeInodeDesc`].
pub const LINUX_O_RDONLY: u32 = 0;
pub const LINUX_O_WRONLY: u32 = 1;
pub const LINUX_O_RDWR: u32 = 2;
pub const LINUX_O_ACCMODE: u32 = 3;
pub const LINUX_O_APPEND: u32 = 0o2000;

/// Descriptor of a single open file handle recorded across a stateless stop/resume (`#1710`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OpenVolumeInodeDesc {
    pub inode: InodeId,
    pub offset: u64,
    /// Linux open flags bitmask (`O_RDONLY`/`O_WRONLY`/`O_RDWR`/`O_APPEND`).
    pub flags: u32,
}

impl OpenVolumeInodeDesc {
    /// Convert [`OpenFlags`] into a Linux open-flags bitmask.
    pub const fn flags_from_open_flags(flags: OpenFlags) -> u32 {
        let acc = match (flags.read, flags.write) {
            (true, true) => LINUX_O_RDWR,
            (false, true) => LINUX_O_WRONLY,
            _ => LINUX_O_RDONLY,
        };
        if flags.append {
            acc | LINUX_O_APPEND
        } else {
            acc
        }
    }

    /// Construct a descriptor from `(inode, offset, OpenFlags)`.
    pub const fn from_open_flags(inode: InodeId, offset: u64, flags: OpenFlags) -> Self {
        Self {
            inode,
            offset,
            flags: Self::flags_from_open_flags(flags),
        }
    }

    /// Convert this descriptor's Linux `flags` bitmask into client [`OpenFlags`] (without
    /// `truncate`, since reopening at resume never truncates existing data).
    pub const fn to_open_flags(&self) -> OpenFlags {
        let acc = self.flags & LINUX_O_ACCMODE;
        let read = acc == LINUX_O_RDONLY || acc == LINUX_O_RDWR;
        let write = acc == LINUX_O_WRONLY || acc == LINUX_O_RDWR;
        let append = (self.flags & LINUX_O_APPEND) != 0;
        OpenFlags {
            read,
            write,
            truncate: false,
            append,
            requested_lease: None,
        }
    }
}

/// Minimal stateless stop-time state for a shared volume mount (`#1710` Slice 2).
///
/// Captures ONLY the volume identity, mount path, read-only/snapshot pinning, and open inode
/// descriptors (ZERO leases, ZERO dirty pages, ZERO lock state — all flushed and released
/// before stop).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatelessVolumeStopState {
    pub volume_id: VolumeId,
    pub mount_path: Vec<u8>,
    pub read_only: bool,
    pub snapshot_root: Option<BlobId>,
    pub open_inodes: Vec<OpenVolumeInodeDesc>,
}

impl StatelessVolumeStopState {
    /// Encode into a canonical deterministic little-endian binary buffer (`"RVSS"` v1).
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let mut w = BinWriter::new();
        for b in STATELESS_STOP_MAGIC {
            w.put_u8(b);
        }
        w.put_u16(STATELESS_STOP_VERSION);
        w.put_u64(self.volume_id);
        if self.mount_path.len() > MAX_MOUNT_PATH_BYTES {
            return Err(WireError::InvalidField("mount_path exceeds max length"));
        }
        w.put_bytes(&self.mount_path)?;
        w.put_bool(self.read_only);
        w.put_bool(self.snapshot_root.is_some());
        if let Some(root) = &self.snapshot_root {
            w.put_blob_id(root);
        }
        w.put_len(self.open_inodes.len())?;
        for desc in &self.open_inodes {
            w.put_u64(desc.inode);
            w.put_u64(desc.offset);
            w.put_u32(desc.flags);
        }
        Ok(w.into_vec())
    }

    /// Decode from a canonical `"RVSS"` v1 binary buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = BinReader::new(bytes);
        let magic: [u8; 4] = r.take(4)?.try_into().expect("4 bytes");
        if magic != STATELESS_STOP_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = r.get_u16()?;
        if version != STATELESS_STOP_VERSION {
            return Err(WireError::UnsupportedVersion(version));
        }
        let volume_id = r.get_u64()?;
        let mount_path = r.get_bytes(MAX_MOUNT_PATH_BYTES)?;
        let read_only = r.get_bool()?;
        let snapshot_root = if r.get_bool()? {
            Some(r.get_blob_id()?)
        } else {
            None
        };
        let count = r.get_len(20)?;
        let mut open_inodes = Vec::with_capacity(count);
        for _ in 0..count {
            open_inodes.push(OpenVolumeInodeDesc {
                inode: r.get_u64()?,
                offset: r.get_u64()?,
                flags: r.get_u32()?,
            });
        }
        r.finish()?;
        Ok(Self {
            volume_id,
            mount_path,
            read_only,
            snapshot_root,
            open_inodes,
        })
    }
}

/// Snapshot record of an active file lease held at checkpoint time.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SnapshotFileLease {
    pub inode: InodeId,
    pub mode: LeaseMode,
    pub epoch: LeaseEpoch,
}

/// Snapshot record of one unpublished 4 KiB-aligned dirty extent carrying its base version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotDirtyExtent {
    pub file_offset: u64,
    pub data: Vec<u8>,
    pub valid_len: u32,
    pub base_extent_version: ExtentVersion,
    pub strict_version_check: bool,
}

/// Snapshot record of all unpublished dirty data for one inode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotDirtyInode {
    pub inode: InodeId,
    pub attr: InodeAttr,
    pub local_size: u64,
    pub dirty_mtime_unix_ms: Option<u64>,
    pub dirty_extents: Vec<SnapshotDirtyExtent>,
}

/// Snapshot record of local advisory byte-range locks held under an exclusive lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotInodeLocks {
    pub inode: InodeId,
    pub locks: Vec<ByteRangeLock>,
}

/// Snapshot record of an open file handle.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SnapshotOpenHandle {
    pub handle: OpenHandle,
    pub inode: InodeId,
    pub flags: OpenFlags,
    pub has_writable_shared_mmap: bool,
}

/// Portable, deterministic snapshot of a [`crate::SharedVolumeMount`] for inclusion in a
/// sandbox manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeMountSnapshot {
    pub version: u16,
    pub volume_id: VolumeId,
    pub job_id: JobId,
    pub placement_epoch: PlacementEpoch,
    pub next_seq: u64,
    pub fsync_mode: VolumeFsyncMode,
    pub held_file_leases: Vec<SnapshotFileLease>,
    pub held_dir_leases: Vec<SnapshotDirLease>,
    pub dirty_inodes: Vec<SnapshotDirtyInode>,
    pub local_locks: Vec<SnapshotInodeLocks>,
    pub open_handles: Vec<SnapshotOpenHandle>,
    pub next_handle: OpenHandle,
}

impl VolumeMountSnapshot {
    /// Collect all held file and directory leases to re-present on `restore_resume`.
    pub fn held_leases(&self) -> Vec<HeldLease> {
        let mut out = Vec::with_capacity(self.held_file_leases.len() + self.held_dir_leases.len());
        for fl in &self.held_file_leases {
            out.push(HeldLease::File {
                inode: fl.inode,
                mode: fl.mode,
                epoch: fl.epoch,
            });
        }
        for dl in &self.held_dir_leases {
            out.push(HeldLease::Dir {
                dir_inode: dl.root_dir,
                epoch: dl.epoch,
            });
        }
        out
    }

    /// Encode this snapshot into a deterministic little-endian binary buffer.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let mut w = BinWriter::new();
        for b in VOLUME_SNAPSHOT_MAGIC {
            w.put_u8(b);
        }
        if self.version != VOLUME_SNAPSHOT_VERSION {
            return Err(WireError::UnsupportedVersion(self.version));
        }
        w.put_u16(self.version);
        w.put_u64(self.volume_id);
        w.put_job_id(self.job_id);
        w.put_u64(self.placement_epoch.0);
        w.put_u64(self.next_seq);
        w.put_u8(self.fsync_mode as u8);
        w.put_u64(self.next_handle);

        w.put_len(self.held_file_leases.len())?;
        for fl in &self.held_file_leases {
            w.put_u64(fl.inode);
            w.put_u8(fl.mode as u8);
            w.put_u64(fl.epoch);
        }

        w.put_len(self.held_dir_leases.len())?;
        for dl in &self.held_dir_leases {
            w.put_u64(dl.root_dir);
            w.put_u64(dl.epoch);
            w.put_u64(dl.next_ino);
            w.put_u64(dl.ino_end);
            crate::proto::encode_ownership_map(&mut w, &dl.ownership);
            w.put_len(dl.nested_dirs.len())?;
            for &nd in &dl.nested_dirs {
                w.put_u64(nd);
            }
            w.put_len(dl.pending_ops.len())?;
            for op in &dl.pending_ops {
                encode_dir_batch_op(&mut w, op)?;
            }
        }

        w.put_len(self.dirty_inodes.len())?;
        for di in &self.dirty_inodes {
            w.put_u64(di.inode);
            encode_inode_attr(&mut w, &di.attr)?;
            w.put_u64(di.local_size);
            w.put_opt_u64(di.dirty_mtime_unix_ms);
            w.put_len(di.dirty_extents.len())?;
            for de in &di.dirty_extents {
                w.put_u64(de.file_offset);
                w.put_bytes(&de.data)?;
                w.put_u32(de.valid_len);
                w.put_u64(de.base_extent_version);
                w.put_bool(de.strict_version_check);
            }
        }

        w.put_len(self.local_locks.len())?;
        for ll in &self.local_locks {
            w.put_u64(ll.inode);
            w.put_len(ll.locks.len())?;
            for lock in &ll.locks {
                encode_byte_range_lock(&mut w, lock);
            }
        }

        w.put_len(self.open_handles.len())?;
        for oh in &self.open_handles {
            w.put_u64(oh.handle);
            w.put_u64(oh.inode);
            w.put_bool(oh.flags.read);
            w.put_bool(oh.flags.write);
            w.put_bool(oh.flags.truncate);
            w.put_bool(oh.flags.append);
            match oh.flags.requested_lease {
                None => w.put_u8(0),
                Some(mode) => w.put_u8(mode as u8),
            }
            w.put_bool(oh.has_writable_shared_mmap);
        }

        Ok(w.into_vec())
    }

    /// Decode a [`VolumeMountSnapshot`] from its binary manifest representation.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = BinReader::new(bytes);
        let magic: [u8; 4] = r.take(4)?.try_into().expect("4 bytes");
        if magic != VOLUME_SNAPSHOT_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = r.get_u16()?;
        if version != VOLUME_SNAPSHOT_VERSION {
            return Err(WireError::UnsupportedVersion(version));
        }
        let volume_id = r.get_u64()?;
        let job_id = r.get_job_id()?;
        let placement_epoch = PlacementEpoch(r.get_u64()?);
        let next_seq = r.get_u64()?;
        let fsync_mode = VolumeFsyncMode::from_u8(r.get_u8()?)?;
        let next_handle = r.get_u64()?;

        let n_fl = r.get_len(17)?;
        let mut held_file_leases = Vec::with_capacity(n_fl);
        for _ in 0..n_fl {
            held_file_leases.push(SnapshotFileLease {
                inode: r.get_u64()?,
                mode: LeaseMode::from_u8(r.get_u8()?)?,
                epoch: r.get_u64()?,
            });
        }

        let n_dl = r.get_len(40)?;
        let mut held_dir_leases = Vec::with_capacity(n_dl);
        for _ in 0..n_dl {
            let root_dir = r.get_u64()?;
            let epoch = r.get_u64()?;
            let next_ino = r.get_u64()?;
            let ino_end = r.get_u64()?;
            let ownership = crate::proto::decode_ownership_map(&mut r)?;
            let n_nested = r.get_len(8)?;
            let mut nested_dirs = Vec::with_capacity(n_nested);
            for _ in 0..n_nested {
                nested_dirs.push(r.get_u64()?);
            }
            let n_ops = r.get_len(9)?;
            let mut pending_ops = Vec::with_capacity(n_ops);
            for _ in 0..n_ops {
                pending_ops.push(decode_dir_batch_op(&mut r)?);
            }
            held_dir_leases.push(SnapshotDirLease {
                root_dir,
                epoch,
                next_ino,
                ino_end,
                ownership,
                nested_dirs,
                pending_ops,
            });
        }

        let n_di = r.get_len(16)?;
        let mut dirty_inodes = Vec::with_capacity(n_di);
        for _ in 0..n_di {
            let inode = r.get_u64()?;
            let attr = decode_inode_attr(&mut r)?;
            let local_size = r.get_u64()?;
            let dirty_mtime_unix_ms = r.get_opt_u64()?;
            let n_de = r.get_len(25)?;
            let mut dirty_extents = Vec::with_capacity(n_de);
            for _ in 0..n_de {
                let file_offset = r.get_u64()?;
                let data = r.get_bytes(PAGE_SIZE)?;
                let valid_len = r.get_u32()?;
                let base_extent_version = r.get_u64()?;
                let strict_version_check = r.get_bool()?;
                dirty_extents.push(SnapshotDirtyExtent {
                    file_offset,
                    data,
                    valid_len,
                    base_extent_version,
                    strict_version_check,
                });
            }
            dirty_inodes.push(SnapshotDirtyInode {
                inode,
                attr,
                local_size,
                dirty_mtime_unix_ms,
                dirty_extents,
            });
        }

        let n_ll = r.get_len(12)?;
        let mut local_locks = Vec::with_capacity(n_ll);
        for _ in 0..n_ll {
            let inode = r.get_u64()?;
            let n_l = r.get_len(25)?;
            let mut locks = Vec::with_capacity(n_l);
            for _ in 0..n_l {
                locks.push(decode_byte_range_lock(&mut r)?);
            }
            local_locks.push(SnapshotInodeLocks { inode, locks });
        }

        let n_oh = r.get_len(22)?;
        let mut open_handles = Vec::with_capacity(n_oh);
        for _ in 0..n_oh {
            let handle = r.get_u64()?;
            let inode = r.get_u64()?;
            let read = r.get_bool()?;
            let write = r.get_bool()?;
            let truncate = r.get_bool()?;
            let append = r.get_bool()?;
            let requested_lease = match r.get_u8()? {
                0 => None,
                v => Some(LeaseMode::from_u8(v)?),
            };
            let has_writable_shared_mmap = r.get_bool()?;
            open_handles.push(SnapshotOpenHandle {
                handle,
                inode,
                flags: OpenFlags {
                    read,
                    write,
                    truncate,
                    append,
                    requested_lease,
                },
                has_writable_shared_mmap,
            });
        }

        r.finish()?;
        Ok(Self {
            version,
            volume_id,
            job_id,
            placement_epoch,
            next_seq,
            fsync_mode,
            held_file_leases,
            held_dir_leases,
            dirty_inodes,
            local_locks,
            open_handles,
            next_handle,
        })
    }
}
