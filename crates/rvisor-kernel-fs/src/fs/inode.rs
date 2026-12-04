use super::backing::MagicLink;
use super::budget::CreateInodeSpec;
use super::pending::PENDING_SELF_NAME;
use super::{
    DENTRY_FLAG_CACHED, DENTRY_FLAG_DEAD, DENTRY_FLAG_EVICTABLE, DENTRY_FLAG_LRU_REF,
    DENTRY_FLAG_MOUNTPOINT, DENTRY_FLAG_PARENT_PINNED, DENTRY_FLAG_PINNED_ROOT,
    DENTRY_FLAG_UNLINKED, DENTRY_PIN_MASK, DIR_STATE_DEAD, DIR_STATE_PENDING_MASK, Filesystem,
    INODE_FLAG_DEAD, INODE_FLAG_EVICTABLE, INODE_PIN_MASK, InodeMeta,
};
use crate::abi::{Stat, is_dir};
use crate::name::host_to_errno;
use crate::ops::FileKind;
use core::sync::atomic::Ordering;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, FileContent, FrozenStr, Inode};
use rvisor_kernel_table::{Handle, OnlinePin, RegisteredThread, RowWriteGuard};

impl Filesystem {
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
    pub(super) fn try_kill_dentry_if_unpinned(
        &self,
        dentry: Handle<Dentry>,
        require_evictable: bool,
    ) -> bool {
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
    pub(super) fn mark_dentry_unlinked_or_kill(&self, dentry: Handle<Dentry>) -> bool {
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

    pub(super) fn finish_free_dead_dentry(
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
    pub(super) fn discard_unpublished_inode(
        &self,
        thread: &RegisteredThread,
        inode: Handle<Inode>,
    ) {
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
}
