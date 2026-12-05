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

mod backing;
mod budget;
mod evict;
mod inode;
mod lookup;
mod mutate;
mod pending;
mod rename;

use crate::abi::S_IFDIR;
use crate::lock::FileLockBackend;
use crate::name::{FrozenStrTable, hash_name};
use crate::ops::FileKind;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use pending::PendingNames;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent, FrozenStr, Inode};
use rvisor_kernel_core::{HostError, LockLevel, host};
use rvisor_kernel_table::{
    AtomicColumn, AtomicHandle, ChainedHashTable, ContainerGuardedColumn, GlobalLock,
    GuardedColumn, Handle, ListHead, ListLinks, LockColumn, OwnerColumn, QuiescenceDomain,
    RegisteredThread, SeqLock, Table, TableSet, define_atomic_row, define_plain,
};
use std::sync::{Arc, RwLock};

pub use backing::{
    BackingAttrs, BackingEntry, BackingMetaExtra, BackingSetattr, FsBacking, FsUsage, MagicLink,
    Revalidated,
};
pub use budget::{
    CreateInodeSpec, EvictionReport, FilesystemConfig, FsBudget, FsMemoryStats,
    LockfreeChildLookup, TableMemoryTracker,
};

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
    file_lock_backend: Option<Arc<dyn FileLockBackend>>,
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

        let file_lock_backend = backing.as_ref().and_then(|b| b.file_lock_backend());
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
            file_lock_backend,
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

    /// Optional per-filesystem advisory lock backend cached from [`FsBacking::file_lock_backend`].
    #[inline]
    pub fn file_lock_backend(&self) -> Option<&Arc<dyn FileLockBackend>> {
        self.file_lock_backend.as_ref()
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
