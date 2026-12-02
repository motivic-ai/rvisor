//! Mount table (`Table<Mount>`), mount-crossing index, and sharded zero-contention
//! filesystem lookup mirrors.
//!
//! # Lock order & concurrency
//! - `mount()` and `umount()` ALWAYS acquire `DentryRow` (level 20) BEFORE
//!   `MountTable` (level 30), and update the mount hash table at `LockLevel::FileContent`
//!   (level 50) — strictly ascending with zero inversions.
//! - Each `Mount` row has a padded atomic pin word (`MOUNT_PIN_MASK` | `MOUNT_FLAG_DEAD` |
//!   `MOUNT_FLAG_ROOT`) so "pin unless dead" and "kill unless pinned" (`umount` `EBUSY`
//!   check) are each a single atomic CAS (Hazard O:D2.2).
//! - Mapping `fs_slot -> Arc<Filesystem>` uses 64 cache-line-padded `RwLock` read mirrors
//!   indexed by `RegisteredThread::slot_id() & 63`, giving zero cross-core cache-line
//!   contention on path walks while dropping `Arc<Filesystem>` immediately on `umount`.

use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, Inode, Mount};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    AtomicColumn, AtomicHandle, CachePadded, ChainedHashTable, FrozenColumn, GlobalLock, Handle,
    OnlinePin, RegisteredThread, SeqLock, Table, TableConfig, TableSet, define_plain,
};

use crate::abi::MountFlags;
use crate::fs::Filesystem;
use crate::name::host_to_errno;

const MOUNT_PIN_MASK: u32 = 0x3FFF_FFFF;
const MOUNT_FLAG_DEAD: u32 = 1 << 30;
const MOUNT_FLAG_ROOT: u32 = 1 << 31;

const FS_MIRROR_SHARDS: usize = 64;

/// Plain copyable reference to a `(Mount, Dentry, Inode)` triple (local to a sandbox).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct PathHandle {
    pub mount: Handle<Mount>,
    pub dentry: Handle<Dentry>,
    pub inode: Handle<Inode>,
}

/// Snapshot of a single live mount entry (used by `/proc/mounts` and `/proc/<pid>/mounts`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountInfo {
    pub mount: Handle<Mount>,
    /// The mount this one is attached under (`INVALID` for the root mount).
    pub parent: Handle<Mount>,
    /// `st_dev` of files on this mount.
    pub dev: u64,
    pub fs_type: &'static str,
    pub mountpoint: String,
    pub flags: MountFlags,
}

impl PathHandle {
    pub const INVALID: Self = Self {
        mount: Handle::INVALID,
        dentry: Handle::INVALID,
        inode: Handle::INVALID,
    };

    #[inline]
    pub const fn is_valid(self) -> bool {
        self.mount.is_valid() && self.dentry.is_valid()
    }
}

/// Pinned `(Mount, Dentry, Inode)` handle pair returned by path resolution.
///
/// Holds `+1` external pin on `mount` in `MountTable` and `+1` external pin on
/// `dentry` in `mount`'s [`Filesystem`]. Callers MUST release pins via
/// `Vfs::unpin_path` (or `MountTable::unpin_path`).
#[must_use = "PinnedPath holds live mount + dentry pins; release with unpin_path"]
#[derive(Debug, Eq, PartialEq)]
pub struct PinnedPath {
    pub mount: Handle<Mount>,
    pub dentry: Handle<Dentry>,
    pub inode: Handle<Inode>,
}

impl PinnedPath {
    #[inline]
    pub const fn as_handle(&self) -> PathHandle {
        PathHandle {
            mount: self.mount,
            dentry: self.dentry,
            inode: self.inode,
        }
    }
}

define_plain! {
    /// Immutable mount metadata stored in `FrozenColumn<Mount, MountMeta>`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct MountMeta {
        /// Parent mount (`Handle::INVALID` for the sandbox's root mount).
        pub parent_mount: Handle<Mount>,
        /// Mountpoint dentry in `parent_mount`'s filesystem (`Handle::INVALID` for root mount).
        pub mountpoint_dentry: Handle<Dentry>,
        /// Root dentry in THIS mount's filesystem.
        pub root_dentry: Handle<Dentry>,
        /// Slot index into `MountTable`'s sharded filesystem mirrors.
        pub fs_slot: u32,
        /// Mount option flags (`MS_RDONLY`, etc.).
        pub flags: u32,
    }
}

#[inline]
fn hash_mountpoint(parent_mount: Handle<Mount>, mountpoint_dentry: Handle<Dentry>) -> u64 {
    let mut h = parent_mount.to_u64().wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ mountpoint_dentry
            .to_u64()
            .wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

type FsMirrorShard = CachePadded<RwLock<Vec<Option<Arc<Filesystem>>>>>;

pub(crate) enum MountAttempt {
    Mounted(Handle<Mount>),
    PendingDir(Arc<Filesystem>),
}

/// Sandbox mount table backed by `Table<Mount>`, `LockLevel::MountTable`, and `mount_seq`.
pub struct MountTable {
    pub(crate) mounts: Table<Mount>,
    pub(crate) pin: AtomicColumn<Mount, CachePadded<AtomicU32>>,
    pub(crate) meta: FrozenColumn<Mount, MountMeta>,
    pub(crate) child_mounts: AtomicColumn<Mount, AtomicU32>,
    pub(crate) hash_next: AtomicColumn<Mount, AtomicHandle<Mount>>,
    /// Lock-free lookup of child mounts keyed by `(parent_mount, mountpoint_dentry)`.
    /// Sits at `LockLevel::FileContent` (50) > `LockLevel::MountTable` (30).
    pub(crate) mount_hash: ChainedHashTable<Mount>,
    pub(crate) lock: GlobalLock,
    pub(crate) mount_seq: SeqLock,

    /// Root mount handle (set once by [`Self::mount_root`]).
    root_mount: AtomicHandle<Mount>,

    /// Sharded zero-contention read mirrors of `fs_slot -> Arc<Filesystem>`.
    fs_mirrors: Box<[FsMirrorShard]>,
    /// Quiescence-gated `fs_slot` allocator preventing ABA reuse while online walkers
    /// may still hold an old `MountMeta::fs_slot`.
    fs_slot_alloc: Mutex<FsSlotAllocator>,
}

struct FsSlotAllocator {
    next_slot: u32,
    free_slots: Vec<u32>,
    /// `(retire_epoch, slot)` queue: a slot whose mirror entries were cleared on `umount`
    /// is moved to `free_slots` ONLY once `quiescence.safe_epoch() >= retire_epoch`.
    retired_slots: VecDeque<(u64, u32)>,
}

impl FsSlotAllocator {
    fn drain_ready(&mut self, safe_epoch: u64) {
        while let Some(&(retire_epoch, _)) = self.retired_slots.front() {
            if retire_epoch <= safe_epoch {
                let (_, slot) = self.retired_slots.pop_front().unwrap();
                self.free_slots.push(slot);
            } else {
                break;
            }
        }
    }
}

impl MountTable {
    /// Create a new [`MountTable`] inside the core [`TableSet`].
    pub fn new(table_set: &TableSet) -> Result<Self, HostError> {
        let mounts = table_set.create_table::<Mount>(TableConfig::small());
        let pin = mounts.add_atomic_column::<CachePadded<AtomicU32>>()?;
        let meta = mounts.add_frozen_column::<MountMeta>()?;
        let child_mounts = mounts.add_atomic_column::<AtomicU32>()?;
        let hash_next = mounts.add_atomic_column::<AtomicHandle<Mount>>()?;
        let mount_hash = ChainedHashTable::<Mount>::new(256, 16, LockLevel::FileContent)?;

        let mut mirrors = Vec::with_capacity(FS_MIRROR_SHARDS);
        for _ in 0..FS_MIRROR_SHARDS {
            mirrors.push(CachePadded::new(RwLock::new(Vec::new())));
        }

        Ok(Self {
            mounts,
            pin,
            meta,
            child_mounts,
            hash_next,
            mount_hash,
            lock: GlobalLock::new(LockLevel::MountTable),
            mount_seq: SeqLock::new(),
            root_mount: AtomicHandle::invalid(),
            fs_mirrors: mirrors.into_boxed_slice(),
            fs_slot_alloc: Mutex::new(FsSlotAllocator {
                next_slot: 0,
                free_slots: Vec::new(),
                retired_slots: VecDeque::new(),
            }),
        })
    }

    /// Return the root mount handle, if installed.
    #[inline]
    pub fn root_mount(&self) -> Handle<Mount> {
        self.root_mount.load(Ordering::Acquire)
    }

    /// Install the root filesystem mount. May be called once per [`MountTable`].
    pub fn mount_root(
        &self,
        thread: &RegisteredThread,
        fs: Arc<Filesystem>,
        flags: MountFlags,
    ) -> Result<Handle<Mount>, Errno> {
        let _guard = self.lock.write();
        if self.root_mount.load(Ordering::Acquire).is_valid() {
            return Err(Errno::EBUSY);
        }

        let root_dentry = fs.root_dentry();
        {
            let pin = thread.pin();
            if !fs.try_pin_dentry(&pin, root_dentry) {
                return Err(Errno::EINVAL);
            }
        }

        let fs_slot = self.install_fs_mirror(Arc::clone(&fs));
        let mut draft = match self.mounts.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                self.remove_fs_mirror(fs_slot);
                fs.unpin_dentry(thread, root_dentry);
                return Err(host_to_errno(e));
            }
        };
        self.pin
            .init(&draft, |p| p.store(MOUNT_FLAG_ROOT, Ordering::Relaxed));
        self.meta.init(
            &mut draft,
            MountMeta {
                parent_mount: Handle::INVALID,
                mountpoint_dentry: Handle::INVALID,
                root_dentry,
                fs_slot,
                flags: flags.bits(),
            },
        );
        self.child_mounts
            .init(&draft, |c| c.store(0, Ordering::Relaxed));
        let mount_h = draft.publish();

        {
            let _mseq = self.mount_seq.write_begin();
            self.root_mount.store(mount_h, Ordering::Release);
        }
        Ok(mount_h)
    }

    /// Mount `child_fs` onto directory `(parent_mount, mountpoint_dentry)`.
    ///
    /// Acquires `DentryRow(mountpoint_dentry)` (level 20) BEFORE `MountTable` (level 30).
    pub fn mount(
        &self,
        thread: &RegisteredThread,
        parent_mount: Handle<Mount>,
        mountpoint_dentry: Handle<Dentry>,
        child_fs: Arc<Filesystem>,
        flags: MountFlags,
    ) -> Result<Handle<Mount>, Errno> {
        loop {
            match self.try_mount_if_not_pending(
                thread,
                parent_mount,
                mountpoint_dentry,
                Arc::clone(&child_fs),
                flags,
            )? {
                MountAttempt::Mounted(m) => return Ok(m),
                MountAttempt::PendingDir(parent_fs) => {
                    parent_fs.wait_dir_self_pending(mountpoint_dentry);
                }
            }
        }
    }

    pub(crate) fn try_mount_if_not_pending(
        &self,
        thread: &RegisteredThread,
        parent_mount: Handle<Mount>,
        mountpoint_dentry: Handle<Dentry>,
        child_fs: Arc<Filesystem>,
        flags: MountFlags,
    ) -> Result<MountAttempt, Errno> {
        let parent_fs = self
            .get_fs_for_thread(thread, parent_mount)
            .ok_or(Errno::ENOENT)?;

        // Level 20: lock mountpoint dentry exclusively before level 30 MountTable.
        let mut mp_guard = parent_fs
            .dentry_lock
            .write(&parent_fs.dentries, mountpoint_dentry)
            .ok_or(Errno::ENOENT)?;
        if parent_fs.is_dir_self_pending(&mp_guard) {
            drop(mp_guard);
            return Ok(MountAttempt::PendingDir(parent_fs));
        }

        // Level 30: lock MountTable exclusively.
        let _mt_guard = self.lock.write();

        // Pin parent mount so it cannot be unmounted while this child mount exists.
        {
            let pin = thread.pin();
            if !self.try_pin_mount(&pin, parent_mount) {
                return Err(Errno::ENOENT);
            }
            if let Err(e) = parent_fs.attach_mountpoint(&pin, &mut mp_guard) {
                self.unpin_mount(parent_mount);
                return Err(e);
            }
        }

        let child_root = child_fs.root_dentry();
        {
            let pin = thread.pin();
            if !child_fs.try_pin_dentry(&pin, child_root) {
                parent_fs.detach_mountpoint_locked(&mut mp_guard);
                drop(_mt_guard);
                drop(mp_guard);
                parent_fs.unpin_dentry(thread, mountpoint_dentry);
                self.unpin_mount(parent_mount);
                return Err(Errno::EINVAL);
            }
        }

        let fs_slot = self.install_fs_mirror(Arc::clone(&child_fs));
        let mut draft = match self.mounts.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                self.remove_fs_mirror(fs_slot);
                parent_fs.detach_mountpoint_locked(&mut mp_guard);
                drop(_mt_guard);
                drop(mp_guard);
                child_fs.unpin_dentry(thread, child_root);
                parent_fs.unpin_dentry(thread, mountpoint_dentry);
                self.unpin_mount(parent_mount);
                return Err(host_to_errno(e));
            }
        };
        self.pin.init(&draft, |p| p.store(0, Ordering::Relaxed));
        self.meta.init(
            &mut draft,
            MountMeta {
                parent_mount,
                mountpoint_dentry,
                root_dentry: child_root,
                fs_slot,
                flags: flags.bits(),
            },
        );
        self.child_mounts
            .init(&draft, |c| c.store(0, Ordering::Relaxed));
        let child_mount = draft.publish();

        let key_hash = hash_mountpoint(parent_mount, mountpoint_dentry);
        {
            let _mseq = self.mount_seq.write_begin();
            if let Some(cm) = self.child_mounts.get_guarded(&self.mounts, parent_mount) {
                cm.fetch_add(1, Ordering::AcqRel);
            }
            self.mount_hash
                .insert(&self.mounts, &self.hash_next, key_hash, child_mount);
        }

        Ok(MountAttempt::Mounted(child_mount))
    }

    /// Unmount `mount`, rejecting with `EBUSY` if `mount` is the root mount, has
    /// active child mounts, or has active mount-level external pins (open files,
    /// `cwd`/`chroot`, or in-flight pinned walks referencing this specific `Mount`).
    ///
    /// Mounting the same `Arc<Filesystem>` at multiple mountpoints tracks pins
    /// independently per `Mount`, so unmounting an idle mountpoint succeeds even
    /// while another mount of the same filesystem remains busy.
    pub fn umount(&self, thread: &RegisteredThread, mount: Handle<Mount>) -> Result<(), Errno> {
        // Read immutable MountMeta before taking locks.
        let (meta, parent_fs, child_fs) = {
            let pin = thread.pin();
            let meta = *self
                .meta
                .get(&pin, &self.mounts, mount)
                .ok_or(Errno::EINVAL)?;
            if !meta.parent_mount.is_valid() {
                return Err(Errno::EBUSY); // cannot unmount root mount
            }
            let pfs = self
                .get_fs_for_thread(thread, meta.parent_mount)
                .ok_or(Errno::EINVAL)?;
            let cfs = self.get_fs_for_thread(thread, mount).ok_or(Errno::EINVAL)?;
            (meta, pfs, cfs)
        };

        // Level 20 -> Level 30 strict ascending acquisition.
        {
            let mut mp_guard = parent_fs
                .dentry_lock
                .write(&parent_fs.dentries, meta.mountpoint_dentry)
                .ok_or(Errno::EINVAL)?;
            let _mt_guard = self.lock.write();

            if !self.mounts.is_live(mount) {
                return Err(Errno::EINVAL);
            }
            if self
                .child_mounts
                .get_guarded(&self.mounts, mount)
                .is_some_and(|c| c.load(Ordering::Acquire) > 0)
            {
                return Err(Errno::EBUSY);
            }

            // Atomic single-word CAS: pin_count == 0 && !ROOT && !DEAD -> DEAD (Hazard O:D2.2).
            // Covers every mount-level active open FD, cwd/root FsContext, child mount, and
            // pinned path walk referencing `mount` without conflating multiple mounts of the
            // same underlying `Arc<Filesystem>`.
            if !self.try_kill_mount_if_unpinned(mount) {
                return Err(Errno::EBUSY);
            }

            let key_hash = hash_mountpoint(meta.parent_mount, meta.mountpoint_dentry);
            {
                let _mseq = self.mount_seq.write_begin();
                self.mount_hash
                    .remove(&self.mounts, &self.hash_next, key_hash, mount);
                if let Some(cm) = self
                    .child_mounts
                    .get_guarded(&self.mounts, meta.parent_mount)
                {
                    cm.fetch_sub(1, Ordering::AcqRel);
                }
                parent_fs.detach_mountpoint_locked(&mut mp_guard);
            }
        }

        // Release pins, table slot, and FS mirror references strictly outside all locks.
        parent_fs.unpin_dentry(thread, meta.mountpoint_dentry);
        self.unpin_mount(meta.parent_mount);
        child_fs.unpin_dentry(thread, meta.root_dentry);
        let _ = self.mounts.free(thread, mount);
        self.remove_fs_mirror(meta.fs_slot);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Pin / Unpin operations (Hazard O:D2.2)
    // -----------------------------------------------------------------------

    /// Atomically increment the pin count of `mount`, returning `false` if `mount`
    /// is stale or has `MOUNT_FLAG_DEAD` set.
    #[inline]
    pub fn try_pin_mount(&self, pin: &OnlinePin<'_>, mount: Handle<Mount>) -> bool {
        let Some(word) = self.pin.get(pin, &self.mounts, mount) else {
            return false;
        };
        let mut cur = word.load(Ordering::Acquire);
        loop {
            if (cur & MOUNT_FLAG_DEAD) != 0 {
                return false;
            }
            let count = cur & MOUNT_PIN_MASK;
            assert!(count < MOUNT_PIN_MASK, "mount pin count overflow");
            match word.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Decrement the pin count of `mount`.
    #[inline]
    pub fn unpin_mount(&self, mount: Handle<Mount>) {
        if let Some(word) = self.pin.get_guarded(&self.mounts, mount) {
            let prev = word.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(
                (prev & MOUNT_PIN_MASK) > 0,
                "unpin_mount underflow on {mount:?}"
            );
        }
    }

    /// Read current pin count on `mount` (for tests / diagnostics).
    pub fn mount_pin_count(&self, thread: &RegisteredThread, mount: Handle<Mount>) -> Option<u32> {
        let pin = thread.pin();
        self.pin
            .get(&pin, &self.mounts, mount)
            .map(|w| w.load(Ordering::Acquire) & MOUNT_PIN_MASK)
    }

    /// Pin both `mount` and `dentry` atomically, returning `None` if either is dead.
    pub fn pin_path(&self, thread: &RegisteredThread, path: PathHandle) -> Option<PinnedPath> {
        let fs = self.get_fs_for_thread(thread, path.mount)?;
        let pin = thread.pin();
        if !self.try_pin_mount(&pin, path.mount) {
            return None;
        }
        if !fs.try_pin_dentry(&pin, path.dentry) {
            self.unpin_mount(path.mount);
            return None;
        }
        let inode = fs
            .dentry_cold
            .get(&pin, &fs.dentries, path.dentry)
            .map_or(path.inode, |c| c.inode.load(Ordering::Acquire));
        Some(PinnedPath {
            mount: path.mount,
            dentry: path.dentry,
            inode,
        })
    }

    /// Release both dentry and mount pins held by `pinned`.
    pub fn unpin_path(&self, thread: &RegisteredThread, pinned: PinnedPath) {
        if let Some(fs) = self.get_fs_for_thread(thread, pinned.mount) {
            fs.unpin_dentry(thread, pinned.dentry);
        }
        self.unpin_mount(pinned.mount);
    }

    fn try_kill_mount_if_unpinned(&self, mount: Handle<Mount>) -> bool {
        let Some(word) = self.pin.get_guarded(&self.mounts, mount) else {
            return false;
        };
        let mut cur = word.load(Ordering::Acquire);
        loop {
            if (cur & MOUNT_PIN_MASK) != 0
                || (cur & MOUNT_FLAG_DEAD) != 0
                || (cur & MOUNT_FLAG_ROOT) != 0
            {
                return false;
            }
            let next = cur | MOUNT_FLAG_DEAD;
            match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    // -----------------------------------------------------------------------
    // Mount lookup & Filesystem access
    // -----------------------------------------------------------------------

    /// Read immutable [`MountMeta`] for `mount` lock-free under an [`OnlinePin`].
    #[inline]
    pub fn meta_lockfree(&self, pin: &OnlinePin<'_>, mount: Handle<Mount>) -> Option<MountMeta> {
        self.meta.get(pin, &self.mounts, mount).copied()
    }

    /// Lock-free lookup of the topmost child mount attached to `(parent_mount, mountpoint_dentry)`.
    #[inline]
    pub fn lookup_child_mount_lockfree(
        &self,
        pin: &OnlinePin<'_>,
        parent_mount: Handle<Mount>,
        mountpoint_dentry: Handle<Dentry>,
    ) -> Option<(Handle<Mount>, MountMeta)> {
        let key_hash = hash_mountpoint(parent_mount, mountpoint_dentry);
        let mut matched_meta = None;
        let found = self
            .mount_hash
            .lookup(pin, &self.mounts, &self.hash_next, key_hash, |slot| {
                let m = *self.meta.get_slot(slot);
                if m.parent_mount == parent_mount && m.mountpoint_dentry == mountpoint_dentry {
                    let pw = self.pin.get_slot(slot).load(Ordering::Acquire);
                    if (pw & MOUNT_FLAG_DEAD) == 0 {
                        matched_meta = Some(m);
                        return true;
                    }
                }
                false
            });
        match (found, matched_meta) {
            (Some(h), Some(m)) => Some((h, m)),
            _ => None,
        }
    }

    /// Look up the [`Filesystem`] for `mount` using the calling thread's dedicated
    /// cache-line-isolated mirror shard (zero cross-core read contention).
    #[inline]
    pub fn get_fs_for_thread(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
    ) -> Option<Arc<Filesystem>> {
        let fs_slot = {
            let pin = thread.pin();
            self.meta.get(&pin, &self.mounts, mount)?.fs_slot as usize
        };
        let shard = thread.slot_id() & (FS_MIRROR_SHARDS - 1);
        let guard = self.fs_mirrors[shard].read().unwrap();
        guard.get(fs_slot).and_then(Option::clone)
    }

    /// Look up the [`Filesystem`] by `fs_slot` directly (when caller already has `MountMeta`).
    #[inline]
    pub(crate) fn get_fs_by_slot(
        &self,
        thread: &RegisteredThread,
        fs_slot: u32,
    ) -> Option<Arc<Filesystem>> {
        let shard = thread.slot_id() & (FS_MIRROR_SHARDS - 1);
        let guard = self.fs_mirrors[shard].read().unwrap();
        guard.get(fs_slot as usize).and_then(Option::clone)
    }

    /// Advance quiescence and reclaim retired `Mount` rows and `fs_slot`s whose
    /// retirement epoch has passed.
    pub fn poll_reclaim(&self) {
        let safe_epoch = self.mounts.quiescence().try_advance();
        self.mounts.poll_reclaim();
        self.fs_slot_alloc.lock().unwrap().drain_ready(safe_epoch);
    }

    /// Reconstruct the absolute path of `(mount, dentry)` up to the sandbox's root mount
    /// using lock-free parent walks (used by `/proc/mounts` and `/proc/<pid>/fd/<n>`).
    pub fn resolve_dentry_path(
        &self,
        thread: &RegisteredThread,
        mut mount: Handle<Mount>,
        mut dentry: Handle<Dentry>,
    ) -> Option<String> {
        let mut segments: Vec<Vec<u8>> = Vec::new();
        for _ in 0..64 {
            let meta = {
                let pin = thread.pin();
                self.meta_lockfree(&pin, mount)?
            };
            let fs = self.get_fs_by_slot(thread, meta.fs_slot)?;
            let mut comps = fs.dentry_path_components(thread, dentry).ok()?;
            // `dentry_path_components` returns components from leaf up to FS root (excluding root).
            segments.append(&mut comps);
            if !meta.parent_mount.is_valid() {
                break;
            }
            mount = meta.parent_mount;
            dentry = meta.mountpoint_dentry;
        }
        if segments.is_empty() {
            return Some("/".to_owned());
        }
        let mut path = String::new();
        for seg in segments.into_iter().rev() {
            path.push('/');
            path.push_str(&String::from_utf8_lossy(&seg));
        }
        Some(path)
    }

    /// Snapshot all currently live mounts in deterministic mount-table order (for `/proc/mounts`).
    pub fn list_mounts(&self, thread: &RegisteredThread) -> Vec<MountInfo> {
        let mut raw: Vec<(Handle<Mount>, MountMeta)> = Vec::new();
        {
            let _mt_guard = self.lock.read();
            let pin = thread.pin();
            self.mounts.for_each_live(|h| {
                if let Some(pw) = self.pin.get(&pin, &self.mounts, h)
                    && (pw.load(Ordering::Acquire) & MOUNT_FLAG_DEAD) == 0
                    && let Some(m) = self.meta.get(&pin, &self.mounts, h).copied()
                {
                    raw.push((h, m));
                }
            });
        }
        raw.sort_by_key(|(h, m)| (m.parent_mount.is_valid(), h.index));

        let mut out = Vec::with_capacity(raw.len());
        for (h, m) in raw {
            let Some(fs) = self.get_fs_by_slot(thread, m.fs_slot) else {
                continue;
            };
            let mountpoint = if !m.parent_mount.is_valid() {
                "/".to_owned()
            } else {
                self.resolve_dentry_path(thread, m.parent_mount, m.mountpoint_dentry)
                    .unwrap_or_else(|| "/".to_owned())
            };
            out.push(MountInfo {
                mount: h,
                parent: m.parent_mount,
                dev: fs.id().raw(),
                fs_type: fs.fs_type(),
                mountpoint,
                flags: MountFlags(m.flags),
            });
        }
        out
    }

    fn install_fs_mirror(&self, fs: Arc<Filesystem>) -> u32 {
        let safe_epoch = self.mounts.quiescence().try_advance();
        let slot = {
            let mut alloc = self.fs_slot_alloc.lock().unwrap();
            alloc.drain_ready(safe_epoch);
            if let Some(reused) = alloc.free_slots.pop() {
                reused
            } else {
                let s = alloc.next_slot;
                alloc.next_slot += 1;
                s
            }
        };
        let idx = slot as usize;
        for mirror in self.fs_mirrors.iter() {
            let mut guard = mirror.write().unwrap();
            if idx >= guard.len() {
                guard.resize(idx + 1, None);
            }
            guard[idx] = Some(Arc::clone(&fs));
        }
        slot
    }

    fn remove_fs_mirror(&self, slot: u32) {
        let idx = slot as usize;
        for mirror in self.fs_mirrors.iter() {
            let mut guard = mirror.write().unwrap();
            if idx < guard.len() {
                guard[idx] = None;
            }
        }
        // Retire `slot` behind a quiescence epoch rather than recycling it immediately,
        // guaranteeing no online walker holding a stale `MountMeta::fs_slot` can ever
        // observe a recycled slot pointing to a different `Filesystem` (ABA protection).
        let quiescence = self.mounts.quiescence();
        let retire_epoch = quiescence.capture_retire_epoch();
        let safe_epoch = quiescence.safe_epoch();
        let mut alloc = self.fs_slot_alloc.lock().unwrap();
        alloc.drain_ready(safe_epoch);
        alloc.retired_slots.push_back((retire_epoch, slot));
    }
}
