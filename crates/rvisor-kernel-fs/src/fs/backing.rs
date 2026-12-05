use super::budget::CreateInodeSpec;
use super::{Filesystem, InodeMeta};
use crate::abi::{Dirent, UtimeSpec, is_dir};
use crate::lock::FileLockBackend;
use crate::ops::FileKind;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent, FileDescription, Inode, Mount};
use rvisor_kernel_table::{Handle, OnlinePin, RegisteredThread};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Backing-store and inode-release hooks
// ---------------------------------------------------------------------------

/// Metadata returned by an [`FsBacking`] provider when materializing a cache miss.
#[derive(Clone, Debug)]
pub struct BackingEntry {
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub rdev: u64,
    pub file_kind: FileKind,
    pub backend_id: u64,
    pub symlink_target: Option<Vec<u8>>,
}

/// Optional extra metadata returned alongside [`BackingEntry`] by [`FsBacking::lookup_with_thread`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BackingMetaExtra {
    pub atime_ns: Option<u64>,
    pub mtime_ns: Option<u64>,
    pub ctime_ns: Option<u64>,
    /// Optional `rvisor-kernel-mm` `FileContent` handle attached directly to `InodeMeta::content`.
    pub content: Handle<FileContent>,
    /// Optional existing live `Handle<Inode>` in this filesystem to share (e.g. hardlinks in an image).
    pub existing_inode: Option<Handle<Inode>>,
    /// Override whether the materialized dentry + inode are evictable (`None` = default `true`).
    pub evictable: Option<bool>,
}

/// What a backing reports for an entry it revalidated as still the same one.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BackingAttrs {
    /// Permission and special bits. The file type is not taken from here.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    /// Applied to a directory only: a regular file whose size changed is stale.
    pub size: u64,
    pub atime_ns: Option<u64>,
    pub mtime_ns: Option<u64>,
    pub ctime_ns: Option<u64>,
}

impl BackingAttrs {
    pub(super) fn apply_to(&self, meta: &mut InodeMeta) {
        meta.mode = (meta.mode & !0o7777) | (self.mode & 0o7777);
        meta.uid = self.uid;
        meta.gid = self.gid;
        meta.nlink = self.nlink;
        if is_dir(meta.mode) {
            meta.size = self.size;
        }
        meta.atime_ns = self.atime_ns.unwrap_or(meta.atime_ns);
        meta.mtime_ns = self.mtime_ns.unwrap_or(meta.mtime_ns);
        meta.ctime_ns = self.ctime_ns.unwrap_or(meta.ctime_ns);
    }
}

/// Answer of [`FsBacking::revalidate`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Revalidated {
    Valid,
    /// The cached dentry and what is cached under it are removed.
    Stale,
    /// The same inode number and file kind as cached, with these attributes now. The dentry
    /// stays and the kernel writes them into the inode it holds.
    Fresh(BackingAttrs),
}

impl From<bool> for Revalidated {
    fn from(valid: bool) -> Self {
        if valid { Self::Valid } else { Self::Stale }
    }
}

/// Target of a magic link.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MagicLink {
    /// The open file's own path, which the walk continues from (even if unlinked).
    Path(Handle<Mount>, Handle<Dentry>),
    /// A file without a path (pipe, socket, anonymous inode): only an `open` of the
    /// link itself can reach it, by reopening the description.
    File(Handle<FileDescription>),
}

/// Capacity and use of a filesystem as `statfs(2)` reports it; all zero for a
/// filesystem with no limits (Linux `tmpfs` mounted with `size=0` reports the same).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FsUsage {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub total_inodes: u64,
    pub free_inodes: u64,
}

/// Attribute patch passed to [`FsBacking::setattr_in_backing`].
///
/// Only fields set to `Some(...)` (or non-[`UtimeSpec::Omit`] for timestamps)
/// are being modified by the current VFS operation (`chmod`, `fchmod`, `chown`,
/// `fchown`, `utimens`, `futimens`, `truncate`, `ftruncate`, or `open(O_TRUNC)`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BackingSetattr {
    /// New mode (preserving `S_IFMT` file-type bits with updated permission bits).
    pub mode: Option<u32>,
    /// New owner UID.
    pub uid: Option<u32>,
    /// New owner GID.
    pub gid: Option<u32>,
    /// New file size in bytes (from `truncate`, `ftruncate`, or `open(O_TRUNC)`).
    pub size: Option<u64>,
    /// Access time update (`UtimeSpec::Omit` when unchanged).
    pub atime: UtimeSpec,
    /// Modification time update (`UtimeSpec::Omit` when unchanged).
    pub mtime: UtimeSpec,
}

impl Default for BackingSetattr {
    fn default() -> Self {
        Self {
            mode: None,
            uid: None,
            gid: None,
            size: None,
            atime: UtimeSpec::Omit,
            mtime: UtimeSpec::Omit,
        }
    }
}

/// Optional read-through backing store / inode-cleanup hook (used by `F2`
/// extentfs / image mounts, `MemFs`, `AttrTree`, `ProcFs`, and evictable-cache tests).
pub trait FsBacking: Send + Sync {
    fn usage(&self) -> FsUsage {
        FsUsage::default()
    }

    /// Returns `true` if [`Self::lookup`] can materialize entries absent from the
    /// in-memory dentry cache (e.g., lazy read-through image / extent filesystems).
    ///
    /// Pure in-memory filesystems (`MemFs`, `AttrTree`) that only use
    /// [`Self::on_inode_free`] leave this `false` so cache misses (`ENOENT`) stay
    /// on the lock-free path walk fast path.
    fn supports_lookup_miss(&self) -> bool {
        false
    }

    /// Returns `true` if guest VFS namespace mutations (`mkdir`, `rmdir`, `unlink`,
    /// `symlink`, `link`, `rename`, `open(O_CREAT)`) are allowed on this filesystem.
    ///
    /// Synthetic kernel virtual filesystems (`procfs`, `sysfs`, `cgroupfs`, `AttrTree`)
    /// return `false` while internal builders calling `Filesystem::create_entry` directly
    /// continue to work.
    fn allows_namespace_mutations(&self) -> bool {
        true
    }

    /// Returns `false` if an inode of this filesystem cannot have a second name; `link` then
    /// fails with `EPERM` before anything is created.
    fn allows_hard_links(&self) -> bool {
        true
    }

    /// Returns `true` if cached dentries must be revalidated via [`Self::revalidate`]
    /// on lookup (used by dynamic virtual filesystems like `procfs`).
    fn needs_revalidate(&self) -> bool {
        false
    }

    /// Revalidate a cached entry by `ino` (invoked with zero kernel locks held).
    /// [`Revalidated::Fresh`] is applied after this returns, in the order calls return; a
    /// backing that must order it against its own `setattr` serialises that itself.
    fn revalidate(&self, _thread: &RegisteredThread, _ino: u64) -> Revalidated {
        Revalidated::Valid
    }

    /// Returns `true` if symlink targets may be resolved dynamically via [`Self::dynamic_readlink`]
    /// (e.g. `/proc/self`, `/proc/<pid>/exe`, `/proc/<pid>/fd/<n>`).
    fn has_dynamic_symlinks(&self) -> bool {
        false
    }

    /// Dynamically resolve symlink target for `ino` (invoked with zero kernel locks held).
    /// Returning `Ok(None)` falls back to the inode's static `FrozenStr` target.
    fn dynamic_readlink(
        &self,
        _thread: &RegisteredThread,
        _ino: u64,
    ) -> Result<Option<Vec<u8>>, Errno> {
        Ok(None)
    }

    /// Resolve a magic link (`/proc/<pid>/fd/<n>`): the walk jumps to the open file
    /// instead of following the text from [`Self::dynamic_readlink`].
    fn magic_link(&self, _thread: &RegisteredThread, _ino: u64) -> Option<MagicLink> {
        None
    }

    /// Look up child `name` inside directory `parent_ino`.
    fn lookup(&self, _parent_ino: u64, _name: &[u8]) -> Result<Option<BackingEntry>, Errno> {
        Ok(None)
    }

    /// Extended lookup receiving `thread` and returning optional [`BackingMetaExtra`]
    /// (timestamps, `Handle<FileContent>`, existing hardlinked inode handle, evictability).
    fn lookup_with_thread(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        Ok(self
            .lookup(parent_ino, name)?
            .map(|e| (e, BackingMetaExtra::default())))
    }

    /// Leaf-lock-only predicate invoked while holding `parent_guard` (`LockLevel::DentryRow`)
    /// during [`Filesystem::lookup_child_pinned`] to check whether `(parent_ino, name)` was
    /// hidden (e.g. whiteout'd by a concurrent `unlink`/`rename`) while the cold backing
    /// lookup was executing outside the directory lock.
    ///
    /// Implementations MUST NOT block on I/O or acquire any `LockLevel::*` locks.
    fn is_hidden_in_backing(&self, _parent_ino: u64, _name: &[u8]) -> bool {
        false
    }

    /// Atomically publish `candidate` as the canonical live `Handle<Inode>` for `ino`, or
    /// return `Some(existing)` (already pinned via `fs.try_pin_inode`) if a concurrent
    /// cold lookup already materialized `ino` (prevents duplicate inodes for base hardlinks).
    fn register_or_get_inode(
        &self,
        _pin: &OnlinePin<'_>,
        _fs: &Filesystem,
        _ino: u64,
        _candidate: Handle<Inode>,
    ) -> Option<Handle<Inode>> {
        None
    }

    /// Notification invoked after a newly materialized inode row is published for `ino`.
    fn on_inode_materialized(&self, _ino: u64, _inode: Handle<Inode>) {}

    /// Notification invoked strictly after [`Filesystem::lookup_child_pinned`] releases all
    /// kernel locks (`DentryRow`), whether the cold lookup succeeded, raced, or aborted.
    fn on_lookup_complete(&self, _thread: &RegisteredThread, _ino: u64, _file_kind: FileKind) {}

    /// Optional directory enumeration override invoked strictly outside `DentryRow` locks.
    /// Return `Ok(Some(entries))` to replace the child list (excluding `.` and `..`), or
    /// `Ok(None)` to use the cached dentry list directly.
    fn readdir_entries(
        &self,
        _thread: &RegisteredThread,
        _dir_ino: u64,
        _cached: &[Dirent],
    ) -> Result<Option<Vec<Dirent>>, Errno> {
        Ok(None)
    }

    /// Optional regular-file creation override used by `Vfs::open(O_CREAT)` so filesystems
    /// such as `ExtentFs` allocate `FileKind::EXTENT_FILE` instead of `MemFileStore` buffers.
    fn prepare_regular_file(
        &self,
        _thread: &RegisteredThread,
        _mode_perms: u32,
    ) -> Result<Option<(CreateInodeSpec, Handle<FileContent>)>, Errno> {
        Ok(None)
    }

    /// Rollback hook invoked if `create_entry` fails after [`Self::prepare_regular_file`].
    fn abort_regular_file(
        &self,
        _thread: &RegisteredThread,
        _spec: &CreateInodeSpec,
        _content: Handle<FileContent>,
    ) {
    }

    /// Returns `true` if `name` currently exists in the backing store under `parent_ino`
    /// (and is not hidden by a whiteout). Invoked with zero kernel locks held.
    fn exists_in_backing(&self, parent_ino: u64, name: &[u8]) -> Result<bool, Errno> {
        Ok(self.lookup(parent_ino, name)?.is_some())
    }

    /// Prepare cached base-child metadata for `dir_ino` before `rmdir` / dir-replacing `rename`
    /// (invoked with zero kernel locks held so [`Self::dir_has_live_backing_children`] is pure RAM).
    fn prepare_dir_emptiness(&self, _dir_ino: u64) -> Result<(), Errno> {
        Ok(())
    }

    /// Pure in-memory check whether `dir_ino` still has any live un-whiteout'd backing children.
    fn dir_has_live_backing_children(&self, _dir_ino: u64) -> Result<bool, Errno> {
        Ok(false)
    }

    /// Returns `true` if namespace and metadata mutations (`create_entry`, `unlink`,
    /// `rmdir`, `rename`, `chmod`, `chown`, `utimens`, `truncate`) should be forwarded
    /// to the fallible, lock-free `*_in_backing` hooks before mutating the local cache.
    ///
    /// Local / in-memory filesystems (`MemFs`, `TmpFs`, `ExtentFs`, `DevFs`, `ProcFs`)
    /// leave this `false` so their hot paths pay zero overhead.
    fn has_backing_mutations(&self) -> bool {
        false
    }

    /// Optional fallible, lock-free hook invoked BEFORE inserting a new entry into the
    /// local dentry/inode cache (when [`Self::has_backing_mutations`] is `true`).
    ///
    /// Invoked strictly outside all VFS/inode/dentry locks (`held_lock_count() == 0`)
    /// and with no quiescence epoch pin held, so RPC-backed filesystems (such as
    /// `VolumeFs`) may perform blocking host I/O safely.
    ///
    /// Returning `Ok(Some(entry))` populates the local inode with the backing-assigned
    /// inode number and metadata (`ino`, `mode`, `uid`, `gid`, `nlink`, `size`, `rdev`,
    /// `file_kind`, `backend_id`, `symlink_target`).
    /// Returning `Ok(None)` proceeds with `spec` unchanged.
    /// Returning `Err(errno)` aborts creation without mutating the local cache.
    fn create_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        _parent_ino: u64,
        _name: &[u8],
        _spec: &CreateInodeSpec,
    ) -> Result<Option<BackingEntry>, Errno> {
        Ok(None)
    }

    /// Optional fallible, lock-free hook invoked BEFORE removing `(parent_ino, name)`
    /// from the local dentry cache during `unlink` (`is_dir = false`) or `rmdir`
    /// (`is_dir = true`) when [`Self::has_backing_mutations`] is `true`.
    ///
    /// Invoked strictly outside all VFS/inode/dentry locks (`held_lock_count() == 0`)
    /// and with no quiescence epoch pin held. Returning `Err(errno)` aborts the
    /// removal without mutating the local cache.
    fn remove_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        _parent_ino: u64,
        _name: &[u8],
        _is_dir: bool,
    ) -> Result<(), Errno> {
        Ok(())
    }

    /// Optional fallible, lock-free hook invoked BEFORE renaming `(old_parent_ino, old_name)`
    /// to `(new_parent_ino, new_name)` in the local dentry cache when
    /// [`Self::has_backing_mutations`] is `true`.
    ///
    /// Invoked strictly outside `FsRename` and all VFS/inode/dentry locks
    /// (`held_lock_count() == 0`) and with no quiescence epoch pin held.
    /// Returning `Err(errno)` aborts the rename without mutating the local cache.
    #[allow(clippy::too_many_arguments)]
    fn rename_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        _old_parent_ino: u64,
        _old_name: &[u8],
        _new_parent_ino: u64,
        _new_name: &[u8],
        _flags: u32,
    ) -> Result<(), Errno> {
        Ok(())
    }

    /// Optional fallible, lock-free hook invoked BEFORE applying a metadata mutation
    /// (`chmod`, `fchmod`, `chown`, `fchown`, `utimens`, `futimens`, `truncate`,
    /// `ftruncate`, `open(O_TRUNC)`) to the local inode cache when
    /// [`Self::has_backing_mutations`] is `true`.
    ///
    /// Invoked strictly outside all VFS/inode/dentry locks (`held_lock_count() == 0`)
    /// and with no quiescence epoch pin held. Returning `Err(errno)` aborts the
    /// operation without mutating the local inode metadata.
    fn setattr_in_backing(
        &self,
        _thread: &RegisteredThread,
        _ino: u64,
        _attr: &BackingSetattr,
    ) -> Result<(), Errno> {
        Ok(())
    }

    /// Leaf-lock-only notification invoked after `create_entry` or `link_inode` inserts
    /// `(parent_ino, name)` (clears whiteouts and records overlay creation).
    fn on_entry_created(
        &self,
        _parent_ino: u64,
        _name: &[u8],
        _child_ino: u64,
        _child_inode: Handle<Inode>,
        _mode: u32,
        _backend_id: u64,
    ) {
    }

    /// Leaf-lock-only notification invoked after `unlink` or `rmdir` removes `(parent_ino, name)`
    /// (installs whiteout if the removed name exists in the read-only base image).
    fn on_entry_removed(&self, _parent_ino: u64, _name: &[u8], _child_ino: u64, _is_dir: bool) {}

    /// Leaf-lock-only notification invoked after `rename` moves `(old_parent_ino, old_name)`
    /// to `(new_parent_ino, new_name)`.
    #[allow(clippy::too_many_arguments)]
    fn on_entry_renamed(
        &self,
        _old_parent_ino: u64,
        _old_name: &[u8],
        _new_parent_ino: u64,
        _new_name: &[u8],
        _moved_ino: u64,
        _replaced_ino: Option<u64>,
        _is_dir: bool,
    ) {
    }

    /// Notification invoked after `chmod`, `chown`, or `utimens` updates `meta` (zero locks held).
    fn on_metadata_changed(
        &self,
        _thread: &RegisteredThread,
        _fs: &Filesystem,
        _ino: u64,
        _dentry: Option<Handle<Dentry>>,
        _meta: &InodeMeta,
    ) {
    }

    /// Optional truncation hook (`truncate` / `ftruncate` / `O_TRUNC`). Return `Ok(true)` if
    /// handled (including updating `InodeMeta::size`), or `Ok(false)` to use `MemFileStore`.
    fn truncate_inode(
        &self,
        _thread: &RegisteredThread,
        _fs: &Filesystem,
        _inode: Handle<Inode>,
        _ino: u64,
        _backend_id: u64,
        _new_len: u64,
    ) -> Result<bool, Errno> {
        Ok(false)
    }

    /// Optional notification invoked after an inode row is permanently freed from `Table<Inode>`.
    fn on_inode_free(&self, _ino: u64, _backend_id: u64) {}

    /// Extended inode-free notification carrying `thread`, freed `inode` handle,
    /// `file_kind`, `backend_id`, and final `nlink` (`0` for permanently unlinked
    /// inodes, `> 0` for evicted backing inodes). Defaults to [`Self::on_inode_free`].
    fn on_inode_free_with_thread(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        _inode: Handle<Inode>,
        _file_kind: FileKind,
        backend_id: u64,
        _nlink: u32,
    ) {
        self.on_inode_free(ino, backend_id);
    }

    /// Optional quota hook invoked before allocating a new inode.
    /// Return `Err(Errno::ENOSPC)` to reject inode creation (e.g. `tmpfs` `max_inodes`).
    fn try_reserve_inode(&self) -> Result<(), Errno> {
        Ok(())
    }

    /// Optional rollback hook if inode allocation fails after [`Self::try_reserve_inode`].
    fn release_inode_reservation(&self) {}

    /// Optional byte-quota hook invoked before growing or shrinking file content bytes.
    /// Positive `delta` reserves bytes (returning `Err(Errno::ENOSPC)` if over cap);
    /// negative `delta` releases bytes.
    fn adjust_bytes(&self, _delta: i64) -> Result<(), Errno> {
        Ok(())
    }

    /// Optional `tmpfs` quota limits `(max_bytes, max_inodes)` for VFS snapshotting.
    fn tmpfs_limits(&self) -> Option<(Option<u64>, Option<u64>)> {
        None
    }

    /// Optional per-filesystem advisory lock backend (`fcntl` record locks and `flock`).
    ///
    /// Local filesystems leave this `None` and use the in-kernel [`crate::lock::FileLocks`]
    /// table directly with zero overhead. Distributed filesystems (such as `VolumeFs`) or
    /// filesystems that reject advisory locks (such as `BucketFs`) return `Some(...)`.
    fn file_lock_backend(&self) -> Option<Arc<dyn FileLockBackend>> {
        None
    }
}
