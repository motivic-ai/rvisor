use super::pending::{
    PENDING_SELF_NAME, PendingRenameGuard, RenameCleanup, RenameEntriesPrecheck, RenamePrecheck,
};
use super::{DENTRY_FLAG_EVICTABLE, DIR_STATE_DEAD, DIR_STATE_PENDING_MASK, Filesystem};
use crate::abi::{RENAME_EXCHANGE, RENAME_NOREPLACE, is_dir, validate_component_name};
use crate::name::{hash_name, hash_parent_name};
use core::sync::atomic::Ordering;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, FrozenStr, Inode};
use rvisor_kernel_table::{Handle, RegisteredThread, RowWriteGuard};

impl Filesystem {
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
}
