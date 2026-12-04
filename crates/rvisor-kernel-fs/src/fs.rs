//! Per-filesystem columnar table set (`Table<Dentry>`, `Table<Inode>`, `Table<FrozenStr>`),
//! per-filesystem `ChainedHashTable<Dentry>`, cycle-free `rename`, memory accounting, and
//! clock-sweep dentry evictor.
//!
//! # Key invariants
//! - **Per-FS local index space (Hazard A:F7.1):** Every [`Filesystem`] owns its own
//!   [`TableSet`], so mounting multiple independent images or filesystems never collides
//!   dentry or inode indices.
//! - **Spike 1 layout:** `Header` stores generation parity ONLY; `DentryPin` and `InodePin`
//!   are **dense** `AtomicU32` columns to avoid 4x–16x clone page bloat; `DentryLock` is a
//!   **padded** `LockColumn<Dentry>` at `LockLevel::DentryRow` (unsaved).
//! - **Packed `DentryPin` word (Hazard O:D2.5):** Pin count and `CACHED`/`DEAD`/`UNLINKED`/
//!   `MOUNTPOINT`/`LRU_REF`/`EVICTABLE`/`PINNED_ROOT` bits share a single `AtomicU32`, so
//!   "pin unless dead" and "kill unless pinned" are each one atomic CAS.
//! - **Per-FS `FsRename` lock (Hazard A:F4 / O:D2.4):** All renames serialize on
//!   `LockLevel::FsRename`, lock `DentryRow`s strictly parent-before-child (with ascending
//!   index tie-breaking for unrelated directories), check ancestry under `FsRename`, and
//!   bracket mutations with `rename_seq` + per-dentry `SeqLock`s.
//! - **Memory accounting & eviction (Hazard A:F5.3):** Every filesystem reports exact
//!   `Host`-allocated bytes and supports budget-driven clock-sweep eviction of unpinned
//!   evictable leaf dentries with zero hot-path LRU lock.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent, FileDescription, FrozenStr, Inode, Mount};
use rvisor_kernel_core::{HostError, LockLevel, host};
use rvisor_kernel_table::{
    AtomicColumn, AtomicHandle, ChainedHashTable, ContainerGuardedColumn, GlobalLock,
    GuardedColumn, Handle, ListHead, ListLinks, LockColumn, OnlinePin, OwnerColumn,
    QuiescenceDomain, RegisteredThread, RowWriteGuard, SeqLock, SeqStamp, Table, TableConfig,
    TableSet, define_atomic_row, define_plain,
};

use crate::abi::{
    Dirent, RENAME_EXCHANGE, RENAME_NOREPLACE, S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Stat,
    UtimeSpec, is_dir, mode_to_dtype, validate_component_name,
};
use crate::name::{FrozenStrTable, hash_name, hash_parent_name, host_to_errno};
use crate::ops::FileKind;

// ---------------------------------------------------------------------------
// Packed DentryPin bit layout (Hazard O:D2.5)
// ---------------------------------------------------------------------------

/// Low 24 bits hold the external pin count (`0..=16_777_215`).
pub const DENTRY_PIN_MASK: u32 = 0x00FF_FFFF;
/// Dentry is currently linked in its parent directory and child hash table.
pub const DENTRY_FLAG_CACHED: u32 = 1 << 24;
/// Dentry has been permanently killed (evicted or unlinked at pin 0); no pin may land.
pub const DENTRY_FLAG_DEAD: u32 = 1 << 25;
/// Dentry was unlinked/rmdir'd from tree while pinned; kill & free when last pin drops.
pub const DENTRY_FLAG_UNLINKED: u32 = 1 << 26;
/// One or more child mounts are attached at this dentry.
pub const DENTRY_FLAG_MOUNTPOINT: u32 = 1 << 27;
/// Clock-sweep second-chance reference bit (updated only when leaf pin count changes).
pub const DENTRY_FLAG_LRU_REF: u32 = 1 << 28;
/// Dentry is backed by an external store or cacheable and may be reclaimed by the evictor.
pub const DENTRY_FLAG_EVICTABLE: u32 = 1 << 29;
/// Root dentry of this filesystem (never evicted while the filesystem exists).
pub const DENTRY_FLAG_PINNED_ROOT: u32 = 1 << 30;
/// Unlinked-but-pinned dentry holds one pin on `cold.parent` (released when killed).
pub const DENTRY_FLAG_PARENT_PINNED: u32 = 1 << 31;

/// Directory-state flag set under `DentryRow` when a directory is removed by `rmdir`
/// or replaced by `rename`, preventing a racing `create` from inserting children into a
/// dead directory (Hazard O:D2.4).
pub const DIR_STATE_DEAD: u32 = 1 << 0;
// Upper 24 bits of `DentryDirState::flags` count in-flight backing mutations in that directory.
const DIR_STATE_PENDING_UNIT: u32 = 1 << 8;
const DIR_STATE_PENDING_MASK: u32 = !0xFF;

// ---------------------------------------------------------------------------
// Packed InodePin bit layout
// ---------------------------------------------------------------------------

const INODE_PIN_MASK: u32 = 0x3FFF_FFFF;
const INODE_FLAG_EVICTABLE: u32 = 1 << 30;
const INODE_FLAG_DEAD: u32 = 1 << 31;

/// Maximum bucket-chain nodes scanned before aborting lock-free lookup on extreme churn.
const MAX_LOCKFREE_CHAIN_STEPS: usize = 4096;

static NEXT_FS_ID: AtomicU64 = AtomicU64::new(1);

/// Unique filesystem instance identifier (used as `Stat::dev`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct FsId(pub u64);

impl FsId {
    pub fn next() -> Self {
        Self(NEXT_FS_ID.fetch_add(1, Ordering::Relaxed))
    }

    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Advance the global `FsId` generator past `id` so future fresh mounts cannot collide
    /// with a device number restored from a snapshot.
    pub fn reserve_at_least(id: Self) {
        NEXT_FS_ID.fetch_max(id.0.saturating_add(1), Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Column row definitions (`Plain` / `AtomicRow`)
// ---------------------------------------------------------------------------

define_atomic_row! {
    /// Lock-free readable cold dentry fields, updated only under `DentryRow` lock + `DentrySeq`.
    #[derive(Debug)]
    pub struct DentryCold {
        /// Parent directory handle (`Handle::INVALID` for filesystem root).
        pub parent: AtomicHandle<Dentry>,
        /// Backing inode handle in this filesystem's `Table<Inode>`.
        pub inode: AtomicHandle<Inode>,
        /// Head handle of the frozen component name in this filesystem's `Table<FrozenStr>`.
        pub name: AtomicHandle<FrozenStr>,
        /// Precomputed 64-bit hash of the component name.
        pub name_hash: AtomicU64,
    }
}

define_plain! {
    /// Directory-specific state guarded by the dentry's own `LockLevel::DentryRow` lock.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct DentryDirState {
        /// Intrusive doubly-linked list of live children (for `readdir` and emptiness check).
        pub children: ListHead<Dentry>,
        /// Number of child mounts currently attached at this mountpoint.
        pub mount_refcount: u32,
        /// Directory lifecycle flags (`DIR_STATE_DEAD`).
        pub flags: u32,
    }
}

define_plain! {
    /// Full inode metadata guarded by the inode's `LockLevel::FileContent` lock.
    ///
    /// Includes the M2 Step 0 contract field `content: Handle<FileContent>` so
    /// `rvisor-kernel-mm` can attach extent-backed file content + reverse mappings
    /// with zero circular crate dependencies.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct InodeMeta {
        pub ino: u64,
        pub size: u64,
        pub rdev: u64,
        pub atime_ns: u64,
        pub mtime_ns: u64,
        pub ctime_ns: u64,
        /// Optional handle to `rvisor-kernel-mm` `FileContent` (extent map + rmap).
        pub content: Handle<FileContent>,
        /// Symlink target stored in this FS's `Table<FrozenStr>` when `S_IFLNK`.
        pub symlink_target: Handle<FrozenStr>,
        /// Filesystem-specific backend object ID (e.g., memfs buffer ID, attr node ID).
        pub backend_id: u64,
        pub mode: u32,
        pub uid: u32,
        pub gid: u32,
        pub nlink: u32,
        pub file_kind: u16,
        pub flags: u16,
        pub _pad: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<InodeMeta>() == 96);
};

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
    fn apply_to(&self, meta: &mut InodeMeta) {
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
}

// ---------------------------------------------------------------------------
// Table memory accounting & budget (Hazard A:F5.3)
// ---------------------------------------------------------------------------

/// Configurable memory / entry limits for a [`Filesystem`] or sandbox.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FsBudget {
    /// Maximum cached live dentries before eviction triggers (`None` = unlimited).
    pub max_dentries: Option<usize>,
    /// Maximum `Host`-allocated table bytes before eviction triggers (`None` = unlimited).
    pub max_bytes: Option<usize>,
}

/// Snapshot of `Host`-backed table memory used by a [`Filesystem`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FsMemoryStats {
    pub dentry_live_rows: usize,
    pub dentry_bytes: usize,
    pub inode_live_rows: usize,
    pub inode_bytes: usize,
    pub string_live_rows: usize,
    pub string_bytes: usize,
    pub hash_bytes: usize,
}

impl FsMemoryStats {
    /// Total `Host`-allocated bytes across all tables and the child hash table.
    #[inline]
    pub const fn total_bytes(&self) -> usize {
        self.dentry_bytes + self.inode_bytes + self.string_bytes + self.hash_bytes
    }
}

/// Result summary returned by a dentry eviction pass.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EvictionReport {
    pub evicted_dentries: usize,
    pub evicted_inodes: usize,
    pub skipped_pinned: usize,
    pub skipped_non_leaf: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
}

/// Sandbox-wide table memory tracker aggregating all mounted [`Filesystem`]s
/// (Hazard A:F5.3).
pub struct TableMemoryTracker {
    filesystems: RwLock<Vec<Weak<Filesystem>>>,
    budget: RwLock<FsBudget>,
}

impl TableMemoryTracker {
    pub fn new(budget: FsBudget) -> Arc<Self> {
        Arc::new(Self {
            filesystems: RwLock::new(Vec::new()),
            budget: RwLock::new(budget),
        })
    }

    pub fn register(&self, fs: &Arc<Filesystem>) {
        let mut list = self.filesystems.write().unwrap();
        list.retain(|w| w.strong_count() > 0);
        if !list.iter().any(|w| w.ptr_eq(&Arc::downgrade(fs))) {
            list.push(Arc::downgrade(fs));
        }
    }

    pub fn set_budget(&self, budget: FsBudget) {
        *self.budget.write().unwrap() = budget;
    }

    pub fn budget(&self) -> FsBudget {
        *self.budget.read().unwrap()
    }

    /// Aggregate memory statistics across all currently live registered filesystems.
    pub fn total_stats(&self) -> FsMemoryStats {
        let list = self.filesystems.read().unwrap();
        let mut acc = FsMemoryStats::default();
        for weak in list.iter() {
            if let Some(fs) = weak.upgrade() {
                let s = fs.memory_stats();
                acc.dentry_live_rows += s.dentry_live_rows;
                acc.dentry_bytes += s.dentry_bytes;
                acc.inode_live_rows += s.inode_live_rows;
                acc.inode_bytes += s.inode_bytes;
                acc.string_live_rows += s.string_live_rows;
                acc.string_bytes += s.string_bytes;
                acc.hash_bytes += s.hash_bytes;
            }
        }
        acc
    }

    pub fn total_bytes(&self) -> usize {
        self.total_stats().total_bytes()
    }

    pub fn is_over_budget(&self) -> bool {
        let budget = self.budget();
        let stats = self.total_stats();
        if let Some(max_d) = budget.max_dentries
            && stats.dentry_live_rows > max_d
        {
            return true;
        }
        if let Some(max_b) = budget.max_bytes
            && stats.total_bytes() > max_b
        {
            return true;
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Configuration for creating a Filesystem
// ---------------------------------------------------------------------------

/// Configuration knobs for constructing a [`Filesystem`].
#[derive(Clone, Debug)]
pub struct FilesystemConfig {
    pub fs_type: &'static str,
    pub dentry_table: TableConfig,
    pub inode_table: TableConfig,
    pub string_table: TableConfig,
    /// Power-of-two bucket count for the per-FS `ChainedHashTable<Dentry>`.
    pub hash_buckets: usize,
    /// Power-of-two shard count for bucket locks.
    pub hash_lock_shards: usize,
    /// Optional per-FS memory / dentry budget.
    pub budget: FsBudget,
    /// Whether newly created dentries default to evictable (true for backing-store caches,
    /// false for pure in-memory filesystems like tmpfs/memfs).
    pub default_evictable: bool,
}

impl Default for FilesystemConfig {
    fn default() -> Self {
        Self {
            fs_type: "memfs",
            dentry_table: TableConfig::default(),
            inode_table: TableConfig::default(),
            string_table: TableConfig::default(),
            hash_buckets: 4096,
            hash_lock_shards: 64,
            budget: FsBudget::default(),
            default_evictable: false,
        }
    }
}

impl FilesystemConfig {
    /// Compact configuration for small filesystems (e.g. procfs/sysfs/tests).
    pub fn compact(fs_type: &'static str) -> Self {
        Self {
            fs_type,
            dentry_table: TableConfig::small(),
            inode_table: TableConfig::small(),
            string_table: TableConfig::small(),
            hash_buckets: 256,
            hash_lock_shards: 16,
            budget: FsBudget::default(),
            default_evictable: false,
        }
    }
}

/// Parameters for creating a new inode + dentry entry.
#[derive(Clone, Debug)]
pub struct CreateInodeSpec {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub file_kind: FileKind,
    pub backend_id: u64,
    pub size: u64,
    pub symlink_target: Option<Vec<u8>>,
    pub evictable: Option<bool>,
    pub explicit_ino: Option<u64>,
    /// Optional `rvisor-kernel-mm` `FileContent` published atomically on inode allocation.
    pub content: Handle<FileContent>,
}

impl CreateInodeSpec {
    pub fn regular(mode_perms: u32, backend_id: u64) -> Self {
        Self {
            mode: S_IFREG | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::REGULAR,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: None,
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    pub fn directory(mode_perms: u32) -> Self {
        Self {
            mode: S_IFDIR | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::DIRECTORY,
            backend_id: 0,
            size: 0,
            symlink_target: None,
            evictable: None,
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    pub fn symlink(target: Vec<u8>) -> Self {
        let len = target.len() as u64;
        Self {
            mode: S_IFLNK | 0o777,
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::SYMLINK,
            backend_id: 0,
            size: len,
            symlink_target: Some(target),
            evictable: None,
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    /// A `mknod(2)` FIFO, socket or device node: `mode` carries type and permissions.
    /// Character devices open as the device `rdev` names; FIFOs open a pipe.
    pub fn special(mode: u32, rdev: u64) -> Self {
        let file_kind = match mode & S_IFMT {
            S_IFCHR => FileKind::CHAR_DEV,
            crate::abi::S_IFIFO => FileKind::PIPE,
            crate::abi::S_IFSOCK => FileKind::UNIX_SOCKET,
            _ => FileKind::UNKNOWN,
        };
        Self {
            mode,
            uid: 0,
            gid: 0,
            rdev,
            file_kind,
            backend_id: 0,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    pub fn char_dev(mode_perms: u32, rdev: u64, file_kind: FileKind, backend_id: u64) -> Self {
        Self {
            mode: S_IFCHR | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev,
            file_kind,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }
}

/// Outcome of a lock-free single-component child lookup.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LockfreeChildLookup {
    /// Child found together with its opening `SeqStamp` (sampled BEFORE validating parent).
    Found {
        dentry: Handle<Dentry>,
        seq_stamp: SeqStamp,
    },
    /// Authoritatively absent in the dentry cache (and no concurrent rename invalidated scan).
    NotFound,
    /// Concurrent rename / dentry mutation detected — caller must retry or fall back to pinned walk.
    Retry,
}

// ---------------------------------------------------------------------------
// Per-Filesystem Table Set (`Filesystem`)
// ---------------------------------------------------------------------------

/// Deferred post-lock cleanup returned by [`Filesystem::rename_inner`]:
/// `(old_name_to_free, replaced_dead_dentry)`.
type DeadDentryTriple = (Handle<Dentry>, Handle<FrozenStr>, Handle<Inode>);
type RenameCleanup = (Option<Handle<FrozenStr>>, Option<DeadDentryTriple>);

/// Result of [`Filesystem::precheck_rename_for_backing`].
enum RenamePrecheck<'a> {
    /// Proceed with `rename_entry_in_backing(old_parent_ino, ..., new_parent_ino, ...)`.
    Proceed(u64, u64, PendingRenameGuard<'a>),
    /// POSIX self-rename or same-inode no-op: return `Ok(())` without mutating backing or cache.
    Noop,
    /// A conflicting name or directory mark is in flight; wait outside locks and retry.
    Wait(Handle<Dentry>, Box<[u8]>),
}

enum RenameEntriesPrecheck {
    Noop,
    Wait(Handle<Dentry>, Box<[u8]>),
    Proceed { src_is_dir: bool, dst_is_dir: bool },
}

// Empty name marks the directory itself (valid component names are non-empty).
const PENDING_SELF_NAME: &[u8] = b"";

type PendingNameEntry = (Handle<Dentry>, Box<[u8]>);

#[derive(Default)]
struct PendingNames {
    // Leaf lock (never acquires LockLevel::*).
    entries: Mutex<Vec<PendingNameEntry>>,
    cv: Condvar,
}

impl PendingNames {
    fn has(entries: &[PendingNameEntry], parent: Handle<Dentry>, name: &[u8]) -> bool {
        entries.iter().any(|(p, n)| *p == parent && &**n == name)
    }

    fn contains(&self, parent: Handle<Dentry>, name: &[u8]) -> bool {
        Self::has(
            &self.entries.lock().unwrap_or_else(|e| e.into_inner()),
            parent,
            name,
        )
    }

    fn first_for_dir(&self, dir: Handle<Dentry>) -> Option<Box<[u8]>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(p, _)| *p == dir)
            .map(|(_, n)| n.clone())
    }

    fn remove(&self, parent: Handle<Dentry>, name: &[u8]) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = entries
            .iter()
            .position(|(p, n)| *p == parent && &**n == name)
        {
            entries.swap_remove(pos);
        }
        drop(entries);
        self.cv.notify_all();
    }

    fn wait(&self, parent: Handle<Dentry>, name: &[u8]) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        while Self::has(&entries, parent, name) {
            entries = self.cv.wait(entries).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct PendingNameGuard<'a> {
    fs: &'a Filesystem,
    parent: Handle<Dentry>,
    name: &'a [u8],
    active: bool,
}

impl<'a> PendingNameGuard<'a> {
    fn enter(
        fs: &'a Filesystem,
        parent_guard: &mut RowWriteGuard<'_, Dentry>,
        name: &'a [u8],
    ) -> Self {
        let parent = parent_guard.handle();
        fs.pending_names
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((parent, name.into()));
        parent_guard.write(&fs.dir_state).flags += DIR_STATE_PENDING_UNIT;
        Self {
            fs,
            parent,
            name,
            active: true,
        }
    }

    fn release(&mut self, locked: Option<&mut RowWriteGuard<'_, Dentry>>) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(g) = locked {
            self.fs.pending_names.remove(self.parent, self.name);
            g.write(&self.fs.dir_state).flags -= DIR_STATE_PENDING_UNIT;
        } else if let Some(mut g) = self.fs.dentry_lock.write(&self.fs.dentries, self.parent) {
            self.fs.pending_names.remove(self.parent, self.name);
            g.write(&self.fs.dir_state).flags -= DIR_STATE_PENDING_UNIT;
        } else {
            self.fs.pending_names.remove(self.parent, self.name);
        }
    }

    fn finish(mut self, parent_guard: &mut RowWriteGuard<'_, Dentry>) {
        self.release(Some(parent_guard));
    }
}

impl Drop for PendingNameGuard<'_> {
    fn drop(&mut self) {
        self.release(None);
    }
}

struct PendingRemoveGuard<'a> {
    name: PendingNameGuard<'a>,
    child_dir: Option<PendingNameGuard<'a>>,
}

impl<'a> PendingRemoveGuard<'a> {
    fn enter(
        fs: &'a Filesystem,
        parent_guard: &mut RowWriteGuard<'_, Dentry>,
        name: &'a [u8],
        child_dir_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
    ) -> Self {
        Self {
            name: PendingNameGuard::enter(fs, parent_guard, name),
            child_dir: child_dir_guard.map(|cg| PendingNameGuard::enter(fs, cg, PENDING_SELF_NAME)),
        }
    }

    fn finish(
        mut self,
        parent_guard: &mut RowWriteGuard<'_, Dentry>,
        child_guard: &mut RowWriteGuard<'_, Dentry>,
    ) {
        if let Some(mut c) = self.child_dir.take() {
            debug_assert_eq!(c.parent, child_guard.handle());
            c.release(Some(child_guard));
        }
        self.name.finish(parent_guard);
    }
}

struct PendingRenameGuard<'a> {
    old: PendingNameGuard<'a>,
    new: PendingNameGuard<'a>,
    src_dir: Option<PendingNameGuard<'a>>,
    dst_dir: Option<PendingNameGuard<'a>>,
}

impl<'a> PendingRenameGuard<'a> {
    fn enter_same_dir(
        fs: &'a Filesystem,
        dir_guard: &mut RowWriteGuard<'_, Dentry>,
        old_name: &'a [u8],
        new_name: &'a [u8],
        src_dir_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
        dst_dir_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
    ) -> Self {
        Self {
            old: PendingNameGuard::enter(fs, dir_guard, old_name),
            new: PendingNameGuard::enter(fs, dir_guard, new_name),
            src_dir: src_dir_guard.map(|sg| PendingNameGuard::enter(fs, sg, PENDING_SELF_NAME)),
            dst_dir: dst_dir_guard.map(|dg| PendingNameGuard::enter(fs, dg, PENDING_SELF_NAME)),
        }
    }

    fn enter_two_dirs(
        fs: &'a Filesystem,
        old_guard: &mut RowWriteGuard<'_, Dentry>,
        old_name: &'a [u8],
        new_guard: &mut RowWriteGuard<'_, Dentry>,
        new_name: &'a [u8],
        src_dir_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
        dst_dir_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
    ) -> Self {
        Self {
            old: PendingNameGuard::enter(fs, old_guard, old_name),
            new: PendingNameGuard::enter(fs, new_guard, new_name),
            src_dir: src_dir_guard.map(|sg| PendingNameGuard::enter(fs, sg, PENDING_SELF_NAME)),
            dst_dir: dst_dir_guard.map(|dg| PendingNameGuard::enter(fs, dg, PENDING_SELF_NAME)),
        }
    }

    fn finish_dirs(
        &mut self,
        src_guard: &mut RowWriteGuard<'_, Dentry>,
        dst_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
    ) {
        if let Some(mut s) = self.src_dir.take() {
            debug_assert_eq!(s.parent, src_guard.handle());
            s.release(Some(src_guard));
        }
        if let Some(mut d) = self.dst_dir.take() {
            let dg = dst_guard.expect("dst_dir mark requires dst_guard");
            debug_assert_eq!(d.parent, dg.handle());
            d.release(Some(dg));
        }
    }

    fn finish_same_dir(
        mut self,
        dir_guard: &mut RowWriteGuard<'_, Dentry>,
        src_guard: &mut RowWriteGuard<'_, Dentry>,
        dst_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
    ) {
        self.finish_dirs(src_guard, dst_guard);
        self.old.finish(dir_guard);
        self.new.finish(dir_guard);
    }

    fn finish_two_dirs(
        mut self,
        old_guard: &mut RowWriteGuard<'_, Dentry>,
        new_guard: &mut RowWriteGuard<'_, Dentry>,
        src_guard: &mut RowWriteGuard<'_, Dentry>,
        dst_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
    ) {
        self.finish_dirs(src_guard, dst_guard);
        self.old.finish(old_guard);
        self.new.finish(new_guard);
    }
}

/// A single mounted filesystem instance owning its own [`TableSet`]
/// (`Table<Dentry>`, `Table<Inode>`, `Table<FrozenStr>`, and per-FS `ChainedHashTable`).
pub struct Filesystem {
    id: AtomicU64,
    fs_type: &'static str,
    table_set: TableSet,
    next_ino: AtomicU64,
    default_evictable: bool,
    budget: RwLock<FsBudget>,
    evict_cursor: AtomicU32,
    backing: Option<Arc<dyn FsBacking>>,
    supports_lookup_miss: bool,
    allows_namespace_mutations: bool,
    needs_revalidate: bool,
    has_dynamic_symlinks: bool,
    has_backing_mutations: bool,
    pending_names: PendingNames,

    // --- Table<Dentry> and its columns ---
    pub(crate) dentries: Table<Dentry>,
    pub(crate) dentry_cold: AtomicColumn<Dentry, DentryCold>,
    pub(crate) dentry_pin: AtomicColumn<Dentry, AtomicU32>,
    pub(crate) dentry_seq: AtomicColumn<Dentry, SeqLock>,
    pub(crate) dentry_lock: LockColumn<Dentry>,
    pub(crate) hash_next: AtomicColumn<Dentry, AtomicHandle<Dentry>>,
    pub(crate) dir_state: GuardedColumn<Dentry, DentryDirState>,
    pub(crate) parent_owner: OwnerColumn<Dentry, Dentry>,
    pub(crate) sibling_links: ContainerGuardedColumn<Dentry, Dentry, ListLinks<Dentry>>,

    // --- Per-FS child index and rename serialization ---
    pub(crate) child_hash: ChainedHashTable<Dentry>,
    pub(crate) rename_lock: GlobalLock,
    pub(crate) rename_seq: SeqLock,

    // --- Table<Inode> and its columns ---
    pub(crate) inodes: Table<Inode>,
    pub(crate) inode_pin: AtomicColumn<Inode, AtomicU32>,
    pub(crate) inode_lock: LockColumn<Inode>,
    pub(crate) inode_meta: GuardedColumn<Inode, InodeMeta>,
    pub(crate) inode_fast_mode: AtomicColumn<Inode, AtomicU32>,
    pub(crate) inode_fast_symlink: AtomicColumn<Inode, AtomicHandle<FrozenStr>>,
    pub(crate) inode_fast_kind: AtomicColumn<Inode, AtomicU32>,
    pub(crate) inode_fast_content: AtomicColumn<Inode, AtomicHandle<FileContent>>,

    // --- Table<FrozenStr> ---
    pub(crate) strings: FrozenStrTable,

    // --- Immutable root handles ---
    root_dentry: Handle<Dentry>,
    root_inode: Handle<Inode>,
}

impl Filesystem {
    /// Construct a new [`Filesystem`] with its own isolated [`TableSet`] and root directory.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        config: FilesystemConfig,
        backing: Option<Arc<dyn FsBacking>>,
    ) -> Result<Arc<Self>, HostError> {
        let table_set = TableSet::new(quiescence);

        // Build Table<Dentry> with Spike 1 columnar layout.
        let dentries = table_set.create_table::<Dentry>(config.dentry_table);
        let dentry_cold = dentries.add_atomic_column::<DentryCold>()?;
        let dentry_pin = dentries.add_atomic_column::<AtomicU32>()?;
        let dentry_seq = dentries.add_atomic_column::<SeqLock>()?;
        let dentry_lock = dentries.add_padded_lock_column(LockLevel::DentryRow)?;
        let hash_next = dentries.add_atomic_column::<AtomicHandle<Dentry>>()?;
        let dir_state = dentries.add_guarded_column::<DentryDirState>(dentry_lock.domain())?;
        let parent_owner = dentries.add_owner_column::<Dentry>(&dentry_lock)?;
        let sibling_links =
            dentries.add_container_guarded_column::<Dentry, ListLinks<Dentry>>(&dentry_lock)?;

        // Per-FS child hash table at LockLevel::MountTable (strictly > DentryRow, never held with MountTable).
        let child_hash = ChainedHashTable::<Dentry>::new(
            config.hash_buckets,
            config.hash_lock_shards,
            LockLevel::MountTable,
        )?;
        let rename_lock = GlobalLock::new(LockLevel::FsRename);
        let rename_seq = SeqLock::new();

        // Build Table<Inode>.
        let inodes = table_set.create_table::<Inode>(config.inode_table);
        let inode_pin = inodes.add_atomic_column::<AtomicU32>()?;
        let inode_lock = inodes.add_lock_column(LockLevel::FileContent)?;
        let inode_meta = inodes.add_guarded_column::<InodeMeta>(inode_lock.domain())?;
        let inode_fast_mode = inodes.add_atomic_column::<AtomicU32>()?;
        let inode_fast_symlink = inodes.add_atomic_column::<AtomicHandle<FrozenStr>>()?;
        let inode_fast_kind = inodes.add_atomic_column::<AtomicU32>()?;
        let inode_fast_content = inodes.add_atomic_column::<AtomicHandle<FileContent>>()?;

        // Build Table<FrozenStr>.
        let strings = FrozenStrTable::new(&table_set, config.string_table)?;

        let now = host().realtime_nanos();

        // Allocate root inode (ino = 1, mode = S_IFDIR | 0o755, nlink = 2).
        let mut root_inode_draft = inodes.alloc_draft(thread)?;
        let root_mode = S_IFDIR | 0o755;
        inode_pin.init(&root_inode_draft, |p| p.store(1, Ordering::Relaxed));
        inode_meta.init(
            &mut root_inode_draft,
            InodeMeta {
                ino: 1,
                size: 0,
                rdev: 0,
                atime_ns: now,
                mtime_ns: now,
                ctime_ns: now,
                content: Handle::INVALID,
                symlink_target: Handle::INVALID,
                backend_id: 0,
                mode: root_mode,
                uid: 0,
                gid: 0,
                nlink: 2,
                file_kind: FileKind::DIRECTORY.raw(),
                flags: 0,
                _pad: 0,
            },
        );
        inode_fast_mode.init(&root_inode_draft, |m| m.store(root_mode, Ordering::Relaxed));
        inode_fast_symlink.init(&root_inode_draft, |s| {
            s.store(Handle::INVALID, Ordering::Relaxed)
        });
        inode_fast_kind.init(&root_inode_draft, |k| {
            k.store(FileKind::DIRECTORY.raw() as u32, Ordering::Relaxed)
        });
        inode_fast_content.init(&root_inode_draft, |c| {
            c.store(Handle::INVALID, Ordering::Relaxed)
        });
        let root_inode = root_inode_draft.publish();

        // Allocate root name ("/") and root dentry.
        let root_name = strings
            .alloc(thread, b"/")
            .map_err(|_| HostError::OutOfMemory)?;
        let root_name_hash = hash_name(b"/");

        let mut root_dentry_draft = dentries.alloc_draft(thread)?;
        dentry_cold.init(&root_dentry_draft, |c| {
            c.parent.store(Handle::INVALID, Ordering::Relaxed);
            c.inode.store(root_inode, Ordering::Relaxed);
            c.name.store(root_name, Ordering::Relaxed);
            c.name_hash.store(root_name_hash, Ordering::Relaxed);
        });
        dentry_pin.init(&root_dentry_draft, |p| {
            p.store(
                DENTRY_FLAG_CACHED | DENTRY_FLAG_PINNED_ROOT,
                Ordering::Relaxed,
            );
        });
        dir_state.init(
            &mut root_dentry_draft,
            DentryDirState {
                children: ListHead::empty(),
                mount_refcount: 0,
                flags: 0,
            },
        );
        sibling_links.init(&mut root_dentry_draft, ListLinks::unlinked());
        let root_dentry = root_dentry_draft.publish();

        let supports_lookup_miss = backing.as_ref().is_some_and(|b| b.supports_lookup_miss());
        let allows_namespace_mutations = backing
            .as_ref()
            .is_none_or(|b| b.allows_namespace_mutations());
        let needs_revalidate = backing.as_ref().is_some_and(|b| b.needs_revalidate());
        let has_dynamic_symlinks = backing.as_ref().is_some_and(|b| b.has_dynamic_symlinks());
        let has_backing_mutations = backing.as_ref().is_some_and(|b| b.has_backing_mutations());

        Ok(Arc::new(Self {
            id: AtomicU64::new(FsId::next().raw()),
            fs_type: config.fs_type,
            table_set,
            next_ino: AtomicU64::new(2),
            default_evictable: config.default_evictable,
            budget: RwLock::new(config.budget),
            evict_cursor: AtomicU32::new(0),
            backing,
            supports_lookup_miss,
            allows_namespace_mutations,
            needs_revalidate,
            has_dynamic_symlinks,
            has_backing_mutations,
            pending_names: PendingNames::default(),
            dentries,
            dentry_cold,
            dentry_pin,
            dentry_seq,
            dentry_lock,
            hash_next,
            dir_state,
            parent_owner,
            sibling_links,
            child_hash,
            rename_lock,
            rename_seq,
            inodes,
            inode_pin,
            inode_lock,
            inode_meta,
            inode_fast_mode,
            inode_fast_symlink,
            inode_fast_kind,
            inode_fast_content,
            strings,
            root_dentry,
            root_inode,
        }))
    }

    #[inline]
    pub fn id(&self) -> FsId {
        FsId(self.id.load(Ordering::Relaxed))
    }

    /// Restore a persisted [`FsId`] (device number) onto this filesystem instance.
    #[inline]
    pub fn set_id(&self, id: FsId) {
        self.id.store(id.raw(), Ordering::Relaxed);
        FsId::reserve_at_least(id);
    }

    /// Advance the per-filesystem inode allocator past `max_ino` (used after snapshot
    /// restore preserves explicit inode numbers).
    #[inline]
    pub fn advance_next_ino_past(&self, max_ino: u64) {
        self.next_ino
            .fetch_max(max_ino.saturating_add(1), Ordering::Relaxed);
    }

    #[inline]
    pub fn fs_type(&self) -> &'static str {
        self.fs_type
    }

    #[inline]
    pub fn table_set(&self) -> &TableSet {
        &self.table_set
    }

    #[inline]
    pub fn root_dentry(&self) -> Handle<Dentry> {
        self.root_dentry
    }

    #[inline]
    pub fn root_inode(&self) -> Handle<Inode> {
        self.root_inode
    }

    /// Advance the auto-assigned inode counter to at least `min_ino` (used by overlay
    /// filesystems like `ExtentFs` so newly created overlay inodes never collide with
    /// image-local base inode IDs).
    #[inline]
    pub fn ensure_next_ino_at_least(&self, min_ino: u64) {
        self.next_ino.fetch_max(min_ino, Ordering::AcqRel);
    }

    /// Allocate a fresh auto-assigned inode number from this filesystem's counter.
    #[inline]
    pub fn alloc_next_ino(&self) -> u64 {
        self.next_ino.fetch_add(1, Ordering::Relaxed)
    }

    pub fn usage(&self) -> FsUsage {
        self.backing.as_ref().map(|b| b.usage()).unwrap_or_default()
    }

    #[inline]
    pub fn has_backing(&self) -> bool {
        self.backing.is_some()
    }

    /// Returns `true` if this filesystem's backing store can materialize entries
    /// missing from the dentry cache (requiring fallback from lock-free lookup on miss).
    #[inline]
    pub fn supports_lookup_miss(&self) -> bool {
        self.supports_lookup_miss
    }

    /// Returns `true` if guest VFS namespace mutations (`mkdir`, `rmdir`, `unlink`,
    /// `symlink`, `link`, `rename`, `open(O_CREAT)`) are permitted on this filesystem.
    #[inline]
    pub fn allows_namespace_mutations(&self) -> bool {
        self.allows_namespace_mutations
    }

    /// Returns `true` if cached dentries require backing revalidation on lookup (`procfs`).
    #[inline]
    pub fn needs_revalidate(&self) -> bool {
        self.needs_revalidate
    }

    /// Returns `true` if symlink targets may be resolved dynamically (`procfs`).
    #[inline]
    pub fn has_dynamic_symlinks(&self) -> bool {
        self.has_dynamic_symlinks
    }

    /// Returns `true` if namespace and metadata mutations are forwarded to the
    /// fallible lock-free `*_in_backing` hooks on [`FsBacking`].
    #[inline]
    pub fn has_backing_mutations(&self) -> bool {
        self.has_backing_mutations
    }

    /// Forward a metadata mutation to [`FsBacking::setattr_in_backing`] strictly
    /// outside all VFS/inode/dentry locks and with no epoch pin held.
    ///
    /// No-op (`Ok(())`) when [`Self::has_backing_mutations`] is `false`.
    pub(crate) fn setattr_in_backing(
        &self,
        thread: &RegisteredThread,
        inode: Handle<Inode>,
        attr: &BackingSetattr,
    ) -> Result<(), Errno> {
        if !self.has_backing_mutations {
            return Ok(());
        }
        let Some(backing) = &self.backing else {
            return Ok(());
        };
        let ino = self.read_inode_meta(inode)?.ino;
        backing.setattr_in_backing(thread, ino, attr)
    }

    /// Optional regular-file creation override delegated to [`FsBacking::prepare_regular_file`].
    pub(crate) fn prepare_regular_file(
        &self,
        thread: &RegisteredThread,
        mode_perms: u32,
    ) -> Result<Option<(CreateInodeSpec, Handle<FileContent>)>, Errno> {
        match &self.backing {
            Some(b) => b.prepare_regular_file(thread, mode_perms),
            None => Ok(None),
        }
    }

    /// Rollback hook for [`Self::prepare_regular_file`].
    pub(crate) fn abort_regular_file(
        &self,
        thread: &RegisteredThread,
        spec: &CreateInodeSpec,
        content: Handle<FileContent>,
    ) {
        if let Some(b) = &self.backing {
            b.abort_regular_file(thread, spec, content);
        }
    }

    /// Optional truncation override delegated to [`FsBacking::truncate_inode`].
    pub(crate) fn truncate_inode(
        &self,
        thread: &RegisteredThread,
        inode: Handle<Inode>,
        new_len: u64,
    ) -> Result<bool, Errno> {
        let Some(b) = &self.backing else {
            return Ok(false);
        };
        let meta = self.read_inode_meta(inode)?;
        b.truncate_inode(thread, self, inode, meta.ino, meta.backend_id, new_len)
    }

    /// Notify backing store after metadata mutation (`chmod`, `chown`, `utimens`),
    /// strictly outside `inode_lock`.
    pub(crate) fn notify_metadata_changed(
        &self,
        thread: &RegisteredThread,
        dentry: Option<Handle<Dentry>>,
        inode: Handle<Inode>,
    ) {
        if let Some(b) = &self.backing
            && let Ok(meta) = self.read_inode_meta(inode)
        {
            b.on_metadata_changed(thread, self, meta.ino, dentry, &meta);
        }
    }

    pub fn budget(&self) -> FsBudget {
        *self.budget.read().unwrap()
    }

    pub fn set_budget(&self, budget: FsBudget) {
        *self.budget.write().unwrap() = budget;
    }

    // -----------------------------------------------------------------------
    // Memory accounting (Hazard A:F5.3)
    // -----------------------------------------------------------------------

    /// Exact `Host`-allocated table memory snapshot for this filesystem.
    pub fn memory_stats(&self) -> FsMemoryStats {
        let ds = self.dentries.stats();
        let is = self.inodes.stats();
        let ss = self.strings.stats();
        FsMemoryStats {
            dentry_live_rows: ds.live_rows,
            dentry_bytes: ds.header_bytes + ds.column_bytes,
            inode_live_rows: is.live_rows,
            inode_bytes: is.header_bytes + is.column_bytes,
            string_live_rows: ss.live_rows,
            string_bytes: ss.header_bytes + ss.column_bytes,
            hash_bytes: self.child_hash.allocated_bytes(),
        }
    }

    /// Total `Host`-allocated bytes currently held by this filesystem's tables.
    pub fn table_bytes(&self) -> usize {
        self.memory_stats().total_bytes()
    }

    /// Returns `true` if this filesystem currently exceeds its configured [`FsBudget`].
    pub fn is_over_budget(&self) -> bool {
        let budget = self.budget();
        let stats = self.memory_stats();
        if let Some(max_d) = budget.max_dentries
            && stats.dentry_live_rows > max_d
        {
            return true;
        }
        if let Some(max_b) = budget.max_bytes
            && stats.total_bytes() > max_b
        {
            return true;
        }
        false
    }

    // -----------------------------------------------------------------------
    // Atomic DentryPin operations (Hazard O:D2.5)
    // -----------------------------------------------------------------------

    /// Atomically increment the external pin count on `dentry`, failing (`false`) if
    /// `dentry` is stale or has `DENTRY_FLAG_DEAD` set.
    #[inline]
    pub fn try_pin_dentry(&self, pin: &OnlinePin<'_>, dentry: Handle<Dentry>) -> bool {
        let Some(word) = self.dentry_pin.get(pin, &self.dentries, dentry) else {
            return false;
        };
        let mut cur = word.load(Ordering::Acquire);
        loop {
            if (cur & DENTRY_FLAG_DEAD) != 0 {
                return false;
            }
            let count = cur & DENTRY_PIN_MASK;
            assert!(count < DENTRY_PIN_MASK, "dentry pin count overflow");
            let next = (cur + 1) | DENTRY_FLAG_LRU_REF;
            match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Decrement the external pin count on `dentry`. If the pin count reaches `0`
    /// and the dentry was previously unlinked (`DENTRY_FLAG_UNLINKED`), kills and
    /// reclaims the dentry (and its inode if `nlink == 0`) outside all locks, and
    /// iteratively releases any parent pin held while unlinked (`DENTRY_FLAG_PARENT_PINNED`).
    pub fn unpin_dentry(&self, thread: &RegisteredThread, mut dentry: Handle<Dentry>) {
        loop {
            let maybe_free = {
                let pin = thread.pin();
                let Some(word) = self.dentry_pin.get(&pin, &self.dentries, dentry) else {
                    return;
                };
                let mut cur = word.load(Ordering::Acquire);
                loop {
                    let count = cur & DENTRY_PIN_MASK;
                    debug_assert!(count > 0, "unpin_dentry underflow on {dentry:?}");
                    if count == 0 {
                        return;
                    }
                    let next_count = count - 1;
                    let mut next = (cur & !DENTRY_PIN_MASK) | next_count;
                    let killing = next_count == 0
                        && (cur & DENTRY_FLAG_UNLINKED) != 0
                        && (cur & DENTRY_FLAG_DEAD) == 0
                        && (cur & DENTRY_FLAG_MOUNTPOINT) == 0
                        && (cur & DENTRY_FLAG_PINNED_ROOT) == 0;
                    if killing {
                        next = (next & !DENTRY_FLAG_CACHED) | DENTRY_FLAG_DEAD;
                    }
                    match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
                    {
                        Ok(_) => {
                            if killing {
                                let has_parent_pin = (cur & DENTRY_FLAG_PARENT_PINNED) != 0;
                                let cold = self.dentry_cold.get(&pin, &self.dentries, dentry);
                                let triple = cold.map(|c| {
                                    (
                                        c.name.load(Ordering::Acquire),
                                        c.inode.load(Ordering::Acquire),
                                        if has_parent_pin {
                                            c.parent.load(Ordering::Acquire)
                                        } else {
                                            Handle::INVALID
                                        },
                                    )
                                });
                                break triple;
                            }
                            break None;
                        }
                        Err(actual) => cur = actual,
                    }
                }
            };

            let Some((name_h, inode_h, parent_h)) = maybe_free else {
                return;
            };
            self.finish_free_dead_dentry(thread, dentry, name_h, inode_h);
            if !parent_h.is_valid() {
                return;
            }
            dentry = parent_h;
        }
    }

    /// Read the current external pin count of `dentry` (for diagnostics / tests).
    pub fn dentry_pin_count(
        &self,
        thread: &RegisteredThread,
        dentry: Handle<Dentry>,
    ) -> Option<u32> {
        let pin = thread.pin();
        self.dentry_pin
            .get(&pin, &self.dentries, dentry)
            .map(|w| w.load(Ordering::Acquire) & DENTRY_PIN_MASK)
    }

    /// Read the raw `DentryPin` word (pin count + flags).
    #[inline]
    pub fn dentry_pin_word(&self, pin: &OnlinePin<'_>, dentry: Handle<Dentry>) -> Option<u32> {
        self.dentry_pin
            .get(pin, &self.dentries, dentry)
            .map(|w| w.load(Ordering::Acquire))
    }

    /// Mark an existing dentry as evictable or non-evictable (for tests / cache control).
    pub fn set_dentry_evictable(
        &self,
        thread: &RegisteredThread,
        dentry: Handle<Dentry>,
        evictable: bool,
    ) {
        let pin = thread.pin();
        if let Some(word) = self.dentry_pin.get(&pin, &self.dentries, dentry) {
            if evictable {
                word.fetch_or(DENTRY_FLAG_EVICTABLE, Ordering::AcqRel);
            } else {
                word.fetch_and(!DENTRY_FLAG_EVICTABLE, Ordering::AcqRel);
            }
        }
    }

    /// Single-CAS atomic kill if unpinned, not a mountpoint, not root, and not already dead.
    #[inline]
    fn try_kill_dentry_if_unpinned(&self, dentry: Handle<Dentry>, require_evictable: bool) -> bool {
        let Some(word) = self.dentry_pin.get_guarded(&self.dentries, dentry) else {
            return false;
        };
        let mut cur = word.load(Ordering::Acquire);
        loop {
            if (cur & DENTRY_PIN_MASK) != 0
                || (cur & DENTRY_FLAG_DEAD) != 0
                || (cur & DENTRY_FLAG_MOUNTPOINT) != 0
                || (cur & DENTRY_FLAG_PINNED_ROOT) != 0
            {
                return false;
            }
            if require_evictable && (cur & DENTRY_FLAG_EVICTABLE) == 0 {
                return false;
            }
            let next = (cur & !DENTRY_FLAG_CACHED) | DENTRY_FLAG_DEAD;
            match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Atomically mark a dentry `UNLINKED` (and clear `CACHED`); if its pin count is 0
    /// (and not mounted/root), simultaneously sets `DEAD` and returns `true` (caller must
    /// free the row after dropping locks). If the dentry remains alive while pinned, takes
    /// a pin on `cold.parent` (marked by `DENTRY_FLAG_PARENT_PINNED`) so `..` traversal
    /// through an open unlinked directory continues to find its parent even if the parent
    /// is subsequently `rmdir`'d (released when this dentry is finally killed in `unpin_dentry`).
    fn mark_dentry_unlinked_or_kill(&self, dentry: Handle<Dentry>) -> bool {
        let Some(word) = self.dentry_pin.get_guarded(&self.dentries, dentry) else {
            return false;
        };
        let parent_h = self
            .dentry_cold
            .get_guarded(&self.dentries, dentry)
            .map_or(Handle::INVALID, |c| c.parent.load(Ordering::Acquire));
        let parent_word = if parent_h.is_valid() && parent_h != dentry {
            self.dentry_pin.get_guarded(&self.dentries, parent_h)
        } else {
            None
        };
        let mut parent_pinned = false;
        let mut cur = word.load(Ordering::Acquire);
        loop {
            if (cur & DENTRY_FLAG_DEAD) != 0 {
                if parent_pinned && let Some(pw) = parent_word {
                    pw.fetch_sub(1, Ordering::AcqRel);
                }
                return false;
            }
            let count = cur & DENTRY_PIN_MASK;
            let can_kill = count == 0
                && (cur & DENTRY_FLAG_MOUNTPOINT) == 0
                && (cur & DENTRY_FLAG_PINNED_ROOT) == 0;
            if !can_kill
                && !parent_pinned
                && let Some(pw) = parent_word
            {
                // Caller holds `parent`'s `DentryRow` write lock, so `parent` is live.
                let mut pcur = pw.load(Ordering::Acquire);
                loop {
                    if (pcur & DENTRY_FLAG_DEAD) != 0 {
                        break;
                    }
                    let pcount = pcur & DENTRY_PIN_MASK;
                    assert!(pcount < DENTRY_PIN_MASK, "parent dentry pin count overflow");
                    let pnext = (pcur + 1) | DENTRY_FLAG_LRU_REF;
                    match pw.compare_exchange_weak(pcur, pnext, Ordering::AcqRel, Ordering::Acquire)
                    {
                        Ok(_) => {
                            parent_pinned = true;
                            break;
                        }
                        Err(actual) => pcur = actual,
                    }
                }
            }
            let next = if can_kill {
                (cur & !DENTRY_FLAG_CACHED) | DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD
            } else if parent_pinned {
                (cur & !DENTRY_FLAG_CACHED) | DENTRY_FLAG_UNLINKED | DENTRY_FLAG_PARENT_PINNED
            } else {
                (cur & !DENTRY_FLAG_CACHED) | DENTRY_FLAG_UNLINKED
            };
            match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    if can_kill
                        && parent_pinned
                        && let Some(pw) = parent_word
                    {
                        pw.fetch_sub(1, Ordering::AcqRel);
                    }
                    return can_kill;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn finish_free_dead_dentry(
        &self,
        thread: &RegisteredThread,
        dentry: Handle<Dentry>,
        name_h: Handle<FrozenStr>,
        inode_h: Handle<Inode>,
    ) {
        self.strings.free(thread, name_h);
        let _ = self.dentries.free(thread, dentry);
        self.unpin_inode(thread, inode_h);
    }

    // -----------------------------------------------------------------------
    // Mountpoint flag coordination (called under DentryRow + MountTable)
    // -----------------------------------------------------------------------

    pub(crate) fn is_dir_self_pending(&self, guard: &RowWriteGuard<'_, Dentry>) -> bool {
        (guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0
            && self
                .pending_names
                .contains(guard.handle(), PENDING_SELF_NAME)
    }

    pub(crate) fn wait_dir_self_pending(&self, dir: Handle<Dentry>) {
        self.pending_names.wait(dir, PENDING_SELF_NAME);
    }

    /// Register a child mount attached to `dentry` while holding `DentryRow` write lock.
    /// Pins `dentry` so it cannot be evicted while mounted, and sets `DENTRY_FLAG_MOUNTPOINT`.
    pub(crate) fn attach_mountpoint(
        &self,
        pin: &OnlinePin<'_>,
        guard: &mut RowWriteGuard<'_, Dentry>,
    ) -> Result<(), Errno> {
        let dentry = guard.handle();
        let ds = guard.read(&self.dir_state);
        if (ds.flags & DIR_STATE_DEAD) != 0 {
            return Err(Errno::ENOENT);
        }
        if self.is_dir_self_pending(guard) {
            return Err(Errno::EBUSY);
        }
        let inode_h = self
            .dentry_cold
            .get(pin, &self.dentries, dentry)
            .ok_or(Errno::ENOENT)?
            .inode
            .load(Ordering::Acquire);
        let mode = self
            .inode_mode_lockfree(pin, inode_h)
            .ok_or(Errno::ENOENT)?;
        if !is_dir(mode) {
            return Err(Errno::ENOTDIR);
        }
        if !self.try_pin_dentry(pin, dentry) {
            return Err(Errno::ENOENT);
        }
        let ds_mut = guard.write(&self.dir_state);
        ds_mut.mount_refcount = ds_mut.mount_refcount.checked_add(1).ok_or(Errno::ENOMEM)?;
        if ds_mut.mount_refcount == 1
            && let Some(word) = self.dentry_pin.get(pin, &self.dentries, dentry)
        {
            word.fetch_or(DENTRY_FLAG_MOUNTPOINT, Ordering::Release);
        }
        Ok(())
    }

    /// Detach a child mount from `dentry` while holding `DentryRow` write lock.
    /// Clears `DENTRY_FLAG_MOUNTPOINT` when `mount_refcount` hits 0.
    /// Caller must call [`Self::unpin_dentry`] AFTER dropping all locks.
    pub(crate) fn detach_mountpoint_locked(&self, guard: &mut RowWriteGuard<'_, Dentry>) {
        let dentry = guard.handle();
        let ds_mut = guard.write(&self.dir_state);
        ds_mut.mount_refcount = ds_mut.mount_refcount.saturating_sub(1);
        if ds_mut.mount_refcount == 0
            && let Some(word) = self.dentry_pin.get_guarded(&self.dentries, dentry)
        {
            word.fetch_and(!DENTRY_FLAG_MOUNTPOINT, Ordering::Release);
        }
    }

    // -----------------------------------------------------------------------
    // Inode operations & M2 Step 0 `Handle<FileContent>` contract
    // -----------------------------------------------------------------------

    /// Adjust backing byte-quota accounting (`+delta` reserves bytes, `-delta` releases).
    #[inline]
    pub fn adjust_bytes(&self, delta: i64) -> Result<(), Errno> {
        if delta == 0 {
            return Ok(());
        }
        if let Some(backing) = &self.backing {
            backing.adjust_bytes(delta)?;
        }
        Ok(())
    }

    /// Allocate and publish a new inode in this filesystem's `Table<Inode>`.
    pub fn alloc_inode(
        &self,
        thread: &RegisteredThread,
        spec: &CreateInodeSpec,
    ) -> Result<Handle<Inode>, Errno> {
        if let Some(backing) = &self.backing {
            backing.try_reserve_inode()?;
        }
        let ino = match spec.explicit_ino {
            Some(v) => v,
            None => self.next_ino.fetch_add(1, Ordering::Relaxed),
        };
        let symlink_h = match &spec.symlink_target {
            Some(target) => match self.strings.alloc(thread, target) {
                Ok(h) => h,
                Err(e) => {
                    if let Some(backing) = &self.backing {
                        backing.release_inode_reservation();
                    }
                    return Err(e);
                }
            },
            None => Handle::INVALID,
        };
        let now = host().realtime_nanos();
        let nlink = if is_dir(spec.mode) { 2 } else { 1 };
        let evictable = spec.evictable.unwrap_or(self.default_evictable);
        let initial_pin = 1u32 | if evictable { INODE_FLAG_EVICTABLE } else { 0 };

        let mut draft = match self.inodes.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                self.strings.free(thread, symlink_h);
                if let Some(backing) = &self.backing {
                    backing.release_inode_reservation();
                }
                return Err(host_to_errno(e));
            }
        };
        self.inode_pin
            .init(&draft, |p| p.store(initial_pin, Ordering::Relaxed));
        self.inode_meta.init(
            &mut draft,
            InodeMeta {
                ino,
                size: spec.size,
                rdev: spec.rdev,
                atime_ns: now,
                mtime_ns: now,
                ctime_ns: now,
                content: spec.content,
                symlink_target: symlink_h,
                backend_id: spec.backend_id,
                mode: spec.mode,
                uid: spec.uid,
                gid: spec.gid,
                nlink,
                file_kind: spec.file_kind.raw(),
                flags: 0,
                _pad: 0,
            },
        );
        self.inode_fast_mode
            .init(&draft, |m| m.store(spec.mode, Ordering::Relaxed));
        self.inode_fast_symlink
            .init(&draft, |s| s.store(symlink_h, Ordering::Relaxed));
        self.inode_fast_kind.init(&draft, |k| {
            k.store(spec.file_kind.raw() as u32, Ordering::Relaxed)
        });
        self.inode_fast_content
            .init(&draft, |c| c.store(spec.content, Ordering::Relaxed));
        Ok(draft.publish())
    }

    /// Free an unpublished candidate inode row that lost a concurrent hardlink
    /// materialization race without firing `FsBacking::on_inode_free_with_thread`.
    fn discard_unpublished_inode(&self, thread: &RegisteredThread, inode: Handle<Inode>) {
        if !inode.is_valid() {
            return;
        }
        let symlink_h = self
            .read_inode_meta(inode)
            .map_or(Handle::INVALID, |m| m.symlink_target);
        if let Some(word) = self.inode_pin.get_guarded(&self.inodes, inode) {
            word.fetch_or(INODE_FLAG_DEAD, Ordering::AcqRel);
        }
        self.strings.free(thread, symlink_h);
        let _ = self.inodes.free(thread, inode);
        if let Some(backing) = &self.backing {
            backing.release_inode_reservation();
        }
    }

    /// Increment the pin count of `inode` (used by hard links and cache pins).
    pub fn try_pin_inode(&self, pin: &OnlinePin<'_>, inode: Handle<Inode>) -> bool {
        let Some(word) = self.inode_pin.get(pin, &self.inodes, inode) else {
            return false;
        };
        let mut cur = word.load(Ordering::Acquire);
        loop {
            if (cur & INODE_FLAG_DEAD) != 0 {
                return false;
            }
            let count = cur & INODE_PIN_MASK;
            assert!(count < INODE_PIN_MASK, "inode pin count overflow");
            let next = cur + 1;
            match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Decrement the pin count of `inode`. Frees the inode row once both pin count
    /// is zero and either `nlink == 0` or the inode is cache-evictable.
    pub fn unpin_inode(&self, thread: &RegisteredThread, inode: Handle<Inode>) {
        if !inode.is_valid() {
            return;
        }
        let dropped_to_zero = {
            let pin = thread.pin();
            let Some(word) = self.inode_pin.get(&pin, &self.inodes, inode) else {
                return;
            };
            let mut cur = word.load(Ordering::Acquire);
            loop {
                let count = cur & INODE_PIN_MASK;
                if count == 0 {
                    return;
                }
                let next = (cur & !INODE_PIN_MASK) | (count - 1);
                match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break count == 1,
                    Err(actual) => cur = actual,
                }
            }
        };

        if !dropped_to_zero {
            return;
        }

        // Re-check under inode lock whether this inode should now be freed.
        let free_info = {
            let Some(guard) = self.inode_lock.write(&self.inodes, inode) else {
                return;
            };
            let meta = *guard.read(&self.inode_meta);
            let Some(word) = self.inode_pin.get_guarded(&self.inodes, inode) else {
                return;
            };
            let mut cur = word.load(Ordering::Acquire);
            loop {
                let count = cur & INODE_PIN_MASK;
                let evictable = (cur & INODE_FLAG_EVICTABLE) != 0;
                if count > 0 || (cur & INODE_FLAG_DEAD) != 0 || (meta.nlink > 0 && !evictable) {
                    break None;
                }
                let next = cur | INODE_FLAG_DEAD;
                match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => {
                        break Some((
                            meta.ino,
                            FileKind::from_raw(meta.file_kind),
                            meta.backend_id,
                            meta.nlink,
                            meta.symlink_target,
                        ));
                    }
                    Err(actual) => cur = actual,
                }
            }
        };

        if let Some((ino, file_kind, backend_id, nlink, symlink_h)) = free_info {
            self.strings.free(thread, symlink_h);
            let _ = self.inodes.free(thread, inode);
            if let Some(backing) = &self.backing {
                backing.on_inode_free_with_thread(thread, ino, inode, file_kind, backend_id, nlink);
            }
        }
    }

    /// Lock-free read of an inode's POSIX mode (`S_IF* | perms`).
    #[inline]
    pub fn inode_mode_lockfree(&self, pin: &OnlinePin<'_>, inode: Handle<Inode>) -> Option<u32> {
        self.inode_fast_mode
            .get(pin, &self.inodes, inode)
            .map(|a| a.load(Ordering::Acquire))
    }

    /// Lock-free read of an inode's [`FileKind`].
    #[inline]
    pub fn inode_kind_lockfree(
        &self,
        pin: &OnlinePin<'_>,
        inode: Handle<Inode>,
    ) -> Option<FileKind> {
        self.inode_fast_kind
            .get(pin, &self.inodes, inode)
            .map(|a| FileKind::from_raw(a.load(Ordering::Acquire) as u16))
    }

    /// Lock-free read of a symlink inode's target string bytes.
    pub fn readlink_lockfree(&self, pin: &OnlinePin<'_>, inode: Handle<Inode>) -> Option<Vec<u8>> {
        let sym_h = self
            .inode_fast_symlink
            .get(pin, &self.inodes, inode)?
            .load(Ordering::Acquire);
        if !sym_h.is_valid() {
            return None;
        }
        self.strings.read_to_vec(pin, sym_h)
    }

    /// Resolve a symlink inode's target bytes, consulting [`FsBacking::dynamic_readlink`]
    /// when `has_dynamic_symlinks()` is enabled (strictly outside kernel locks).
    pub fn readlink_inode(
        &self,
        thread: &RegisteredThread,
        inode: Handle<Inode>,
    ) -> Result<Vec<u8>, Errno> {
        if self.has_dynamic_symlinks
            && let Some(backing) = &self.backing
        {
            let ino = self.read_inode_meta(inode)?.ino;
            if let Some(target) = backing.dynamic_readlink(thread, ino)? {
                return Ok(target);
            }
        }
        let pin = thread.pin();
        self.readlink_lockfree(&pin, inode).ok_or(Errno::EIO)
    }

    /// Magic-link target of symlink `inode`, if its backing has one.
    pub fn magic_link(&self, thread: &RegisteredThread, inode: Handle<Inode>) -> Option<MagicLink> {
        if !self.has_dynamic_symlinks {
            return None;
        }
        let backing = self.backing.as_ref()?;
        let ino = self.read_inode_meta(inode).ok()?.ino;
        backing.magic_link(thread, ino)
    }

    /// Read full `Stat` metadata for `inode`.
    pub fn stat_inode(&self, inode: Handle<Inode>) -> Result<Stat, Errno> {
        let guard = self
            .inode_lock
            .read(&self.inodes, inode)
            .ok_or(Errno::ENOENT)?;
        let m = guard.read(&self.inode_meta);
        Ok(Stat {
            dev: self.id().raw(),
            ino: m.ino,
            mode: m.mode,
            nlink: m.nlink,
            uid: m.uid,
            gid: m.gid,
            rdev: m.rdev,
            size: m.size,
            blksize: 4096,
            blocks: m.size.div_ceil(512),
            atime_ns: m.atime_ns,
            mtime_ns: m.mtime_ns,
            ctime_ns: m.ctime_ns,
        })
    }

    /// Read a snapshot copy of `InodeMeta` for `inode`.
    pub fn read_inode_meta(&self, inode: Handle<Inode>) -> Result<InodeMeta, Errno> {
        let guard = self
            .inode_lock
            .read(&self.inodes, inode)
            .ok_or(Errno::ENOENT)?;
        Ok(*guard.read(&self.inode_meta))
    }

    /// Mutate `InodeMeta` under `LockLevel::FileContent` and synchronize atomic fast columns.
    pub fn update_inode_meta<R>(
        &self,
        inode: Handle<Inode>,
        f: impl FnOnce(&mut InodeMeta) -> R,
    ) -> Result<R, Errno> {
        let mut guard = self
            .inode_lock
            .write(&self.inodes, inode)
            .ok_or(Errno::ENOENT)?;
        let meta = guard.write(&self.inode_meta);
        let res = f(meta);
        let new_mode = meta.mode;
        let new_kind = meta.file_kind;
        let new_content = meta.content;
        let new_sym = meta.symlink_target;
        if let Some(m) = self.inode_fast_mode.get_guarded(&self.inodes, inode) {
            m.store(new_mode, Ordering::Release);
        }
        if let Some(k) = self.inode_fast_kind.get_guarded(&self.inodes, inode) {
            k.store(new_kind as u32, Ordering::Release);
        }
        if let Some(c) = self.inode_fast_content.get_guarded(&self.inodes, inode) {
            c.store(new_content, Ordering::Release);
        }
        if let Some(s) = self.inode_fast_symlink.get_guarded(&self.inodes, inode) {
            s.store(new_sym, Ordering::Release);
        }
        Ok(res)
    }

    /// **M2 Step 0 contract (`rvisor-kernel-mm` F3):** Attach or replace the optional
    /// `Handle<FileContent>` (extent map + reverse map) on `inode`.
    pub fn attach_file_content(
        &self,
        inode: Handle<Inode>,
        content: Handle<FileContent>,
    ) -> Result<Handle<FileContent>, Errno> {
        self.update_inode_meta(inode, |m| {
            let prev = m.content;
            m.content = content;
            prev
        })
    }

    /// **M2 Step 0 contract (`rvisor-kernel-mm` F3):** Lock-free read of the optional
    /// `Handle<FileContent>` attached to `inode`.
    #[inline]
    pub fn file_content_of(
        &self,
        pin: &OnlinePin<'_>,
        inode: Handle<Inode>,
    ) -> Option<Handle<FileContent>> {
        let h = self
            .inode_fast_content
            .get(pin, &self.inodes, inode)?
            .load(Ordering::Acquire);
        h.is_valid().then_some(h)
    }

    /// Return every valid `Handle<FileContent>` attached to a live inode of this filesystem.
    pub fn live_file_contents(&self, thread: &RegisteredThread) -> Vec<Handle<FileContent>> {
        let pin = thread.pin();
        let mut contents = Vec::new();
        self.inodes.for_each_live(|h| {
            if let Some(fc) = self.file_content_of(&pin, h) {
                contents.push(fc);
            }
        });
        contents
    }

    // -----------------------------------------------------------------------
    // Lock-free & locked single-component child lookup
    // -----------------------------------------------------------------------

    /// Lock-free child lookup inside `parent` using this filesystem's per-FS
    /// `ChainedHashTable<Dentry>` and arm64-safe `SeqLock` validation.
    ///
    /// Samples the child's `SeqStamp` BEFORE the caller validates `parent_seq`
    /// (Hazard O:D2.1) and checks `rename_seq` inside the bucket scan so a racing
    /// rename can never cause an infinite loop or a missed sibling.
    pub fn lookup_child_lockfree(
        &self,
        pin: &OnlinePin<'_>,
        parent: Handle<Dentry>,
        name: &[u8],
        rename_stamp: SeqStamp,
    ) -> LockfreeChildLookup {
        let name_hash = hash_name(name);
        let key_hash = hash_parent_name(parent, name_hash);

        let mut aborted = false;
        let mut steps = 0usize;
        let mut matched: Option<(Handle<Dentry>, SeqStamp)> = None;

        let _ = self
            .child_hash
            .lookup(pin, &self.dentries, &self.hash_next, key_hash, |slot| {
                steps += 1;
                if steps > MAX_LOCKFREE_CHAIN_STEPS || !self.rename_seq.read_validate(rename_stamp)
                {
                    aborted = true;
                    return true;
                }
                let seq_lock = self.dentry_seq.get_slot(slot);
                let Some(child_stamp) = seq_lock.try_read_begin() else {
                    aborted = true;
                    return true;
                };
                let cold = self.dentry_cold.get_slot(slot);
                let cand_parent = cold.parent.load(Ordering::Relaxed);
                let cand_nh = cold.name_hash.load(Ordering::Relaxed);
                if cand_parent != parent || cand_nh != name_hash {
                    return false;
                }
                let cand_name = cold.name.load(Ordering::Relaxed);
                let eq = self.strings.eq_bytes(pin, cand_name, name).unwrap_or(false);
                if !seq_lock.read_validate(child_stamp) {
                    aborted = true;
                    return true;
                }
                if eq {
                    // Reject already-dead/unlinked dentries.
                    let pw = self.dentry_pin.get_slot(slot).load(Ordering::Acquire);
                    if (pw & (DENTRY_FLAG_DEAD | DENTRY_FLAG_UNLINKED)) != 0 {
                        aborted = true;
                        return true;
                    }
                    matched = Some((slot.handle(), child_stamp));
                    return true;
                }
                false
            });

        if aborted || !self.rename_seq.read_validate(rename_stamp) {
            return LockfreeChildLookup::Retry;
        }
        match matched {
            Some((dentry, seq_stamp)) => LockfreeChildLookup::Found { dentry, seq_stamp },
            None => LockfreeChildLookup::NotFound,
        }
    }

    /// Locked child lookup inside `parent` (used by pinned fallback walk and mutations).
    ///
    /// If `self.backing` is present and the child is absent from cache, materializes
    /// the child from the backing store under `DentryRow(parent)` write lock with
    /// `DENTRY_FLAG_EVICTABLE` set.
    ///
    /// Returns a **pinned** child `Handle<Dentry>` (`try_pin_dentry` already taken!).
    pub fn lookup_child_pinned(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
    ) -> Result<Handle<Dentry>, Errno> {
        validate_component_name(name)?;
        let name_hash = hash_name(name);
        let key_hash = hash_parent_name(parent, name_hash);

        loop {
            // Fast locked path: shared read lock on parent.
            let cached_hit = {
                let guard = self
                    .dentry_lock
                    .read(&self.dentries, parent)
                    .ok_or(Errno::ENOENT)?;
                let dir_flags = guard.read(&self.dir_state).flags;
                if (dir_flags & DIR_STATE_DEAD) != 0 {
                    return Err(Errno::ENOENT);
                }
                let pin = thread.pin();
                let parent_inode = self
                    .dentry_cold
                    .get(&pin, &self.dentries, parent)
                    .ok_or(Errno::ENOENT)?
                    .inode
                    .load(Ordering::Acquire);
                let pmode = self
                    .inode_mode_lockfree(&pin, parent_inode)
                    .ok_or(Errno::ENOENT)?;
                if !is_dir(pmode) {
                    return Err(Errno::ENOTDIR);
                }

                let pending = (dir_flags & DIR_STATE_PENDING_MASK) != 0
                    && self.pending_names.contains(parent, name);
                if let Some(child) =
                    self.find_child_under_parent_lock(&pin, parent, name, name_hash, key_hash)
                    && self.try_pin_dentry(&pin, child)
                {
                    if pending || !self.needs_revalidate {
                        return Ok(child);
                    }
                    let child_inode = self
                        .dentry_cold
                        .get(&pin, &self.dentries, child)
                        .map_or(Handle::INVALID, |c| c.inode.load(Ordering::Acquire));
                    let child_seq = self
                        .dentry_seq
                        .get(&pin, &self.dentries, child)
                        .map(|s| s.read_begin());
                    Some((child, child_inode, child_seq))
                } else {
                    if pending {
                        return Err(Errno::ENOENT);
                    }
                    None
                }
            };

            if let Some((child, child_inode, child_seq)) = cached_hit {
                let answer = match &self.backing {
                    Some(backing) => self
                        .read_inode_meta(child_inode)
                        .map_or(Revalidated::Stale, |m| backing.revalidate(thread, m.ino)),
                    None => Revalidated::Valid,
                };
                // A link count of zero means unlinked here; no live entry may take one.
                let answer = match answer {
                    Revalidated::Fresh(attrs) if attrs.nlink == 0 => Revalidated::Stale,
                    other => other,
                };
                if let Revalidated::Fresh(attrs) = answer {
                    let _ = self.update_inode_meta(child_inode, |m| attrs.apply_to(m));
                }
                let valid = answer != Revalidated::Stale;
                if valid {
                    return Ok(child);
                }
                // Stale dynamic entry (e.g. exited PID or closed FD in procfs): drop our
                // pin, purge the stale cached subtree, and fall through to backing lookup.
                self.unpin_dentry(thread, child);
                if self.purge_stale_subtree(thread, parent, child, child_seq, 0) {
                    continue;
                }
            }
            break;
        }

        // If no read-through backing store, authoritatively ENOENT.
        if !self.supports_lookup_miss {
            return Err(Errno::ENOENT);
        }
        let Some(backing) = &self.backing else {
            return Err(Errno::ENOENT);
        };

        // Read-through materialization from backing store.
        let parent_ino = {
            let pin = thread.pin();
            let inode_h = self
                .dentry_cold
                .get(&pin, &self.dentries, parent)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            self.read_inode_meta(inode_h)?.ino
        };

        // Query backing outside DentryRow lock (never block under locks).
        let Some((entry, extra)) = backing.lookup_with_thread(thread, parent_ino, name)? else {
            return Err(Errno::ENOENT);
        };

        // Ensure `on_lookup_complete` ALWAYS runs strictly AFTER `parent_guard` is dropped,
        // even on early error returns or duplicate-lookup races.
        struct LookupCompleteGuard<'a> {
            backing: &'a dyn FsBacking,
            thread: &'a RegisteredThread,
            ino: u64,
            file_kind: FileKind,
        }
        impl Drop for LookupCompleteGuard<'_> {
            fn drop(&mut self) {
                self.backing
                    .on_lookup_complete(self.thread, self.ino, self.file_kind);
            }
        }
        let _lookup_complete = LookupCompleteGuard {
            backing: backing.as_ref(),
            thread,
            ino: entry.ino,
            file_kind: entry.file_kind,
        };

        let mut parent_guard = self
            .dentry_lock
            .write(&self.dentries, parent)
            .ok_or(Errno::ENOENT)?;
        let dir_flags = parent_guard.read(&self.dir_state).flags;
        if (dir_flags & DIR_STATE_DEAD) != 0 {
            return Err(Errno::ENOENT);
        }

        // Re-check cache after acquiring exclusive parent lock (avoid duplicate insert).
        {
            let pin = thread.pin();
            if let Some(existing) =
                self.find_child_under_parent_lock(&pin, parent, name, name_hash, key_hash)
                && self.try_pin_dentry(&pin, existing)
            {
                return Ok(existing);
            }
        }
        // Re-check backing whiteouts atomically under `parent_guard` so a concurrent
        // `unlink`/`rename` cannot have its whiteout resurrected by a racing cold lookup.
        if backing.is_hidden_in_backing(parent_ino, name) {
            return Err(Errno::ENOENT);
        }
        if (dir_flags & DIR_STATE_PENDING_MASK) != 0 {
            if self.pending_names.contains(parent, PENDING_SELF_NAME) {
                drop(parent_guard);
                drop(_lookup_complete);
                self.pending_names.wait(parent, PENDING_SELF_NAME);
                return self.lookup_child_pinned(thread, parent, name);
            }
            if self.pending_names.contains(parent, name) {
                return Err(Errno::ENOENT);
            }
        }

        let evictable = extra.evictable.unwrap_or(true);
        let reused_inode = extra.existing_inode.and_then(|ih| {
            let pin = thread.pin();
            self.try_pin_inode(&pin, ih).then_some(ih)
        });
        let mut discarded_candidate: Option<Handle<Inode>> = None;
        let (inode_h, allocated_new) = match reused_inode {
            Some(ih) => (ih, false),
            None => {
                let spec = CreateInodeSpec {
                    mode: entry.mode,
                    uid: entry.uid,
                    gid: entry.gid,
                    rdev: entry.rdev,
                    file_kind: entry.file_kind,
                    backend_id: entry.backend_id,
                    size: entry.size,
                    symlink_target: entry.symlink_target,
                    evictable: Some(evictable),
                    explicit_ino: Some(entry.ino),
                    content: extra.content,
                };
                let candidate = self.alloc_inode(thread, &spec)?;
                let _ = self.update_inode_meta(candidate, |m| {
                    m.nlink = entry.nlink;
                    if let Some(ts) = extra.atime_ns {
                        m.atime_ns = ts;
                    }
                    if let Some(ts) = extra.mtime_ns {
                        m.mtime_ns = ts;
                    }
                    if let Some(ts) = extra.ctime_ns {
                        m.ctime_ns = ts;
                    }
                });
                let existing = {
                    let pin = thread.pin();
                    backing.register_or_get_inode(&pin, self, entry.ino, candidate)
                };
                match existing {
                    Some(existing_h) => {
                        discarded_candidate = Some(candidate);
                        (existing_h, false)
                    }
                    None => (candidate, true),
                }
            }
        };

        let child = match self.insert_new_dentry_locked(
            thread,
            &mut parent_guard,
            name,
            inode_h,
            evictable,
            true, // start pinned for caller!
        ) {
            Ok(c) => c,
            Err(e) => {
                drop(parent_guard);
                if let Some(cand) = discarded_candidate {
                    self.discard_unpublished_inode(thread, cand);
                }
                if allocated_new {
                    // Mark evictable without zeroing `m.nlink` so `unpin_inode` reclaims
                    // the failed materialization without falsely reporting an unlink.
                    if let Some(word) = self.inode_pin.get_guarded(&self.inodes, inode_h) {
                        word.fetch_or(INODE_FLAG_EVICTABLE, Ordering::AcqRel);
                    }
                }
                self.unpin_inode(thread, inode_h);
                return Err(e);
            }
        };
        drop(parent_guard);

        if let Some(cand) = discarded_candidate {
            self.discard_unpublished_inode(thread, cand);
        }
        // Complete lookup bookkeeping before triggering any budget eviction pass.
        drop(_lookup_complete);

        if allocated_new {
            backing.on_inode_materialized(entry.ino, inode_h);
            if self.needs_revalidate
                && evictable
                && let Some(max_d) = self.budget().max_dentries
                && self.dentries.stats().live_rows > max_d
            {
                // Keep dynamic virtual filesystems (procfs) strictly bounded across
                // high-churn process lifetimes without evicting pinned or active paths.
                for _ in 0..3 {
                    let live = self.dentries.stats().live_rows;
                    if live <= max_d {
                        break;
                    }
                    let batch = (live - max_d).max(16);
                    let rep = self.evict_unpinned(thread, batch);
                    if rep.evicted_dentries == 0 {
                        break;
                    }
                }
                self.poll_reclaim();
            }
        }
        Ok(child)
    }

    /// Bottom-up detach of a stale cached dentry (and any cached descendants) for
    /// dynamic filesystems whose `FsBacking::revalidate` returned `false`.
    /// Returns `true` if `(parent, child)` was skipped because it is marked pending.
    fn purge_stale_subtree(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        child: Handle<Dentry>,
        expected_seq: Option<SeqStamp>,
        depth: usize,
    ) -> bool {
        if depth > 8 || parent == child {
            return false;
        }
        // Check `expected_seq` and the pending mark before Phase 1 so a stale
        // revalidation cannot purge cached descendants of a renamed directory.
        let mut expected_name = None;
        if depth == 0 {
            let Some(parent_guard) = self.dentry_lock.read(&self.dentries, parent) else {
                return false;
            };
            if self.parent_owner.owner_of(&self.dentries, child) != Some(parent) {
                return false;
            }
            let pin = thread.pin();
            let Some(c_cold) = self.dentry_cold.get(&pin, &self.dentries, child) else {
                return false;
            };
            if c_cold.parent.load(Ordering::Acquire) != parent {
                return false;
            }
            let Some(c_seq) = self.dentry_seq.get(&pin, &self.dentries, child) else {
                return false;
            };
            let name_h = c_cold.name.load(Ordering::Acquire);
            let Some(cname) = self.strings.read_to_vec(&pin, name_h) else {
                return false;
            };
            if let Some(stamp) = expected_seq
                && !c_seq.read_validate(stamp)
            {
                return false;
            }
            if (parent_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0
                && self.pending_names.contains(parent, &cname)
            {
                return true;
            }
            expected_name = Some(cname);
        }
        // Phase 1: Snapshot immediate cached children under shared read lock on `child`.
        let grandchildren: Vec<Handle<Dentry>> = {
            let Some(guard) = self.dentry_lock.read(&self.dentries, child) else {
                return false;
            };
            let ds = guard.read(&self.dir_state);
            if ds.mount_refcount > 0 || ds.flags != 0 {
                return false;
            }
            let mut out = Vec::with_capacity(ds.children.len() as usize);
            let mut cur = ds.children.head;
            while cur.is_valid() {
                let next = self
                    .sibling_links
                    .read(&guard, &self.parent_owner, &self.dentries, cur)
                    .next;
                out.push(cur);
                cur = next;
            }
            out
        };

        // Detaching a grandchild moves `child`'s sequence, so after that the stamp
        // cannot tell a rename of `child` from this walk's own work; its name can.
        let stamp_still_meaningful = grandchildren.is_empty();
        for gc in grandchildren {
            let _ = self.purge_stale_subtree(thread, child, gc, None, depth + 1);
        }

        // Phase 2: Acquire parent -> child write locks and detach `child` from `parent`.
        let deferred = {
            let Some(mut parent_guard) = self.dentry_lock.write(&self.dentries, parent) else {
                return false;
            };
            if self.parent_owner.owner_of(&self.dentries, child) != Some(parent) {
                return false;
            }
            let Some(mut child_guard) = self
                .dentry_lock
                .try_write_child_checked(&self.dentries, &parent_guard, child)
                .ok()
                .flatten()
            else {
                return false;
            };
            let cds = child_guard.read(&self.dir_state);
            if cds.mount_refcount > 0 || !cds.children.is_empty() || cds.flags != 0 {
                return false;
            }
            let Some(c_cold) = self.dentry_cold.get_guarded(&self.dentries, child) else {
                return false;
            };
            if c_cold.parent.load(Ordering::Acquire) != parent {
                return false;
            }
            let c_seq = self
                .dentry_seq
                .get_guarded(&self.dentries, child)
                .expect("locked child must exist");
            if stamp_still_meaningful
                && let Some(stamp) = expected_seq
                && !c_seq.read_validate(stamp)
            {
                return false;
            }
            let name_h = c_cold.name.load(Ordering::Acquire);
            let pending = (parent_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0;
            if pending && depth > 0 && self.pending_names.contains(parent, PENDING_SELF_NAME) {
                return false;
            }
            if pending || expected_name.is_some() {
                let pin = thread.pin();
                let cname = self.strings.read_to_vec(&pin, name_h);
                if expected_name.is_some() && cname != expected_name {
                    return false;
                }
                if pending
                    && let Some(cname) = cname
                    && self.pending_names.contains(parent, &cname)
                {
                    return true;
                }
            }
            let name_hash = c_cold.name_hash.load(Ordering::Acquire);
            let inode_h = c_cold.inode.load(Ordering::Acquire);
            let key_hash = hash_parent_name(parent, name_hash);

            let p_seq = self
                .dentry_seq
                .get_guarded(&self.dentries, parent)
                .expect("locked parent must exist");
            let killed = {
                let _pg = p_seq.write_begin();
                let _cg = c_seq.write_begin();
                child_guard.write(&self.dir_state).flags |= DIR_STATE_DEAD;
                self.child_hash
                    .remove(&self.dentries, &self.hash_next, key_hash, child);
                let mut list = parent_guard.read(&self.dir_state).children;
                list.remove_container(
                    &mut parent_guard,
                    &self.parent_owner,
                    &self.dentries,
                    &self.sibling_links,
                    child,
                );
                parent_guard.write(&self.dir_state).children = list;
                self.mark_dentry_unlinked_or_kill(child)
            };
            killed.then_some((child, name_h, inode_h))
        };

        if let Some((ch, nh, ih)) = deferred {
            self.finish_free_dead_dentry(thread, ch, nh, ih);
        }
        false
    }

    /// Helper searching `child_hash` while the caller holds at least a read lock on `parent`
    /// (preventing concurrent mutations to `parent`'s children).
    fn find_child_under_parent_lock(
        &self,
        pin: &OnlinePin<'_>,
        parent: Handle<Dentry>,
        name: &[u8],
        name_hash: u64,
        key_hash: u64,
    ) -> Option<Handle<Dentry>> {
        // Retry if a concurrent unrelated rename moves a colliding node in the same bucket.
        loop {
            let r_stamp = self.rename_seq.read_begin();
            let mut aborted = false;
            let mut steps = 0usize;
            let found =
                self.child_hash
                    .lookup(pin, &self.dentries, &self.hash_next, key_hash, |slot| {
                        steps += 1;
                        if steps > MAX_LOCKFREE_CHAIN_STEPS
                            || !self.rename_seq.read_validate(r_stamp)
                        {
                            aborted = true;
                            return true;
                        }
                        let cold = self.dentry_cold.get_slot(slot);
                        if cold.parent.load(Ordering::Acquire) != parent
                            || cold.name_hash.load(Ordering::Acquire) != name_hash
                        {
                            return false;
                        }
                        let cname = cold.name.load(Ordering::Acquire);
                        if self.strings.eq_bytes(pin, cname, name).unwrap_or(false) {
                            let pw = self.dentry_pin.get_slot(slot).load(Ordering::Acquire);
                            return (pw & (DENTRY_FLAG_DEAD | DENTRY_FLAG_UNLINKED)) == 0;
                        }
                        false
                    });
            if !aborted && self.rename_seq.read_validate(r_stamp) {
                return found;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Directory mutation primitives: create, mkdir, symlink, link, unlink, rmdir
    // -----------------------------------------------------------------------

    /// Create a new child entry `(parent, name)` backed by a fresh inode described by `spec`.
    ///
    /// Returns `(child_dentry, child_inode)` with `child_dentry` **pinned** (`pin_count >= 1`)
    /// if `pin_result` is `true`, or cached at pin 0 if `pin_result` is `false`.
    pub fn create_entry(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
        spec: &CreateInodeSpec,
        pin_result: bool,
    ) -> Result<(Handle<Dentry>, Handle<Inode>), Errno> {
        validate_component_name(name)?;
        if name == b"." || name == b".." {
            return Err(Errno::EEXIST);
        }
        let name_hash = hash_name(name);
        let key_hash = hash_parent_name(parent, name_hash);

        // For read-through / overlay filesystems without backing-mutation hooks, verify
        // an uncached base entry does not already exist under `(parent, name)` strictly
        // outside `DentryRow` lock.
        if self.supports_lookup_miss
            && !self.has_backing_mutations
            && let Some(backing) = &self.backing
        {
            let parent_ino = {
                let p_ino_h = {
                    let pin = thread.pin();
                    self.dentry_cold
                        .get(&pin, &self.dentries, parent)
                        .ok_or(Errno::ENOENT)?
                        .inode
                        .load(Ordering::Acquire)
                };
                self.read_inode_meta(p_ino_h)?.ino
            };
            if backing.exists_in_backing(parent_ino, name)? {
                return Err(Errno::EEXIST);
            }
        }

        // For RPC-backed filesystems, invoke `create_entry_in_backing` strictly outside
        // all VFS/inode/dentry locks and with no epoch pin held before mutating local tables.
        let mut effective_spec = None;
        let mut backing_nlink = None;
        // Declared before the second `parent_guard` so early returns drop `parent_guard` first.
        let mut pending_create = None;
        if self.has_backing_mutations
            && let Some(backing) = &self.backing
        {
            let parent_ino = loop {
                let mut parent_guard = self
                    .dentry_lock
                    .write(&self.dentries, parent)
                    .ok_or(Errno::ENOENT)?;
                let dir_flags = parent_guard.read(&self.dir_state).flags;
                if (dir_flags & DIR_STATE_DEAD) != 0 {
                    return Err(Errno::ENOENT);
                }
                if (dir_flags & DIR_STATE_PENDING_MASK) != 0 {
                    if self.pending_names.contains(parent, PENDING_SELF_NAME) {
                        drop(parent_guard);
                        self.pending_names.wait(parent, PENDING_SELF_NAME);
                        continue;
                    }
                    if self.pending_names.contains(parent, name) {
                        drop(parent_guard);
                        self.pending_names.wait(parent, name);
                        continue;
                    }
                }
                let parent_inode = {
                    let pin = thread.pin();
                    let p_ino_h = self
                        .dentry_cold
                        .get(&pin, &self.dentries, parent)
                        .ok_or(Errno::ENOENT)?
                        .inode
                        .load(Ordering::Acquire);
                    let pmode = self
                        .inode_mode_lockfree(&pin, p_ino_h)
                        .ok_or(Errno::ENOENT)?;
                    if !is_dir(pmode) {
                        return Err(Errno::ENOTDIR);
                    }
                    if self
                        .find_child_under_parent_lock(&pin, parent, name, name_hash, key_hash)
                        .is_some()
                    {
                        return Err(Errno::EEXIST);
                    }
                    p_ino_h
                };
                pending_create = Some(PendingNameGuard::enter(self, &mut parent_guard, name));
                drop(parent_guard);
                break self.read_inode_meta(parent_inode)?.ino;
            };
            if let Some(entry) = backing.create_entry_in_backing(thread, parent_ino, name, spec)? {
                if entry.nlink != 0 {
                    backing_nlink = Some(entry.nlink);
                }
                effective_spec = Some(CreateInodeSpec {
                    mode: entry.mode,
                    uid: entry.uid,
                    gid: entry.gid,
                    rdev: entry.rdev,
                    file_kind: entry.file_kind,
                    backend_id: entry.backend_id,
                    size: entry.size,
                    symlink_target: entry.symlink_target.or_else(|| spec.symlink_target.clone()),
                    evictable: spec.evictable,
                    explicit_ino: Some(entry.ino),
                    content: spec.content,
                });
            }
        }
        let spec = effective_spec.as_ref().unwrap_or(spec);

        let mut parent_guard = self
            .dentry_lock
            .write(&self.dentries, parent)
            .ok_or(Errno::ENOENT)?;
        if (parent_guard.read(&self.dir_state).flags & DIR_STATE_DEAD) != 0 {
            return Err(Errno::ENOENT);
        }

        let parent_inode = {
            let pin = thread.pin();
            let p_ino_h = self
                .dentry_cold
                .get(&pin, &self.dentries, parent)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            let pmode = self
                .inode_mode_lockfree(&pin, p_ino_h)
                .ok_or(Errno::ENOENT)?;
            if !is_dir(pmode) {
                return Err(Errno::ENOTDIR);
            }
            if self
                .find_child_under_parent_lock(&pin, parent, name, name_hash, key_hash)
                .is_some()
            {
                return Err(Errno::EEXIST);
            }
            p_ino_h
        };

        let inode_h = self.alloc_inode(thread, spec)?;
        if let Some(nlink) = backing_nlink {
            let _ = self.update_inode_meta(inode_h, |m| m.nlink = nlink);
        }
        let evictable = spec.evictable.unwrap_or(self.default_evictable);
        let child_h = match self.insert_new_dentry_locked(
            thread,
            &mut parent_guard,
            name,
            inode_h,
            evictable,
            pin_result,
        ) {
            Ok(h) => h,
            Err(e) => {
                drop(parent_guard);
                let _ = self.update_inode_meta(inode_h, |m| m.nlink = 0);
                self.unpin_inode(thread, inode_h);
                return Err(e);
            }
        };

        // Update parent directory timestamps (and nlink if child is a subdirectory).
        let now = host().realtime_nanos();
        let child_is_dir = is_dir(spec.mode);
        let parent_ino = self
            .update_inode_meta(parent_inode, |m| {
                m.mtime_ns = now;
                m.ctime_ns = now;
                if child_is_dir {
                    m.nlink = m.nlink.saturating_add(1);
                }
                m.ino
            })
            .unwrap_or(0);
        if let Some(backing) = &self.backing {
            let child_ino = self.read_inode_meta(inode_h).map_or(0, |m| m.ino);
            backing.on_entry_created(
                parent_ino,
                name,
                child_ino,
                inode_h,
                spec.mode,
                spec.backend_id,
            );
        }
        if let Some(guard) = pending_create.take() {
            guard.finish(&mut parent_guard);
        }

        Ok((child_h, inode_h))
    }

    /// Create a hard link `(parent, name)` pointing to an existing non-directory `target_inode`.
    pub fn link_inode(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
        target_inode: Handle<Inode>,
        pin_result: bool,
    ) -> Result<Handle<Dentry>, Errno> {
        validate_component_name(name)?;
        if name == b"." || name == b".." {
            return Err(Errno::EEXIST);
        }
        let name_hash = hash_name(name);
        let key_hash = hash_parent_name(parent, name_hash);

        let mut checked_backing = !self.supports_lookup_miss || self.backing.is_none();
        let mut parent_guard = loop {
            let guard = self
                .dentry_lock
                .write(&self.dentries, parent)
                .ok_or(Errno::ENOENT)?;
            let dir_flags = guard.read(&self.dir_state).flags;
            if (dir_flags & DIR_STATE_DEAD) != 0 {
                return Err(Errno::ENOENT);
            }
            if self.has_backing_mutations && (dir_flags & DIR_STATE_PENDING_MASK) != 0 {
                if self.pending_names.contains(parent, PENDING_SELF_NAME) {
                    drop(guard);
                    self.pending_names.wait(parent, PENDING_SELF_NAME);
                    continue;
                }
                if self.pending_names.contains(parent, name) {
                    drop(guard);
                    self.pending_names.wait(parent, name);
                    continue;
                }
            }
            if !checked_backing && let Some(backing) = &self.backing {
                let p_ino_h = {
                    let pin = thread.pin();
                    self.dentry_cold
                        .get(&pin, &self.dentries, parent)
                        .ok_or(Errno::ENOENT)?
                        .inode
                        .load(Ordering::Acquire)
                };
                drop(guard);
                let parent_ino = self.read_inode_meta(p_ino_h)?.ino;
                if backing.exists_in_backing(parent_ino, name)? {
                    return Err(Errno::EEXIST);
                }
                checked_backing = true;
                continue;
            }
            break guard;
        };

        let parent_inode = {
            let pin = thread.pin();
            let p_ino_h = self
                .dentry_cold
                .get(&pin, &self.dentries, parent)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            let pmode = self
                .inode_mode_lockfree(&pin, p_ino_h)
                .ok_or(Errno::ENOENT)?;
            if !is_dir(pmode) {
                return Err(Errno::ENOTDIR);
            }
            let tmode = self
                .inode_mode_lockfree(&pin, target_inode)
                .ok_or(Errno::ENOENT)?;
            if is_dir(tmode) {
                return Err(Errno::EPERM);
            }
            if self
                .find_child_under_parent_lock(&pin, parent, name, name_hash, key_hash)
                .is_some()
            {
                return Err(Errno::EEXIST);
            }
            if self
                .backing
                .as_ref()
                .is_some_and(|b| !b.allows_hard_links())
            {
                return Err(Errno::EPERM);
            }
            if !self.try_pin_inode(&pin, target_inode) {
                return Err(Errno::ENOENT);
            }
            p_ino_h
        };

        let child_h = match self.insert_new_dentry_locked(
            thread,
            &mut parent_guard,
            name,
            target_inode,
            self.default_evictable,
            pin_result,
        ) {
            Ok(h) => h,
            Err(e) => {
                drop(parent_guard);
                self.unpin_inode(thread, target_inode);
                return Err(e);
            }
        };

        let now = host().realtime_nanos();
        let target_meta = self.update_inode_meta(target_inode, |m| {
            m.nlink = m.nlink.saturating_add(1);
            m.ctime_ns = now;
            *m
        });
        if let Some(word) = self.inode_pin.get_guarded(&self.inodes, target_inode) {
            word.fetch_and(!INODE_FLAG_EVICTABLE, Ordering::AcqRel);
        }
        let parent_ino = self
            .update_inode_meta(parent_inode, |m| {
                m.mtime_ns = now;
                m.ctime_ns = now;
                m.ino
            })
            .unwrap_or(0);
        if let (Some(backing), Ok(tm)) = (&self.backing, target_meta) {
            backing.on_entry_created(
                parent_ino,
                name,
                tm.ino,
                target_inode,
                tm.mode,
                tm.backend_id,
            );
        }

        Ok(child_h)
    }

    fn insert_new_dentry_locked(
        &self,
        thread: &RegisteredThread,
        parent_guard: &mut RowWriteGuard<'_, Dentry>,
        name: &[u8],
        inode_h: Handle<Inode>,
        evictable: bool,
        start_pinned: bool,
    ) -> Result<Handle<Dentry>, Errno> {
        let parent = parent_guard.handle();
        let name_h = self.strings.alloc(thread, name)?;
        let name_hash = hash_name(name);
        let key_hash = hash_parent_name(parent, name_hash);

        let mut draft = match self.dentries.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                self.strings.free(thread, name_h);
                return Err(host_to_errno(e));
            }
        };
        self.dentry_cold.init(&draft, |c| {
            c.parent.store(parent, Ordering::Relaxed);
            c.inode.store(inode_h, Ordering::Relaxed);
            c.name.store(name_h, Ordering::Relaxed);
            c.name_hash.store(name_hash, Ordering::Relaxed);
        });
        let mut pin_bits = DENTRY_FLAG_CACHED | DENTRY_FLAG_LRU_REF;
        if evictable {
            pin_bits |= DENTRY_FLAG_EVICTABLE;
        }
        if start_pinned {
            pin_bits |= 1;
        }
        self.dentry_pin
            .init(&draft, |p| p.store(pin_bits, Ordering::Relaxed));
        self.dir_state.init(
            &mut draft,
            DentryDirState {
                children: ListHead::empty(),
                mount_refcount: 0,
                flags: 0,
            },
        );
        self.sibling_links.init(&mut draft, ListLinks::unlinked());
        let child_h = draft.publish();

        // Bracket directory mutation with parent's SeqLock.
        let p_seq = self
            .dentry_seq
            .get_guarded(&self.dentries, parent)
            .expect("locked parent must exist");
        {
            let _seq_guard = p_seq.write_begin();
            let mut list = parent_guard.read(&self.dir_state).children;
            list.push_back_container(
                parent_guard,
                &self.parent_owner,
                &self.dentries,
                &self.sibling_links,
                child_h,
            );
            parent_guard.write(&self.dir_state).children = list;
            self.child_hash
                .insert(&self.dentries, &self.hash_next, key_hash, child_h);
        }

        Ok(child_h)
    }

    /// Remove a non-directory entry `(parent, name)` (`unlink`).
    pub fn unlink(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
    ) -> Result<(), Errno> {
        self.remove_entry(thread, parent, name, false)
    }

    /// Remove an empty directory `(parent, name)` (`rmdir`).
    ///
    /// Acquires `DentryRow(parent)` then `DentryRow(child)` via parent-before-child
    /// tree ordering (`try_write_child_checked`), checks emptiness and mountpoint status,
    /// and sets `DIR_STATE_DEAD` so a racing `create` can never leave a child in a dead
    /// directory (Hazard O:D2.4).
    pub fn rmdir(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
    ) -> Result<(), Errno> {
        self.remove_entry(thread, parent, name, true)
    }

    fn remove_entry(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
        expect_dir: bool,
    ) -> Result<(), Errno> {
        validate_component_name(name)?;
        if name == b"." {
            return Err(if expect_dir {
                Errno::EINVAL
            } else {
                Errno::EISDIR
            });
        }
        if name == b".." {
            return Err(if expect_dir {
                Errno::ENOTEMPTY
            } else {
                Errno::EISDIR
            });
        }
        let name_hash = hash_name(name);
        let key_hash = hash_parent_name(parent, name_hash);

        // Keep materialized backing target pinned across the locked mutation so a
        // concurrent eviction pass cannot evict it between materialization and lock
        // acquisition; release the pin strictly AFTER all DentryRow locks drop.
        struct DentryPinGuard<'a> {
            fs: &'a Filesystem,
            thread: &'a RegisteredThread,
            dentry: Option<Handle<Dentry>>,
        }
        impl DentryPinGuard<'_> {
            fn clear(&mut self) {
                if let Some(d) = self.dentry.take() {
                    self.fs.unpin_dentry(self.thread, d);
                }
            }
        }
        impl Drop for DentryPinGuard<'_> {
            fn drop(&mut self) {
                self.clear();
            }
        }
        let mut _pinned_child = DentryPinGuard {
            fs: self,
            thread,
            dentry: None,
        };
        // Declared before the second `parent_guard` so early returns drop `parent_guard` first.
        let mut pending_remove = None;

        loop {
            // For read-through / overlay filesystems, ensure an uncached backing target is
            // materialized (and its base-child list prepared for `rmdir`) outside `DentryRow` lock.
            if self.supports_lookup_miss
                && let Ok(ch) = self.lookup_child_pinned(thread, parent, name)
            {
                _pinned_child.dentry = Some(ch);
                if expect_dir && let Some(backing) = &self.backing {
                    let ch_ino_h = {
                        let pin = thread.pin();
                        self.dentry_cold
                            .get(&pin, &self.dentries, ch)
                            .map(|c| c.inode.load(Ordering::Acquire))
                    };
                    if let Some(ih) = ch_ino_h
                        && let Ok(meta) = self.read_inode_meta(ih)
                        && is_dir(meta.mode)
                    {
                        backing.prepare_dir_emptiness(meta.ino)?;
                    }
                }
            }

            // For RPC-backed filesystems, validate local preconditions under a brief lock,
            // mark `(parent, name)` pending, release all locks and epoch pins, and invoke
            // `remove_entry_in_backing` before mutating local tables.
            if self.has_backing_mutations
                && let Some(backing) = &self.backing
            {
                let parent_ino = {
                    let mut parent_guard = self
                        .dentry_lock
                        .write(&self.dentries, parent)
                        .ok_or(Errno::ENOENT)?;
                    let dir_flags = parent_guard.read(&self.dir_state).flags;
                    if (dir_flags & DIR_STATE_DEAD) != 0 {
                        return Err(Errno::ENOENT);
                    }
                    if (dir_flags & DIR_STATE_PENDING_MASK) != 0
                        && self.pending_names.contains(parent, PENDING_SELF_NAME)
                    {
                        drop(parent_guard);
                        _pinned_child.clear();
                        self.pending_names.wait(parent, PENDING_SELF_NAME);
                        continue;
                    }
                    let (parent_inode, child_h) = {
                        let pin = thread.pin();
                        let p_ino = self
                            .dentry_cold
                            .get(&pin, &self.dentries, parent)
                            .ok_or(Errno::ENOENT)?
                            .inode
                            .load(Ordering::Acquire);
                        let pmode = self.inode_mode_lockfree(&pin, p_ino).ok_or(Errno::ENOENT)?;
                        if !is_dir(pmode) {
                            return Err(Errno::ENOTDIR);
                        }
                        let child = self
                            .find_child_under_parent_lock(&pin, parent, name, name_hash, key_hash)
                            .ok_or(Errno::ENOENT)?;
                        (p_ino, child)
                    };
                    if (dir_flags & DIR_STATE_PENDING_MASK) != 0
                        && self.pending_names.contains(parent, name)
                    {
                        drop(parent_guard);
                        _pinned_child.clear();
                        self.pending_names.wait(parent, name);
                        continue;
                    }
                    let mut child_guard = self
                        .dentry_lock
                        .try_write_child_checked(&self.dentries, &parent_guard, child_h)
                        .expect("parent-before-child lock order must hold")
                        .ok_or(Errno::ENOENT)?;
                    if child_guard.read(&self.dir_state).mount_refcount > 0 {
                        return Err(Errno::EBUSY);
                    }
                    let (child_inode, child_is_dir) = {
                        let pin = thread.pin();
                        let ino_h = self
                            .dentry_cold
                            .get(&pin, &self.dentries, child_h)
                            .ok_or(Errno::ENOENT)?
                            .inode
                            .load(Ordering::Acquire);
                        let mode = self.inode_mode_lockfree(&pin, ino_h).ok_or(Errno::ENOENT)?;
                        (ino_h, is_dir(mode))
                    };
                    if expect_dir {
                        if !child_is_dir {
                            return Err(Errno::ENOTDIR);
                        }
                        if (child_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0
                            && let Some(pending) = self.pending_names.first_for_dir(child_h)
                        {
                            drop(child_guard);
                            drop(parent_guard);
                            _pinned_child.clear();
                            self.pending_names.wait(child_h, &pending);
                            continue;
                        }
                        if !child_guard.read(&self.dir_state).children.is_empty() {
                            return Err(Errno::ENOTEMPTY);
                        }
                        if self.supports_lookup_miss {
                            let ch_ino = self.read_inode_meta(child_inode)?.ino;
                            if backing.dir_has_live_backing_children(ch_ino)? {
                                return Err(Errno::ENOTEMPTY);
                            }
                        }
                    } else if child_is_dir {
                        return Err(Errno::EISDIR);
                    }
                    let parent_ino = self.read_inode_meta(parent_inode)?.ino;
                    pending_remove = Some(PendingRemoveGuard::enter(
                        self,
                        &mut parent_guard,
                        name,
                        child_is_dir.then_some(&mut child_guard),
                    ));
                    drop(child_guard);
                    drop(parent_guard);
                    parent_ino
                };
                backing.remove_entry_in_backing(thread, parent_ino, name, expect_dir)?;
            }
            break;
        }

        let deferred_free = {
            let mut parent_guard = self
                .dentry_lock
                .write(&self.dentries, parent)
                .ok_or(Errno::ENOENT)?;
            if (parent_guard.read(&self.dir_state).flags & DIR_STATE_DEAD) != 0 {
                return Err(Errno::ENOENT);
            }

            let (parent_inode, child_h) = {
                let pin = thread.pin();
                let p_ino = self
                    .dentry_cold
                    .get(&pin, &self.dentries, parent)
                    .ok_or(Errno::ENOENT)?
                    .inode
                    .load(Ordering::Acquire);
                let pmode = self.inode_mode_lockfree(&pin, p_ino).ok_or(Errno::ENOENT)?;
                if !is_dir(pmode) {
                    return Err(Errno::ENOTDIR);
                }
                let child = self
                    .find_child_under_parent_lock(&pin, parent, name, name_hash, key_hash)
                    .ok_or(Errno::ENOENT)?;
                (p_ino, child)
            };

            let mut child_guard = self
                .dentry_lock
                .try_write_child_checked(&self.dentries, &parent_guard, child_h)
                .expect("parent-before-child lock order must hold")
                .ok_or(Errno::ENOENT)?;

            if child_guard.read(&self.dir_state).mount_refcount > 0 {
                return Err(Errno::EBUSY);
            }

            let (child_inode, child_name, child_is_dir) = {
                let pin = thread.pin();
                let cold = self
                    .dentry_cold
                    .get(&pin, &self.dentries, child_h)
                    .ok_or(Errno::ENOENT)?;
                let ino_h = cold.inode.load(Ordering::Acquire);
                let cname = cold.name.load(Ordering::Acquire);
                let mode = self.inode_mode_lockfree(&pin, ino_h).ok_or(Errno::ENOENT)?;
                (ino_h, cname, is_dir(mode))
            };

            if expect_dir {
                if !child_is_dir {
                    return Err(Errno::ENOTDIR);
                }
                if !child_guard.read(&self.dir_state).children.is_empty() {
                    return Err(Errno::ENOTEMPTY);
                }
                if self.supports_lookup_miss
                    && let Some(backing) = &self.backing
                {
                    let ch_ino = self.read_inode_meta(child_inode)?.ino;
                    if backing.dir_has_live_backing_children(ch_ino)? {
                        return Err(Errno::ENOTEMPTY);
                    }
                }
            } else if child_is_dir {
                return Err(Errno::EISDIR);
            }

            // Bracket structural removal with parent + child SeqLocks.
            let p_seq = self
                .dentry_seq
                .get_guarded(&self.dentries, parent)
                .expect("locked parent must exist");
            let c_seq = self
                .dentry_seq
                .get_guarded(&self.dentries, child_h)
                .expect("locked child must exist");
            let killed = {
                let _pg = p_seq.write_begin();
                let _cg = c_seq.write_begin();
                child_guard.write(&self.dir_state).flags |= DIR_STATE_DEAD;
                self.child_hash
                    .remove(&self.dentries, &self.hash_next, key_hash, child_h);
                let mut list = parent_guard.read(&self.dir_state).children;
                list.remove_container(
                    &mut parent_guard,
                    &self.parent_owner,
                    &self.dentries,
                    &self.sibling_links,
                    child_h,
                );
                parent_guard.write(&self.dir_state).children = list;
                self.mark_dentry_unlinked_or_kill(child_h)
            };

            let (parent_ino, child_ino) =
                self.account_removed_entry(parent_inode, child_inode, child_is_dir);
            if let Some(backing) = &self.backing {
                backing.on_entry_removed(parent_ino, name, child_ino, child_is_dir);
            }
            if let Some(guard) = pending_remove.take() {
                guard.finish(&mut parent_guard, &mut child_guard);
            }
            drop(child_guard);

            if killed {
                Some((child_h, child_name, child_inode))
            } else {
                None
            }
        };

        // Free dead dentry & name strictly outside all DentryRow locks.
        if let Some((child_h, child_name, child_inode)) = deferred_free {
            self.finish_free_dead_dentry(thread, child_h, child_name, child_inode);
        }
        Ok(())
    }

    /// Link counts and timestamps for one removed directory entry (one inode lock at a
    /// time, level 50). Returns the parent's and the child's inode numbers, 0 for one that is gone.
    fn account_removed_entry(
        &self,
        parent_inode: Handle<Inode>,
        child_inode: Handle<Inode>,
        child_is_dir: bool,
    ) -> (u64, u64) {
        let now = host().realtime_nanos();
        let (child_ino, remaining_nlink) = self
            .update_inode_meta(child_inode, |m| {
                if child_is_dir {
                    m.nlink = 0;
                } else {
                    m.nlink = m.nlink.saturating_sub(1);
                }
                m.ctime_ns = now;
                (m.ino, m.nlink)
            })
            .unwrap_or((0, 0));
        if !child_is_dir
            && remaining_nlink > 0
            && let Some(word) = self.inode_pin.get_guarded(&self.inodes, child_inode)
        {
            // Preserve updated link count on surviving hardlinked base inodes until last link drops.
            word.fetch_and(!INODE_FLAG_EVICTABLE, Ordering::AcqRel);
        }
        let parent_ino = self
            .update_inode_meta(parent_inode, |m| {
                if child_is_dir {
                    m.nlink = m.nlink.saturating_sub(1);
                }
                m.mtime_ns = now;
                m.ctime_ns = now;
                m.ino
            })
            .unwrap_or(0);
        (parent_ino, child_ino)
    }

    // -----------------------------------------------------------------------
    // Per-filesystem Rename (Hazard A:F4 / O:D2.4)
    // -----------------------------------------------------------------------

    /// Atomically rename `(old_dir, old_name)` to `(new_dir, new_name)` within this
    /// filesystem, guaranteeing zero directory cycles under arbitrary concurrent
    /// cross-directory renames (Hazard A:F4 / O:D2.4).
    pub fn rename(
        &self,
        thread: &RegisteredThread,
        old_dir: Handle<Dentry>,
        old_name: &[u8],
        new_dir: Handle<Dentry>,
        new_name: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        self.rename_with_slash(
            thread, old_dir, old_name, new_dir, new_name, flags, false, false,
        )
    }

    /// Rename entry with explicit trailing-slash indicators from path parsing
    /// (`old_trailing_slash` / `new_trailing_slash` require the source entry to be a directory).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rename_with_slash(
        &self,
        thread: &RegisteredThread,
        old_dir: Handle<Dentry>,
        old_name: &[u8],
        new_dir: Handle<Dentry>,
        new_name: &[u8],
        flags: u32,
        old_trailing_slash: bool,
        new_trailing_slash: bool,
    ) -> Result<(), Errno> {
        if (flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE)) != 0
            || flags == RENAME_NOREPLACE | RENAME_EXCHANGE
            || (flags & RENAME_EXCHANGE != 0 && self.supports_lookup_miss)
        {
            return Err(Errno::EINVAL);
        }
        validate_component_name(old_name)?;
        validate_component_name(new_name)?;
        let is_dot = |n: &[u8]| n == b"." || n == b"..";
        if is_dot(old_name) {
            return Err(Errno::EBUSY);
        }
        if is_dot(new_name) {
            return Err(if flags & RENAME_NOREPLACE != 0 {
                Errno::EEXIST
            } else {
                Errno::EBUSY
            });
        }

        let old_name_hash = hash_name(old_name);
        let new_name_hash = hash_name(new_name);
        let old_key_hash = hash_parent_name(old_dir, old_name_hash);
        let new_key_hash = hash_parent_name(new_dir, new_name_hash);

        // Keep materialized source & destination dentries pinned across `rename_inner`
        // so concurrent eviction cannot race with `FsRename` / `RENAME_NOREPLACE`; drop
        // these guards strictly AFTER `rename_inner` releases all locks.
        struct DentryPinGuard<'a> {
            fs: &'a Filesystem,
            thread: &'a RegisteredThread,
            dentry: Option<Handle<Dentry>>,
        }
        impl DentryPinGuard<'_> {
            fn clear(&mut self) {
                if let Some(d) = self.dentry.take() {
                    self.fs.unpin_dentry(self.thread, d);
                }
            }
        }
        impl Drop for DentryPinGuard<'_> {
            fn drop(&mut self) {
                self.clear();
            }
        }
        let mut _pinned_src = DentryPinGuard {
            fs: self,
            thread,
            dentry: None,
        };
        let mut _pinned_dst = DentryPinGuard {
            fs: self,
            thread,
            dentry: None,
        };
        let mut pending_rename = None;

        // Pre-allocate the replacement FrozenStr before calling backing or taking locks
        // so OOM never leaves partial mutations in the backing store or local cache.
        let new_frozen_name = self.strings.alloc(thread, new_name)?;

        loop {
            // For read-through / overlay filesystems, materialize uncached source and
            // destination entries (and prepare base-dir emptiness check for dest if dir)
            // strictly outside `FsRename` and `DentryRow` locks.
            if self.supports_lookup_miss {
                if let Ok(src_ch) = self.lookup_child_pinned(thread, old_dir, old_name) {
                    _pinned_src.dentry = Some(src_ch);
                }
                if let Ok(dst_ch) = self.lookup_child_pinned(thread, new_dir, new_name) {
                    _pinned_dst.dentry = Some(dst_ch);
                    if let Some(backing) = &self.backing {
                        let dst_ino_h = {
                            let pin = thread.pin();
                            self.dentry_cold
                                .get(&pin, &self.dentries, dst_ch)
                                .map(|c| c.inode.load(Ordering::Acquire))
                        };
                        if let Some(ih) = dst_ino_h
                            && let Ok(meta) = self.read_inode_meta(ih)
                            && is_dir(meta.mode)
                            && let Err(e) = backing.prepare_dir_emptiness(meta.ino)
                        {
                            self.strings.free(thread, new_frozen_name);
                            return Err(e);
                        }
                    }
                }
            }

            // For RPC-backed filesystems, validate all local preconditions under a brief locked
            // pre-check, mark both `(old_dir, old_name)` and `(new_dir, new_name)` pending,
            // release all locks and epoch pins, and invoke `rename_entry_in_backing` before
            // mutating the local dentry cache.
            if self.has_backing_mutations
                && let Some(backing) = &self.backing
            {
                match self.precheck_rename_for_backing(
                    thread,
                    old_dir,
                    old_name,
                    old_name_hash,
                    old_key_hash,
                    new_dir,
                    new_name,
                    new_name_hash,
                    new_key_hash,
                    flags,
                    old_trailing_slash,
                    new_trailing_slash,
                ) {
                    Ok(RenamePrecheck::Noop) => {
                        self.strings.free(thread, new_frozen_name);
                        return Ok(());
                    }
                    Ok(RenamePrecheck::Wait(wait_dir, wait_name)) => {
                        _pinned_src.clear();
                        _pinned_dst.clear();
                        self.pending_names.wait(wait_dir, &wait_name);
                        continue;
                    }
                    Ok(RenamePrecheck::Proceed(old_parent_ino, new_parent_ino, guard)) => {
                        pending_rename = Some(guard);
                        if let Err(e) = backing.rename_entry_in_backing(
                            thread,
                            old_parent_ino,
                            old_name,
                            new_parent_ino,
                            new_name,
                            flags,
                        ) {
                            self.strings.free(thread, new_frozen_name);
                            return Err(e);
                        }
                    }
                    Err(e) => {
                        self.strings.free(thread, new_frozen_name);
                        return Err(e);
                    }
                }
            }
            break;
        }

        let result = self.rename_inner(
            thread,
            old_dir,
            old_name,
            old_name_hash,
            old_key_hash,
            new_dir,
            new_name,
            new_name_hash,
            new_key_hash,
            new_frozen_name,
            flags,
            old_trailing_slash,
            new_trailing_slash,
            &mut pending_rename,
        );

        match result {
            Ok((old_name_to_free, replaced_dead)) => {
                if let Some(old_nh) = old_name_to_free {
                    self.strings.free(thread, old_nh);
                }
                if let Some((dst_h, dst_name, dst_inode)) = replaced_dead {
                    self.finish_free_dead_dentry(thread, dst_h, dst_name, dst_inode);
                }
                Ok(())
            }
            Err(e) => {
                self.strings.free(thread, new_frozen_name);
                Err(e)
            }
        }
    }

    /// Brief locked pre-check run before `rename_entry_in_backing` so local precondition
    /// errors (`ENOENT`, `ENOTDIR`, `EISDIR`, `EBUSY`, `EEXIST`, `ENOTEMPTY`, `EINVAL`)
    /// and POSIX self-rename / same-inode no-ops never mutate the backing store.
    ///
    /// All locks (`FsRename`, `DentryRow`, `InodeMeta`) and epoch pins are dropped before
    /// returning.
    #[allow(clippy::too_many_arguments)]
    fn precheck_rename_for_backing<'a>(
        &'a self,
        thread: &RegisteredThread,
        old_dir: Handle<Dentry>,
        old_name: &'a [u8],
        old_name_hash: u64,
        old_key_hash: u64,
        new_dir: Handle<Dentry>,
        new_name: &'a [u8],
        new_name_hash: u64,
        new_key_hash: u64,
        flags: u32,
        old_trailing_slash: bool,
        new_trailing_slash: bool,
    ) -> Result<RenamePrecheck<'a>, Errno> {
        let _rename_guard = self.rename_lock.write();
        let exchange = flags & RENAME_EXCHANGE != 0;

        if old_dir == new_dir {
            let mut dir_guard = self
                .dentry_lock
                .write(&self.dentries, old_dir)
                .ok_or(Errno::ENOENT)?;
            let dir_flags = dir_guard.read(&self.dir_state).flags;
            if (dir_flags & DIR_STATE_DEAD) != 0 {
                return Err(Errno::ENOENT);
            }
            if (dir_flags & DIR_STATE_PENDING_MASK) != 0
                && self.pending_names.contains(old_dir, PENDING_SELF_NAME)
            {
                return Ok(RenamePrecheck::Wait(old_dir, PENDING_SELF_NAME.into()));
            }
            let (dir_inode, src_h, dst_opt) = {
                let pin = thread.pin();
                let d_ino = self
                    .dentry_cold
                    .get(&pin, &self.dentries, old_dir)
                    .ok_or(Errno::ENOENT)?
                    .inode
                    .load(Ordering::Acquire);
                let dmode = self.inode_mode_lockfree(&pin, d_ino).ok_or(Errno::ENOENT)?;
                if !is_dir(dmode) {
                    return Err(Errno::ENOTDIR);
                }
                let src = self
                    .find_child_under_parent_lock(
                        &pin,
                        old_dir,
                        old_name,
                        old_name_hash,
                        old_key_hash,
                    )
                    .ok_or(Errno::ENOENT)?;
                let dst = self.find_child_under_parent_lock(
                    &pin,
                    new_dir,
                    new_name,
                    new_name_hash,
                    new_key_hash,
                );
                (d_ino, src, dst)
            };

            if (dir_flags & DIR_STATE_PENDING_MASK) != 0 {
                if self.pending_names.contains(old_dir, old_name) {
                    return Ok(RenamePrecheck::Wait(old_dir, old_name.into()));
                }
                if self.pending_names.contains(new_dir, new_name) {
                    return Ok(RenamePrecheck::Wait(new_dir, new_name.into()));
                }
            }

            if dst_opt.is_some() && (flags & RENAME_NOREPLACE) != 0 {
                return Err(Errno::EEXIST);
            }
            if dst_opt.is_none() && exchange {
                return Err(Errno::ENOENT);
            }
            if dst_opt == Some(src_h) {
                if old_trailing_slash || new_trailing_slash {
                    let pin = thread.pin();
                    let s_ino = self
                        .dentry_cold
                        .get(&pin, &self.dentries, src_h)
                        .ok_or(Errno::ENOENT)?
                        .inode
                        .load(Ordering::Acquire);
                    let smode = self.inode_mode_lockfree(&pin, s_ino).ok_or(Errno::ENOENT)?;
                    if !is_dir(smode) {
                        return Err(Errno::ENOTDIR);
                    }
                }
                return Ok(RenamePrecheck::Noop);
            }

            let (mut src_guard, mut dst_guard) = match dst_opt {
                None => (
                    self.dentry_lock
                        .try_write_child_checked(&self.dentries, &dir_guard, src_h)
                        .expect("tree child lock order")
                        .ok_or(Errno::ENOENT)?,
                    None,
                ),
                Some(dst_h) => {
                    if src_h.index < dst_h.index {
                        let sg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, src_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        let dg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, dst_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        (sg, Some(dg))
                    } else {
                        let dg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, dst_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        let sg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, src_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        (sg, Some(dg))
                    }
                }
            };

            let (src_is_dir, dst_is_dir) = match self.precheck_rename_entries_locked(
                thread,
                &src_guard,
                dst_guard.as_ref(),
                exchange,
                old_trailing_slash,
                new_trailing_slash,
            )? {
                RenameEntriesPrecheck::Noop => return Ok(RenamePrecheck::Noop),
                RenameEntriesPrecheck::Wait(dir, name) => {
                    return Ok(RenamePrecheck::Wait(dir, name));
                }
                RenameEntriesPrecheck::Proceed {
                    src_is_dir,
                    dst_is_dir,
                } => (src_is_dir, dst_is_dir),
            };
            let dir_ino = self.read_inode_meta(dir_inode)?.ino;
            let guard = PendingRenameGuard::enter_same_dir(
                self,
                &mut dir_guard,
                old_name,
                new_name,
                src_is_dir.then_some(&mut src_guard),
                dst_guard.as_mut().filter(|_| dst_is_dir),
            );
            drop((src_guard, dst_guard));
            return Ok(RenamePrecheck::Proceed(dir_ino, dir_ino, guard));
        }

        if old_dir.index == new_dir.index {
            return Err(Errno::ENOENT);
        }

        let old_anc_of_new = self.is_ancestor_under_rename_lock(thread, old_dir, new_dir);
        let new_anc_of_old = if old_anc_of_new {
            false
        } else {
            self.is_ancestor_under_rename_lock(thread, new_dir, old_dir)
        };

        let (mut old_guard, mut new_guard) = if old_anc_of_new {
            let og = self
                .dentry_lock
                .write(&self.dentries, old_dir)
                .ok_or(Errno::ENOENT)?;
            let ng = self
                .dentry_lock
                .try_write_child_checked(&self.dentries, &og, new_dir)
                .expect("ancestor-before-descendant lock order")
                .ok_or(Errno::ENOENT)?;
            (og, ng)
        } else if new_anc_of_old {
            let ng = self
                .dentry_lock
                .write(&self.dentries, new_dir)
                .ok_or(Errno::ENOENT)?;
            let og = self
                .dentry_lock
                .try_write_child_checked(&self.dentries, &ng, old_dir)
                .expect("ancestor-before-descendant lock order")
                .ok_or(Errno::ENOENT)?;
            (og, ng)
        } else {
            let (g_lo, g_hi) = self
                .dentry_lock
                .try_write_pair_checked(&self.dentries, old_dir, new_dir)
                .expect("unrelated pair under FsRename lock order")
                .ok_or(Errno::ENOENT)?;
            if old_dir.index < new_dir.index {
                (g_lo, g_hi)
            } else {
                (g_hi, g_lo)
            }
        };

        let old_flags = old_guard.read(&self.dir_state).flags;
        let new_flags = new_guard.read(&self.dir_state).flags;
        if (old_flags & DIR_STATE_DEAD) != 0 || (new_flags & DIR_STATE_DEAD) != 0 {
            return Err(Errno::ENOENT);
        }
        if (old_flags & DIR_STATE_PENDING_MASK) != 0
            && self.pending_names.contains(old_dir, PENDING_SELF_NAME)
        {
            return Ok(RenamePrecheck::Wait(old_dir, PENDING_SELF_NAME.into()));
        }
        if (new_flags & DIR_STATE_PENDING_MASK) != 0
            && self.pending_names.contains(new_dir, PENDING_SELF_NAME)
        {
            return Ok(RenamePrecheck::Wait(new_dir, PENDING_SELF_NAME.into()));
        }

        let (old_dir_inode, new_dir_inode, src_h, dst_opt) = {
            let pin = thread.pin();
            let o_ino = self
                .dentry_cold
                .get(&pin, &self.dentries, old_dir)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            let n_ino = self
                .dentry_cold
                .get(&pin, &self.dentries, new_dir)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            let omode = self.inode_mode_lockfree(&pin, o_ino).ok_or(Errno::ENOENT)?;
            let nmode = self.inode_mode_lockfree(&pin, n_ino).ok_or(Errno::ENOENT)?;
            if !is_dir(omode) || !is_dir(nmode) {
                return Err(Errno::ENOTDIR);
            }
            let src = self
                .find_child_under_parent_lock(&pin, old_dir, old_name, old_name_hash, old_key_hash)
                .ok_or(Errno::ENOENT)?;
            let dst = self.find_child_under_parent_lock(
                &pin,
                new_dir,
                new_name,
                new_name_hash,
                new_key_hash,
            );
            (o_ino, n_ino, src, dst)
        };

        if (old_flags & DIR_STATE_PENDING_MASK) != 0
            && self.pending_names.contains(old_dir, old_name)
        {
            return Ok(RenamePrecheck::Wait(old_dir, old_name.into()));
        }
        if (new_flags & DIR_STATE_PENDING_MASK) != 0
            && self.pending_names.contains(new_dir, new_name)
        {
            return Ok(RenamePrecheck::Wait(new_dir, new_name.into()));
        }

        if dst_opt.is_some() && (flags & RENAME_NOREPLACE) != 0 {
            return Err(Errno::EEXIST);
        }
        if dst_opt.is_none() && exchange {
            return Err(Errno::ENOENT);
        }
        if src_h == new_dir || self.is_ancestor_under_rename_lock(thread, src_h, new_dir) {
            return Err(Errno::EINVAL);
        }
        if let Some(dst_h) = dst_opt
            && (dst_h == old_dir || self.is_ancestor_under_rename_lock(thread, dst_h, old_dir))
        {
            return Err(if exchange {
                Errno::EINVAL
            } else {
                Errno::ENOTEMPTY
            });
        }

        let mut src_guard = self
            .dentry_lock
            .try_write_child_checked(&self.dentries, &old_guard, src_h)
            .expect("tree child lock order for src")
            .ok_or(Errno::ENOENT)?;
        let mut dst_guard = match dst_opt {
            Some(dst_h) => Some(
                self.dentry_lock
                    .try_write_child_checked(&self.dentries, &new_guard, dst_h)
                    .expect("tree child lock order for dst")
                    .ok_or(Errno::ENOENT)?,
            ),
            None => None,
        };

        let (src_is_dir, dst_is_dir) = match self.precheck_rename_entries_locked(
            thread,
            &src_guard,
            dst_guard.as_ref(),
            exchange,
            old_trailing_slash,
            new_trailing_slash,
        )? {
            RenameEntriesPrecheck::Noop => return Ok(RenamePrecheck::Noop),
            RenameEntriesPrecheck::Wait(dir, name) => return Ok(RenamePrecheck::Wait(dir, name)),
            RenameEntriesPrecheck::Proceed {
                src_is_dir,
                dst_is_dir,
            } => (src_is_dir, dst_is_dir),
        };

        let old_dir_ino = self.read_inode_meta(old_dir_inode)?.ino;
        let new_dir_ino = self.read_inode_meta(new_dir_inode)?.ino;
        let guard = PendingRenameGuard::enter_two_dirs(
            self,
            &mut old_guard,
            old_name,
            &mut new_guard,
            new_name,
            src_is_dir.then_some(&mut src_guard),
            dst_guard.as_mut().filter(|_| dst_is_dir),
        );
        drop((src_guard, dst_guard));
        Ok(RenamePrecheck::Proceed(old_dir_ino, new_dir_ino, guard))
    }

    /// Validate locked `src` and optional `dst` dentries for [`Self::precheck_rename_for_backing`].
    fn precheck_rename_entries_locked(
        &self,
        thread: &RegisteredThread,
        src_guard: &RowWriteGuard<'_, Dentry>,
        dst_guard_opt: Option<&RowWriteGuard<'_, Dentry>>,
        exchange: bool,
        old_trailing_slash: bool,
        new_trailing_slash: bool,
    ) -> Result<RenameEntriesPrecheck, Errno> {
        let src_h = src_guard.handle();
        if src_guard.read(&self.dir_state).mount_refcount > 0 {
            return Err(Errno::EBUSY);
        }
        let (src_inode, src_is_dir) = {
            let pin = thread.pin();
            let ino = self
                .dentry_cold
                .get(&pin, &self.dentries, src_h)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            let mode = self.inode_mode_lockfree(&pin, ino).ok_or(Errno::ENOENT)?;
            (ino, is_dir(mode))
        };

        if exchange {
            let dst_guard = dst_guard_opt.ok_or(Errno::ENOENT)?;
            if dst_guard.read(&self.dir_state).mount_refcount > 0 {
                return Err(Errno::EBUSY);
            }
            let (dst_inode, dst_is_dir) = {
                let pin = thread.pin();
                let ino = self
                    .dentry_cold
                    .get(&pin, &self.dentries, dst_guard.handle())
                    .ok_or(Errno::ENOENT)?
                    .inode
                    .load(Ordering::Acquire);
                let mode = self.inode_mode_lockfree(&pin, ino).ok_or(Errno::ENOENT)?;
                (ino, is_dir(mode))
            };
            if (old_trailing_slash && !src_is_dir) || (new_trailing_slash && !dst_is_dir) {
                return Err(Errno::ENOTDIR);
            }
            if src_inode == dst_inode {
                return Ok(RenameEntriesPrecheck::Noop);
            }
            if src_is_dir
                && (src_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0
                && let Some(name) = self.pending_names.first_for_dir(src_h)
            {
                return Ok(RenameEntriesPrecheck::Wait(src_h, name));
            }
            let dst_h = dst_guard.handle();
            if dst_is_dir
                && (dst_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0
                && let Some(name) = self.pending_names.first_for_dir(dst_h)
            {
                return Ok(RenameEntriesPrecheck::Wait(dst_h, name));
            }
            return Ok(RenameEntriesPrecheck::Proceed {
                src_is_dir,
                dst_is_dir,
            });
        }

        if (old_trailing_slash || new_trailing_slash) && !src_is_dir {
            return Err(Errno::ENOTDIR);
        }
        let mut dst_is_dir = false;
        if let Some(dst_guard) = dst_guard_opt {
            if dst_guard.read(&self.dir_state).mount_refcount > 0 {
                return Err(Errno::EBUSY);
            }
            let dst_h = dst_guard.handle();
            let (dst_inode, is_d) = {
                let pin = thread.pin();
                let ino = self
                    .dentry_cold
                    .get(&pin, &self.dentries, dst_h)
                    .ok_or(Errno::ENOENT)?
                    .inode
                    .load(Ordering::Acquire);
                let mode = self.inode_mode_lockfree(&pin, ino).ok_or(Errno::ENOENT)?;
                (ino, is_dir(mode))
            };
            dst_is_dir = is_d;
            if src_inode == dst_inode {
                return Ok(RenameEntriesPrecheck::Noop);
            }
            if src_is_dir && !dst_is_dir {
                return Err(Errno::ENOTDIR);
            }
            if !src_is_dir && dst_is_dir {
                return Err(Errno::EISDIR);
            }
            if dst_is_dir
                && (dst_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0
                && let Some(name) = self.pending_names.first_for_dir(dst_h)
            {
                return Ok(RenameEntriesPrecheck::Wait(dst_h, name));
            }
            if dst_is_dir && !dst_guard.read(&self.dir_state).children.is_empty() {
                return Err(Errno::ENOTEMPTY);
            }
            if dst_is_dir
                && self.supports_lookup_miss
                && let Some(backing) = &self.backing
            {
                let d_ino = self.read_inode_meta(dst_inode)?.ino;
                if backing.dir_has_live_backing_children(d_ino)? {
                    return Err(Errno::ENOTEMPTY);
                }
            }
        }
        if src_is_dir
            && (src_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0
            && let Some(name) = self.pending_names.first_for_dir(src_h)
        {
            return Ok(RenameEntriesPrecheck::Wait(src_h, name));
        }
        Ok(RenameEntriesPrecheck::Proceed {
            src_is_dir,
            dst_is_dir,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn rename_inner(
        &self,
        thread: &RegisteredThread,
        old_dir: Handle<Dentry>,
        old_name: &[u8],
        old_name_hash: u64,
        old_key_hash: u64,
        new_dir: Handle<Dentry>,
        new_name: &[u8],
        new_name_hash: u64,
        new_key_hash: u64,
        new_frozen_name: Handle<FrozenStr>,
        flags: u32,
        old_trailing_slash: bool,
        new_trailing_slash: bool,
        pending: &mut Option<PendingRenameGuard<'_>>,
    ) -> Result<RenameCleanup, Errno> {
        // Step 1: Acquire per-FS FsRename lock (level 10) to serialize cross-directory
        // ancestry checks and rename_seq updates.
        let _rename_guard = self.rename_lock.write();

        // Same-directory rename path.
        if old_dir == new_dir {
            let mut dir_guard = self
                .dentry_lock
                .write(&self.dentries, old_dir)
                .ok_or(Errno::ENOENT)?;
            if (dir_guard.read(&self.dir_state).flags & DIR_STATE_DEAD) != 0 {
                return Err(Errno::ENOENT);
            }
            let (dir_inode, src_h, dst_opt) = {
                let pin = thread.pin();
                let d_ino = self
                    .dentry_cold
                    .get(&pin, &self.dentries, old_dir)
                    .ok_or(Errno::ENOENT)?
                    .inode
                    .load(Ordering::Acquire);
                let dmode = self.inode_mode_lockfree(&pin, d_ino).ok_or(Errno::ENOENT)?;
                if !is_dir(dmode) {
                    return Err(Errno::ENOTDIR);
                }
                let src = self
                    .find_child_under_parent_lock(
                        &pin,
                        old_dir,
                        old_name,
                        old_name_hash,
                        old_key_hash,
                    )
                    .ok_or(Errno::ENOENT)?;
                let dst = self.find_child_under_parent_lock(
                    &pin,
                    new_dir,
                    new_name,
                    new_name_hash,
                    new_key_hash,
                );
                (d_ino, src, dst)
            };

            let exchange = flags & RENAME_EXCHANGE != 0;
            if dst_opt.is_some() && (flags & RENAME_NOREPLACE) != 0 {
                return Err(Errno::EEXIST);
            }
            if dst_opt.is_none() && exchange {
                return Err(Errno::ENOENT);
            }
            if dst_opt == Some(src_h) {
                if old_trailing_slash || new_trailing_slash {
                    let pin = thread.pin();
                    let s_ino = self
                        .dentry_cold
                        .get(&pin, &self.dentries, src_h)
                        .ok_or(Errno::ENOENT)?
                        .inode
                        .load(Ordering::Acquire);
                    let smode = self.inode_mode_lockfree(&pin, s_ino).ok_or(Errno::ENOENT)?;
                    if !is_dir(smode) {
                        return Err(Errno::ENOTDIR);
                    }
                }
                // POSIX: renaming a file to itself is a successful no-op.
                debug_assert!(pending.is_none());
                return Ok((Some(new_frozen_name), None));
            }

            // Lock src and optional dst via parent-before-child (ascending index if both).
            let (mut src_guard, mut dst_guard) = match dst_opt {
                None => (
                    self.dentry_lock
                        .try_write_child_checked(&self.dentries, &dir_guard, src_h)
                        .expect("tree child lock order")
                        .ok_or(Errno::ENOENT)?,
                    None,
                ),
                Some(dst_h) => {
                    if src_h.index < dst_h.index {
                        let sg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, src_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        let dg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, dst_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        (sg, Some(dg))
                    } else {
                        let dg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, dst_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        let sg = self
                            .dentry_lock
                            .try_write_child_checked(&self.dentries, &dir_guard, src_h)
                            .expect("tree child lock order")
                            .ok_or(Errno::ENOENT)?;
                        (sg, Some(dg))
                    }
                }
            };

            let res = if let (true, Some(dst_guard)) = (exchange, dst_guard.as_ref()) {
                self.commit_exchange_locked(
                    thread,
                    &mut dir_guard,
                    None,
                    dir_inode,
                    dir_inode,
                    &src_guard,
                    dst_guard,
                    old_key_hash,
                    new_key_hash,
                    new_frozen_name,
                    old_trailing_slash,
                    new_trailing_slash,
                )
            } else {
                self.commit_rename_locked(
                    thread,
                    &mut dir_guard,
                    None,
                    dir_inode,
                    dir_inode,
                    &src_guard,
                    dst_guard.as_mut(),
                    old_name,
                    new_name,
                    old_key_hash,
                    new_key_hash,
                    new_name_hash,
                    new_frozen_name,
                    old_trailing_slash,
                    new_trailing_slash,
                )
            };
            if res.is_ok()
                && let Some(p) = pending.take()
            {
                p.finish_same_dir(&mut dir_guard, &mut src_guard, dst_guard.as_mut());
            }
            drop((src_guard, dst_guard));
            return res;
        }

        // Distinct handles sharing the same table slot index means at least one
        // carries a stale generation (already freed/recycled). Reject cleanly
        // BEFORE attempting to acquire a pair of row locks on the same index.
        if old_dir.index == new_dir.index {
            return Err(Errno::ENOENT);
        }

        // Cross-directory rename: determine ancestry relationship under FsRename so
        // DentryRow locks ALWAYS obey parent-before-child globally!
        let old_anc_of_new = self.is_ancestor_under_rename_lock(thread, old_dir, new_dir);
        let new_anc_of_old = if old_anc_of_new {
            false
        } else {
            self.is_ancestor_under_rename_lock(thread, new_dir, old_dir)
        };

        let (mut old_guard, mut new_guard) = if old_anc_of_new {
            let og = self
                .dentry_lock
                .write(&self.dentries, old_dir)
                .ok_or(Errno::ENOENT)?;
            let ng = self
                .dentry_lock
                .try_write_child_checked(&self.dentries, &og, new_dir)
                .expect("ancestor-before-descendant lock order")
                .ok_or(Errno::ENOENT)?;
            (og, ng)
        } else if new_anc_of_old {
            let ng = self
                .dentry_lock
                .write(&self.dentries, new_dir)
                .ok_or(Errno::ENOENT)?;
            let og = self
                .dentry_lock
                .try_write_child_checked(&self.dentries, &ng, old_dir)
                .expect("ancestor-before-descendant lock order")
                .ok_or(Errno::ENOENT)?;
            (og, ng)
        } else {
            let (g_lo, g_hi) = self
                .dentry_lock
                .try_write_pair_checked(&self.dentries, old_dir, new_dir)
                .expect("unrelated pair under FsRename lock order")
                .ok_or(Errno::ENOENT)?;
            if old_dir.index < new_dir.index {
                (g_lo, g_hi)
            } else {
                (g_hi, g_lo)
            }
        };

        if (old_guard.read(&self.dir_state).flags & DIR_STATE_DEAD) != 0
            || (new_guard.read(&self.dir_state).flags & DIR_STATE_DEAD) != 0
        {
            return Err(Errno::ENOENT);
        }

        let (old_dir_inode, new_dir_inode, src_h, dst_opt) = {
            let pin = thread.pin();
            let o_ino = self
                .dentry_cold
                .get(&pin, &self.dentries, old_dir)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            let n_ino = self
                .dentry_cold
                .get(&pin, &self.dentries, new_dir)
                .ok_or(Errno::ENOENT)?
                .inode
                .load(Ordering::Acquire);
            let omode = self.inode_mode_lockfree(&pin, o_ino).ok_or(Errno::ENOENT)?;
            let nmode = self.inode_mode_lockfree(&pin, n_ino).ok_or(Errno::ENOENT)?;
            if !is_dir(omode) || !is_dir(nmode) {
                return Err(Errno::ENOTDIR);
            }
            let src = self
                .find_child_under_parent_lock(&pin, old_dir, old_name, old_name_hash, old_key_hash)
                .ok_or(Errno::ENOENT)?;
            let dst = self.find_child_under_parent_lock(
                &pin,
                new_dir,
                new_name,
                new_name_hash,
                new_key_hash,
            );
            (o_ino, n_ino, src, dst)
        };

        let exchange = flags & RENAME_EXCHANGE != 0;
        if dst_opt.is_some() && (flags & RENAME_NOREPLACE) != 0 {
            return Err(Errno::EEXIST);
        }
        if dst_opt.is_none() && exchange {
            return Err(Errno::ENOENT);
        }

        // CRITICAL CYCLE CHECK (Hazard A:F4 / O:D2.4):
        // Never allow moving `src` into itself or any of its descendants!
        if src_h == new_dir || self.is_ancestor_under_rename_lock(thread, src_h, new_dir) {
            return Err(Errno::EINVAL);
        }

        // CRITICAL ANCESTOR-OVERWRITE CHECK:
        // Never allow replacing an ancestor of `old_dir` (it is guaranteed non-empty,
        // and trying to lock `dst == old_dir` would self-deadlock!).
        if let Some(dst_h) = dst_opt
            && (dst_h == old_dir || self.is_ancestor_under_rename_lock(thread, dst_h, old_dir))
        {
            // An exchange would move `dst` into its own subtree instead.
            return Err(if exchange {
                Errno::EINVAL
            } else {
                Errno::ENOTEMPTY
            });
        }

        // Lock `src` under `old_guard`, and optional `dst` under `new_guard`.
        let mut src_guard = self
            .dentry_lock
            .try_write_child_checked(&self.dentries, &old_guard, src_h)
            .expect("tree child lock order for src")
            .ok_or(Errno::ENOENT)?;
        let mut dst_guard = match dst_opt {
            Some(dst_h) => Some(
                self.dentry_lock
                    .try_write_child_checked(&self.dentries, &new_guard, dst_h)
                    .expect("tree child lock order for dst")
                    .ok_or(Errno::ENOENT)?,
            ),
            None => None,
        };

        let res = if let (true, Some(dst_guard)) = (exchange, dst_guard.as_ref()) {
            self.commit_exchange_locked(
                thread,
                &mut old_guard,
                Some(&mut new_guard),
                old_dir_inode,
                new_dir_inode,
                &src_guard,
                dst_guard,
                old_key_hash,
                new_key_hash,
                new_frozen_name,
                old_trailing_slash,
                new_trailing_slash,
            )
        } else {
            self.commit_rename_locked(
                thread,
                &mut old_guard,
                Some(&mut new_guard),
                old_dir_inode,
                new_dir_inode,
                &src_guard,
                dst_guard.as_mut(),
                old_name,
                new_name,
                old_key_hash,
                new_key_hash,
                new_name_hash,
                new_frozen_name,
                old_trailing_slash,
                new_trailing_slash,
            )
        };
        if res.is_ok()
            && let Some(p) = pending.take()
        {
            p.finish_two_dirs(
                &mut old_guard,
                &mut new_guard,
                &mut src_guard,
                dst_guard.as_mut(),
            );
        }
        drop((src_guard, dst_guard));
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_rename_locked(
        &self,
        thread: &RegisteredThread,
        old_guard: &mut RowWriteGuard<'_, Dentry>,
        mut new_guard_opt: Option<&mut RowWriteGuard<'_, Dentry>>,
        old_dir_inode: Handle<Inode>,
        new_dir_inode: Handle<Inode>,
        src_guard: &RowWriteGuard<'_, Dentry>,
        dst_guard_opt: Option<&mut RowWriteGuard<'_, Dentry>>,
        old_name: &[u8],
        new_name: &[u8],
        old_key_hash: u64,
        new_key_hash: u64,
        new_name_hash: u64,
        new_frozen_name: Handle<FrozenStr>,
        old_trailing_slash: bool,
        new_trailing_slash: bool,
    ) -> Result<RenameCleanup, Errno> {
        let old_dir = old_guard.handle();
        let new_dir = new_guard_opt.as_ref().map_or(old_dir, |ng| ng.handle());
        let src_h = src_guard.handle();

        if src_guard.read(&self.dir_state).mount_refcount > 0 {
            return Err(Errno::EBUSY);
        }

        let (src_inode, src_old_name, src_is_dir) = {
            let pin = thread.pin();
            let cold = self
                .dentry_cold
                .get(&pin, &self.dentries, src_h)
                .ok_or(Errno::ENOENT)?;
            let ino = cold.inode.load(Ordering::Acquire);
            let old_nm = cold.name.load(Ordering::Acquire);
            let mode = self.inode_mode_lockfree(&pin, ino).ok_or(Errno::ENOENT)?;
            (ino, old_nm, is_dir(mode))
        };

        // POSIX: a trailing slash on either oldpath or newpath requires the source
        // entry to be a directory.
        if (old_trailing_slash || new_trailing_slash) && !src_is_dir {
            return Err(Errno::ENOTDIR);
        }

        // Validate optional destination replacement.
        let dst_info = if let Some(dst_guard) = dst_guard_opt.as_ref() {
            let dst_h = dst_guard.handle();
            if dst_guard.read(&self.dir_state).mount_refcount > 0 {
                return Err(Errno::EBUSY);
            }
            let (dst_inode, dst_name, dst_is_dir) = {
                let pin = thread.pin();
                let cold = self
                    .dentry_cold
                    .get(&pin, &self.dentries, dst_h)
                    .ok_or(Errno::ENOENT)?;
                let ino = cold.inode.load(Ordering::Acquire);
                let dnm = cold.name.load(Ordering::Acquire);
                let mode = self.inode_mode_lockfree(&pin, ino).ok_or(Errno::ENOENT)?;
                (ino, dnm, is_dir(mode))
            };
            if src_inode == dst_inode {
                // POSIX: renaming between two hard links to the same inode is a
                // no-op returning Ok(()) without unlinking either link or modifying nlink.
                return Ok((Some(new_frozen_name), None));
            }
            if src_is_dir && !dst_is_dir {
                return Err(Errno::ENOTDIR);
            }
            if !src_is_dir && dst_is_dir {
                return Err(Errno::EISDIR);
            }
            if dst_is_dir && !dst_guard.read(&self.dir_state).children.is_empty() {
                return Err(Errno::ENOTEMPTY);
            }
            if dst_is_dir
                && self.supports_lookup_miss
                && let Some(backing) = &self.backing
            {
                let d_ino = self.read_inode_meta(dst_inode)?.ino;
                if backing.dir_has_live_backing_children(d_ino)? {
                    return Err(Errno::ENOTEMPTY);
                }
            }
            Some((dst_h, dst_inode, dst_name, dst_is_dir))
        } else {
            None
        };

        // Bracket ALL visible parent/name/hash updates with `rename_seq` and affected dentry SeqLocks.
        let src_seq = self
            .dentry_seq
            .get_guarded(&self.dentries, src_h)
            .expect("locked src must exist");
        let old_seq = self
            .dentry_seq
            .get_guarded(&self.dentries, old_dir)
            .expect("locked old_dir must exist");
        let new_seq_opt = if new_dir != old_dir {
            Some(
                self.dentry_seq
                    .get_guarded(&self.dentries, new_dir)
                    .expect("locked new_dir must exist"),
            )
        } else {
            None
        };
        let dst_seq_opt = dst_info.map(|(dst_h, _, _, _)| {
            self.dentry_seq
                .get_guarded(&self.dentries, dst_h)
                .expect("locked dst must exist")
        });

        let mut replaced_dead = None;
        {
            let _rseq = self.rename_seq.write_begin();
            let _oseq = old_seq.write_begin();
            let _nseq = new_seq_opt.map(|s| s.write_begin());
            let _sseq = src_seq.write_begin();
            let _dseq = dst_seq_opt.map(|s| s.write_begin());

            // 1. Unlink replaced destination if present.
            if let (Some((dst_h, dst_inode, dst_name, _)), Some(dst_guard)) =
                (dst_info, dst_guard_opt)
            {
                dst_guard.write(&self.dir_state).flags |= DIR_STATE_DEAD;
                self.child_hash
                    .remove(&self.dentries, &self.hash_next, new_key_hash, dst_h);
                if let Some(ng) = new_guard_opt.as_deref_mut() {
                    let mut list = ng.read(&self.dir_state).children;
                    list.remove_container(
                        ng,
                        &self.parent_owner,
                        &self.dentries,
                        &self.sibling_links,
                        dst_h,
                    );
                    ng.write(&self.dir_state).children = list;
                } else {
                    let mut list = old_guard.read(&self.dir_state).children;
                    list.remove_container(
                        old_guard,
                        &self.parent_owner,
                        &self.dentries,
                        &self.sibling_links,
                        dst_h,
                    );
                    old_guard.write(&self.dir_state).children = list;
                }
                if self.mark_dentry_unlinked_or_kill(dst_h) {
                    replaced_dead = Some((dst_h, dst_name, dst_inode));
                }
            }

            // 2. Move src out of old bucket, update parent/children/name, insert into new bucket.
            //
            // RCU invariant (`ChainedHashTable` + `rename_seq` + `MAX_LOCKFREE_CHAIN_STEPS`):
            // Unlike an unlink, an in-place rename removes `src_h` from `old_key_hash` and
            // immediately re-inserts the SAME live handle into `new_key_hash` (overwriting
            // `hash_next[src_h]`) without waiting for a quiescence period so `src_h`'s handle,
            // pins, and open FDs remain intact. This is sound for concurrent lock-free readers
            // (`lookup_child_lockfree` and `find_child_under_parent_lock`) because:
            //   1. `Table<Dentry>` retains all slot/column memory for the entire `OnlinePin`
            //      epoch, so traversing an overwritten `hash_next` pointer is always memory-safe.
            //   2. This remove -> mutate -> insert sequence is strictly bracketed by
            //      `self.rename_seq.write_begin()` (`_rseq`), and every `child_hash.lookup`
            //      caller samples `rename_seq` before scanning, validates `rename_seq` on every
            //      live node AND after the scan, and caps iterations at `MAX_LOCKFREE_CHAIN_STEPS`.
            //   3. Because `src_h` is live, any reader deflected onto `new_key_hash`'s chain (or
            //      into a transient back-and-forth rename cycle) MUST visit a live node and
            //      immediately abort on `rename_seq` mismatch / step cap -> Retry, never
            //      returning a false `NotFound`, a wrong child, or looping forever.
            self.child_hash
                .remove(&self.dentries, &self.hash_next, old_key_hash, src_h);

            if let Some(ng) = new_guard_opt {
                let mut old_list = old_guard.read(&self.dir_state).children;
                old_list.remove_container(
                    old_guard,
                    &self.parent_owner,
                    &self.dentries,
                    &self.sibling_links,
                    src_h,
                );
                old_guard.write(&self.dir_state).children = old_list;

                let mut new_list = ng.read(&self.dir_state).children;
                new_list.push_back_container(
                    ng,
                    &self.parent_owner,
                    &self.dentries,
                    &self.sibling_links,
                    src_h,
                );
                ng.write(&self.dir_state).children = new_list;
            }

            let src_cold = self
                .dentry_cold
                .get_guarded(&self.dentries, src_h)
                .expect("locked src cold must exist");
            src_cold.parent.store(new_dir, Ordering::Relaxed);
            src_cold.name.store(new_frozen_name, Ordering::Relaxed);
            src_cold.name_hash.store(new_name_hash, Ordering::Relaxed);

            self.child_hash
                .insert(&self.dentries, &self.hash_next, new_key_hash, src_h);
            // A moved dentry in an overlay filesystem must not be evicted back to its old path.
            if self.supports_lookup_miss
                && let Some(word) = self.dentry_pin.get_guarded(&self.dentries, src_h)
            {
                word.fetch_and(!DENTRY_FLAG_EVICTABLE, Ordering::AcqRel);
            }
        }

        // Update inode nlink & timestamps (one inode lock at a time, level 50).
        let now = host().realtime_nanos();
        let replaced_ino = if let Some((_, dst_inode, _, dst_is_dir)) = dst_info {
            self.update_inode_meta(dst_inode, |m| {
                if dst_is_dir {
                    m.nlink = 0;
                } else {
                    m.nlink = m.nlink.saturating_sub(1);
                }
                m.ctime_ns = now;
                m.ino
            })
            .ok()
        } else {
            None
        };
        let moved_ino = self
            .update_inode_meta(src_inode, |m| {
                m.ctime_ns = now;
                m.ino
            })
            .unwrap_or(0);
        let (old_dir_ino, new_dir_ino) = if old_dir == new_dir {
            let replaced_dir = dst_info.is_some_and(|(_, _, _, d)| d);
            let dir_ino = self
                .update_inode_meta(old_dir_inode, |m| {
                    if replaced_dir {
                        m.nlink = m.nlink.saturating_sub(1);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                    m.ino
                })
                .unwrap_or(0);
            (dir_ino, dir_ino)
        } else {
            let replaced_dir = dst_info.is_some_and(|(_, _, _, d)| d);
            let od_ino = self
                .update_inode_meta(old_dir_inode, |m| {
                    if src_is_dir {
                        m.nlink = m.nlink.saturating_sub(1);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                    m.ino
                })
                .unwrap_or(0);
            let nd_ino = self
                .update_inode_meta(new_dir_inode, |m| {
                    if src_is_dir && !replaced_dir {
                        m.nlink = m.nlink.saturating_add(1);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                    m.ino
                })
                .unwrap_or(0);
            (od_ino, nd_ino)
        };

        if let Some(backing) = &self.backing {
            backing.on_entry_renamed(
                old_dir_ino,
                old_name,
                new_dir_ino,
                new_name,
                moved_ino,
                replaced_ino,
                src_is_dir,
            );
        }

        Ok((Some(src_old_name), replaced_dead))
    }

    /// `RENAME_EXCHANGE`: swap the locked `src` (under `old_guard`) and `dst` (under the new
    /// directory) in place, names included, so both dentries and their open files survive.
    #[allow(clippy::too_many_arguments)]
    fn commit_exchange_locked(
        &self,
        thread: &RegisteredThread,
        old_guard: &mut RowWriteGuard<'_, Dentry>,
        new_guard_opt: Option<&mut RowWriteGuard<'_, Dentry>>,
        old_dir_inode: Handle<Inode>,
        new_dir_inode: Handle<Inode>,
        src_guard: &RowWriteGuard<'_, Dentry>,
        dst_guard: &RowWriteGuard<'_, Dentry>,
        old_key_hash: u64,
        new_key_hash: u64,
        new_frozen_name: Handle<FrozenStr>,
        old_trailing_slash: bool,
        new_trailing_slash: bool,
    ) -> Result<RenameCleanup, Errno> {
        let old_dir = old_guard.handle();
        let new_dir = new_guard_opt.as_ref().map_or(old_dir, |ng| ng.handle());
        let (src_h, dst_h) = (src_guard.handle(), dst_guard.handle());
        if src_guard.read(&self.dir_state).mount_refcount > 0
            || dst_guard.read(&self.dir_state).mount_refcount > 0
        {
            return Err(Errno::EBUSY);
        }
        let entry = |h: Handle<Dentry>| {
            let pin = thread.pin();
            let cold = self
                .dentry_cold
                .get(&pin, &self.dentries, h)
                .ok_or(Errno::ENOENT)?;
            let ino = cold.inode.load(Ordering::Acquire);
            let mode = self.inode_mode_lockfree(&pin, ino).ok_or(Errno::ENOENT)?;
            Ok::<_, Errno>((
                ino,
                cold.name.load(Ordering::Acquire),
                cold.name_hash.load(Ordering::Acquire),
                is_dir(mode),
            ))
        };
        let (src_inode, src_name, src_hash, src_is_dir) = entry(src_h)?;
        let (dst_inode, dst_name, dst_hash, dst_is_dir) = entry(dst_h)?;
        if (old_trailing_slash && !src_is_dir) || (new_trailing_slash && !dst_is_dir) {
            return Err(Errno::ENOTDIR);
        }
        if src_inode == dst_inode {
            return Ok((Some(new_frozen_name), None));
        }

        let seq = |h: Handle<Dentry>| {
            self.dentry_seq
                .get_guarded(&self.dentries, h)
                .expect("locked dentry must exist")
        };
        let (src_seq, dst_seq, old_seq) = (seq(src_h), seq(dst_h), seq(old_dir));
        let new_seq_opt = (new_dir != old_dir).then(|| seq(new_dir));
        {
            let _rseq = self.rename_seq.write_begin();
            let _oseq = old_seq.write_begin();
            let _nseq = new_seq_opt.map(|s| s.write_begin());
            let _sseq = src_seq.write_begin();
            let _dseq = dst_seq.write_begin();

            self.child_hash
                .remove(&self.dentries, &self.hash_next, old_key_hash, src_h);
            self.child_hash
                .remove(&self.dentries, &self.hash_next, new_key_hash, dst_h);
            if let Some(ng) = new_guard_opt {
                let mut old_list = old_guard.read(&self.dir_state).children;
                let mut new_list = ng.read(&self.dir_state).children;
                let links = (&self.parent_owner, &self.dentries, &self.sibling_links);
                old_list.remove_container(old_guard, links.0, links.1, links.2, src_h);
                new_list.remove_container(ng, links.0, links.1, links.2, dst_h);
                old_list.push_back_container(old_guard, links.0, links.1, links.2, dst_h);
                new_list.push_back_container(ng, links.0, links.1, links.2, src_h);
                old_guard.write(&self.dir_state).children = old_list;
                ng.write(&self.dir_state).children = new_list;
            }
            for (h, parent, name, hash) in [
                (src_h, new_dir, dst_name, dst_hash),
                (dst_h, old_dir, src_name, src_hash),
            ] {
                let cold = self
                    .dentry_cold
                    .get_guarded(&self.dentries, h)
                    .expect("locked dentry cold must exist");
                cold.parent.store(parent, Ordering::Relaxed);
                cold.name.store(name, Ordering::Relaxed);
                cold.name_hash.store(hash, Ordering::Relaxed);
            }
            self.child_hash
                .insert(&self.dentries, &self.hash_next, new_key_hash, src_h);
            self.child_hash
                .insert(&self.dentries, &self.hash_next, old_key_hash, dst_h);
        }

        let now = host().realtime_nanos();
        for ino in [src_inode, dst_inode] {
            let _ = self.update_inode_meta(ino, |m| m.ctime_ns = now);
        }
        // A directory moving between parents takes its `..` link with it.
        let delta = i64::from(dst_is_dir) - i64::from(src_is_dir);
        let dirs = if old_dir == new_dir {
            vec![(old_dir_inode, 0)]
        } else {
            vec![(old_dir_inode, delta), (new_dir_inode, -delta)]
        };
        for (ino, d) in dirs {
            let _ = self.update_inode_meta(ino, |m| {
                m.nlink = m.nlink.saturating_add_signed(d as i32);
                m.mtime_ns = now;
                m.ctime_ns = now;
            });
        }
        Ok((Some(new_frozen_name), None))
    }

    /// Returns `true` if `ancestor` is a strict ancestor of `node` (called while holding
    /// `FsRename`, so parent pointers are immutable across the walk).
    fn is_ancestor_under_rename_lock(
        &self,
        thread: &RegisteredThread,
        ancestor: Handle<Dentry>,
        node: Handle<Dentry>,
    ) -> bool {
        let pin = thread.pin();
        let mut cur = node;
        let max_steps = self.dentries.stats().live_rows.saturating_add(16);
        for _ in 0..max_steps {
            let Some(cold) = self.dentry_cold.get(&pin, &self.dentries, cur) else {
                return false;
            };
            let parent = cold.parent.load(Ordering::Acquire);
            if !parent.is_valid() {
                return false;
            }
            if parent == ancestor {
                return true;
            }
            cur = parent;
        }
        false
    }

    /// Walk `..` from `dentry` all the way to `self.root_dentry`, returning the path of
    /// handles visited or `Err(())` if a cycle is detected (used by cycle-freedom verification
    /// and `getcwd`).
    pub fn walk_to_root(
        &self,
        thread: &RegisteredThread,
        start: Handle<Dentry>,
    ) -> Result<Vec<Handle<Dentry>>, Errno> {
        // Loop retrying on concurrent rename (lock-free validation via rename_seq).
        loop {
            let pin = thread.pin();
            let Some(r_stamp) = self.rename_seq.try_read_begin() else {
                core::hint::spin_loop();
                continue;
            };
            let mut chain = Vec::new();
            let mut cur = start;
            let limit = self.dentries.stats().live_rows.saturating_add(64);
            let mut raced = false;
            for _ in 0..limit {
                chain.push(cur);
                if cur == self.root_dentry {
                    if self.rename_seq.read_validate(r_stamp) {
                        return Ok(chain);
                    }
                    raced = true;
                    break;
                }
                let Some(cold) = self.dentry_cold.get(&pin, &self.dentries, cur) else {
                    if !self.rename_seq.read_validate(r_stamp) {
                        raced = true;
                        break;
                    }
                    return Err(Errno::ENOENT);
                };
                let parent = cold.parent.load(Ordering::Acquire);
                if !self.rename_seq.read_validate(r_stamp) {
                    raced = true;
                    break;
                }
                if !parent.is_valid() {
                    return Err(Errno::ENOENT);
                }
                cur = parent;
            }
            if raced {
                continue;
            }
            // Exceeded live_rows + 64 without hitting root or a rename race -> cycle!
            return Err(Errno::ELOOP);
        }
    }

    /// Lock-free upward walk collecting path component names from `start` up to
    /// (excluding) `self.root_dentry` (used by `/proc/mounts` and `/proc/<pid>/fd/<n>`).
    pub fn dentry_path_components(
        &self,
        thread: &RegisteredThread,
        start: Handle<Dentry>,
    ) -> Result<Vec<Vec<u8>>, Errno> {
        loop {
            let pin = thread.pin();
            let Some(r_stamp) = self.rename_seq.try_read_begin() else {
                core::hint::spin_loop();
                continue;
            };
            let mut comps = Vec::new();
            let mut cur = start;
            let limit = self.dentries.stats().live_rows.saturating_add(64);
            let mut raced = false;
            for _ in 0..limit {
                if cur == self.root_dentry {
                    if self.rename_seq.read_validate(r_stamp) {
                        return Ok(comps);
                    }
                    raced = true;
                    break;
                }
                let Some(cold) = self.dentry_cold.get(&pin, &self.dentries, cur) else {
                    if !self.rename_seq.read_validate(r_stamp) {
                        raced = true;
                        break;
                    }
                    return Err(Errno::ENOENT);
                };
                let name_h = cold.name.load(Ordering::Acquire);
                let parent = cold.parent.load(Ordering::Acquire);
                let name_opt = self.strings.read_to_vec(&pin, name_h);
                if !self.rename_seq.read_validate(r_stamp) {
                    raced = true;
                    break;
                }
                let Some(name) = name_opt else {
                    return Err(Errno::ENOENT);
                };
                comps.push(name);
                if !parent.is_valid() {
                    return Err(Errno::ENOENT);
                }
                cur = parent;
            }
            if raced {
                continue;
            }
            return Err(Errno::ELOOP);
        }
    }

    // -----------------------------------------------------------------------
    // Directory enumeration (`readdir`)
    // -----------------------------------------------------------------------

    /// Snapshot directory entries (`.` + `..` + children) under shared `DentryRow` read lock,
    /// then optionally merge read-through/dynamic entries via [`FsBacking::readdir_entries`]
    /// strictly with zero kernel locks held.
    pub fn readdir(
        &self,
        thread: &RegisteredThread,
        dir: Handle<Dentry>,
    ) -> Result<Vec<Dirent>, Errno> {
        let (self_ino, parent_ino, cached_children) = {
            let guard = self
                .dentry_lock
                .read(&self.dentries, dir)
                .ok_or(Errno::ENOENT)?;
            let pin = thread.pin();
            let cold = self
                .dentry_cold
                .get(&pin, &self.dentries, dir)
                .ok_or(Errno::ENOENT)?;
            let dir_inode = cold.inode.load(Ordering::Acquire);
            let dir_mode = self
                .inode_mode_lockfree(&pin, dir_inode)
                .ok_or(Errno::ENOENT)?;
            if !is_dir(dir_mode) {
                return Err(Errno::ENOTDIR);
            }
            let parent_h = cold.parent.load(Ordering::Acquire);
            let parent_inode = if parent_h.is_valid() {
                self.dentry_cold
                    .get(&pin, &self.dentries, parent_h)
                    .map_or(dir_inode, |c| c.inode.load(Ordering::Acquire))
            } else {
                dir_inode
            };

            let self_ino = self.read_inode_meta(dir_inode)?.ino;
            let parent_ino = self
                .read_inode_meta(parent_inode)
                .map_or(self_ino, |m| m.ino);

            let list = guard.read(&self.dir_state).children;
            let mut cached = Vec::with_capacity(list.len() as usize);
            let mut cur = list.head;
            while cur.is_valid() {
                let next = self
                    .sibling_links
                    .read(&guard, &self.parent_owner, &self.dentries, cur)
                    .next;
                if let Some(c_cold) = self.dentry_cold.get(&pin, &self.dentries, cur) {
                    let c_name_h = c_cold.name.load(Ordering::Acquire);
                    let c_ino_h = c_cold.inode.load(Ordering::Acquire);
                    if let (Some(name), Some(mode)) = (
                        self.strings.read_to_vec(&pin, c_name_h),
                        self.inode_mode_lockfree(&pin, c_ino_h),
                    ) {
                        let ino = self.read_inode_meta(c_ino_h).map_or(0, |m| m.ino);
                        cached.push(Dirent {
                            ino,
                            d_type: mode_to_dtype(mode),
                            name,
                        });
                    }
                }
                cur = next;
            }
            (self_ino, parent_ino, cached)
        };

        // Call backing merge hook strictly outside all DentryRow locks!
        let children = if let Some(backing) = &self.backing
            && let Some(merged) = backing.readdir_entries(thread, self_ino, &cached_children)?
        {
            merged
        } else {
            cached_children
        };

        let mut entries = Vec::with_capacity(children.len() + 2);
        entries.push(Dirent {
            ino: self_ino,
            d_type: mode_to_dtype(S_IFDIR),
            name: b".".to_vec(),
        });
        entries.push(Dirent {
            ino: parent_ino,
            d_type: mode_to_dtype(S_IFDIR),
            name: b"..".to_vec(),
        });
        entries.extend(children);
        Ok(entries)
    }

    // -----------------------------------------------------------------------
    // Clock-sweep Dentry Evictor & Memory Reclamation (Hazard O:D2.5 & A:F5.3)
    // -----------------------------------------------------------------------

    /// Run a lock-free candidate scan followed by row-locked re-verification and
    /// eviction of up to `max_evict` unpinned, evictable leaf dentries.
    ///
    /// Takes NO cache-wide LRU lock on hot paths (Hazard O:D2.5). Drops all locks
    /// before freeing rows via `Table::free`.
    pub fn evict_unpinned(&self, thread: &RegisteredThread, max_evict: usize) -> EvictionReport {
        let mut report = EvictionReport {
            bytes_before: self.table_bytes(),
            ..EvictionReport::default()
        };
        if max_evict == 0 {
            report.bytes_after = report.bytes_before;
            return report;
        }

        // Phase 1: Collect live dentry handles without holding any DentryRow locks.
        let mut live: Vec<Handle<Dentry>> = Vec::new();
        self.dentries.for_each_live(|h| live.push(h));
        if live.is_empty() {
            report.bytes_after = report.bytes_before;
            return report;
        }

        let n = live.len();
        let start = (self.evict_cursor.load(Ordering::Relaxed) as usize) % n;
        let mut candidates: Vec<(Handle<Dentry>, Handle<Dentry>)> = Vec::new();
        let mut scanned = 0usize;

        // Two clock sweeps: first sweep gives recently-referenced entries a second chance
        // by clearing `DENTRY_FLAG_LRU_REF`; second sweep collects remaining unpinned leaves.
        {
            let pin = thread.pin();
            for pass in 0..2 {
                for offset in 0..n {
                    if candidates.len() >= max_evict {
                        break;
                    }
                    scanned += 1;
                    let idx = (start + offset) % n;
                    let h = live[idx];
                    let Some(word) = self.dentry_pin.get(&pin, &self.dentries, h) else {
                        continue;
                    };
                    let w = word.load(Ordering::Acquire);
                    if (w & DENTRY_FLAG_EVICTABLE) == 0
                        || (w & DENTRY_FLAG_DEAD) != 0
                        || (w & DENTRY_FLAG_MOUNTPOINT) != 0
                        || (w & DENTRY_FLAG_PINNED_ROOT) != 0
                    {
                        continue;
                    }
                    if (w & DENTRY_PIN_MASK) != 0 {
                        if pass == 0 {
                            report.skipped_pinned += 1;
                        }
                        continue;
                    }
                    if pass == 0 && (w & DENTRY_FLAG_LRU_REF) != 0 {
                        word.fetch_and(!DENTRY_FLAG_LRU_REF, Ordering::AcqRel);
                        continue;
                    }
                    let Some(cold) = self.dentry_cold.get(&pin, &self.dentries, h) else {
                        continue;
                    };
                    let parent = cold.parent.load(Ordering::Acquire);
                    if !parent.is_valid() || parent == h {
                        continue;
                    }
                    if !candidates.iter().any(|&(_, c)| c == h) {
                        candidates.push((parent, h));
                    }
                }
                if candidates.len() >= max_evict {
                    break;
                }
            }
        }
        self.evict_cursor
            .store(((start + scanned) % n.max(1)) as u32, Ordering::Relaxed);

        // Phase 2: Acquire parent -> child DentryRow locks per candidate, re-verify
        // parent link BEFORE locking child (prevents AB-BA deadlock against concurrent
        // rename/rmdir), leaf emptiness, and atomic unpinned CAS before evicting.
        let mut to_free: Vec<(Handle<Dentry>, Handle<FrozenStr>, Handle<Inode>)> = Vec::new();
        for (parent, child) in candidates {
            if to_free.len() >= max_evict {
                break;
            }
            if child == parent {
                continue;
            }
            let evicted = {
                let Some(mut parent_guard) = self.dentry_lock.write(&self.dentries, parent) else {
                    continue;
                };
                if (parent_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0 {
                    continue;
                }
                // CRITICAL lock-order validation: while holding `parent_guard`, verify
                // `child` is STILL directly owned by `parent` BEFORE locking `child`.
                // Because moving/detaching `child` from `parent` requires `parent_guard`,
                // this guarantees `parent -> child` strictly obeys global parent-before-child
                // tree ordering and cannot AB-BA deadlock with concurrent `rename`/`rmdir`.
                if self.parent_owner.owner_of(&self.dentries, child) != Some(parent) {
                    continue;
                }
                let Some(mut child_guard) = self
                    .dentry_lock
                    .try_write_child_checked(&self.dentries, &parent_guard, child)
                    .ok()
                    .flatten()
                else {
                    continue;
                };

                // Re-verify child still belongs to `parent` (guards against racing rename).
                let Some(c_cold) = self.dentry_cold.get_guarded(&self.dentries, child) else {
                    continue;
                };
                if c_cold.parent.load(Ordering::Acquire) != parent {
                    continue;
                }
                if child_guard.read(&self.dir_state).mount_refcount > 0 {
                    continue;
                }
                if !child_guard.read(&self.dir_state).children.is_empty() {
                    report.skipped_non_leaf += 1;
                    continue;
                }
                if child_guard.read(&self.dir_state).flags != 0 {
                    continue;
                }

                // Atomic single-word CAS: pin_count == 0 && EVICTABLE && !MOUNTPOINT -> DEAD.
                if !self.try_kill_dentry_if_unpinned(child, true) {
                    report.skipped_pinned += 1;
                    continue;
                }

                let name_h = c_cold.name.load(Ordering::Acquire);
                let name_hash = c_cold.name_hash.load(Ordering::Acquire);
                let inode_h = c_cold.inode.load(Ordering::Acquire);
                let key_hash = hash_parent_name(parent, name_hash);

                let p_seq = self
                    .dentry_seq
                    .get_guarded(&self.dentries, parent)
                    .expect("locked parent must exist");
                let c_seq = self
                    .dentry_seq
                    .get_guarded(&self.dentries, child)
                    .expect("locked child must exist");
                {
                    let _pg = p_seq.write_begin();
                    let _cg = c_seq.write_begin();
                    child_guard.write(&self.dir_state).flags |= DIR_STATE_DEAD;
                    self.child_hash
                        .remove(&self.dentries, &self.hash_next, key_hash, child);
                    let mut list = parent_guard.read(&self.dir_state).children;
                    list.remove_container(
                        &mut parent_guard,
                        &self.parent_owner,
                        &self.dentries,
                        &self.sibling_links,
                        child,
                    );
                    parent_guard.write(&self.dir_state).children = list;
                }
                Some((child, name_h, inode_h))
            };

            if let Some(item) = evicted {
                to_free.push(item);
            }
        }

        // Phase 3: Free dead dentries, names, and unpinned cache inodes outside all locks.
        let inodes_before = self.inodes.stats().live_rows;
        for (child, name_h, inode_h) in to_free {
            self.finish_free_dead_dentry(thread, child, name_h, inode_h);
            report.evicted_dentries += 1;
        }
        let inodes_after = self.inodes.stats().live_rows;
        report.evicted_inodes = inodes_before.saturating_sub(inodes_after);
        report.bytes_after = self.table_bytes();
        report
    }

    /// Evict unpinned evictable dentries in bottom-up waves and reclaim empty chunks
    /// back to `Host` until within `self.budget()` (or no further unpinned evictable
    /// dentries remain).
    ///
    /// Caller must hold zero kernel locks (`&mut RegisteredThread` enforces no live
    /// lock-free borrows).
    pub fn evict_to_budget(&self, thread: &mut RegisteredThread) -> EvictionReport {
        let mut total = EvictionReport {
            bytes_before: self.table_bytes(),
            ..EvictionReport::default()
        };

        for _wave in 0..16 {
            if !self.is_over_budget() {
                break;
            }
            let budget = self.budget();
            let stats = self.memory_stats();
            let batch = match budget.max_dentries {
                Some(max_d) if stats.dentry_live_rows > max_d => {
                    (stats.dentry_live_rows - max_d).max(64)
                }
                _ => (stats.dentry_live_rows / 2).max(64),
            };
            let pass = self.evict_unpinned(thread, batch);
            total.evicted_dentries += pass.evicted_dentries;
            total.evicted_inodes += pass.evicted_inodes;
            total.skipped_pinned += pass.skipped_pinned;
            total.skipped_non_leaf += pass.skipped_non_leaf;

            self.reclaim_memory(thread);
            if pass.evicted_dentries == 0 {
                break;
            }
        }

        total.bytes_after = self.table_bytes();
        total
    }

    /// Drain ready limbo lists without flushing warm per-thread magazines.
    pub fn poll_reclaim(&self) {
        self.dentries.poll_reclaim();
        self.inodes.poll_reclaim();
        self.strings.poll_reclaim();
    }

    /// Flush per-thread magazines, advance quiescence, and release empty chunks back to
    /// `Host` (used by budget enforcement and snapshot safe points).
    pub fn reclaim_memory(&self, thread: &mut RegisteredThread) {
        self.dentries.flush_for_snapshot(thread);
        self.inodes.flush_for_snapshot(thread);
        self.strings.flush_for_snapshot(thread);
    }

    /// Return `tmpfs` quota limits `(max_bytes, max_inodes)` if this filesystem has a `TmpFs` backing.
    pub(crate) fn tmpfs_limits(&self) -> Option<(Option<u64>, Option<u64>)> {
        self.backing.as_ref().and_then(|b| b.tmpfs_limits())
    }

    /// Snapshot direct cached child dentries `(name, dentry, inode)` of `dir` for VFS snapshotting.
    /// Acquires `DentryRow` read lock briefly and drops it before returning.
    #[allow(clippy::type_complexity)]
    pub(crate) fn list_children_dentries(
        &self,
        thread: &RegisteredThread,
        dir: Handle<Dentry>,
    ) -> Result<Vec<(Vec<u8>, Handle<Dentry>, Handle<Inode>)>, Errno> {
        let guard = self
            .dentry_lock
            .read(&self.dentries, dir)
            .ok_or(Errno::ENOENT)?;
        let pin = thread.pin();
        let list = guard.read(&self.dir_state).children;
        let mut out = Vec::with_capacity(list.len() as usize);
        let mut cur = list.head;
        while cur.is_valid() {
            let next = self
                .sibling_links
                .read(&guard, &self.parent_owner, &self.dentries, cur)
                .next;
            if let Some(c_cold) = self.dentry_cold.get(&pin, &self.dentries, cur) {
                let c_name_h = c_cold.name.load(Ordering::Acquire);
                let c_ino_h = c_cold.inode.load(Ordering::Acquire);
                if let Some(name) = self.strings.read_to_vec(&pin, c_name_h) {
                    out.push((name, cur, c_ino_h));
                }
            }
            cur = next;
        }
        Ok(out)
    }
}
