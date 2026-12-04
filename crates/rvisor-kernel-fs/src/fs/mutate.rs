use super::budget::CreateInodeSpec;
use super::pending::{PENDING_SELF_NAME, PendingNameGuard, PendingRemoveGuard};
use super::{
    DENTRY_FLAG_CACHED, DENTRY_FLAG_EVICTABLE, DENTRY_FLAG_LRU_REF, DIR_STATE_DEAD,
    DIR_STATE_PENDING_MASK, DentryDirState, Filesystem, INODE_FLAG_EVICTABLE,
};
use crate::abi::{is_dir, validate_component_name};
use crate::name::{hash_name, hash_parent_name, host_to_errno};
use core::sync::atomic::Ordering;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, Inode};
use rvisor_kernel_table::{Handle, ListHead, ListLinks, RegisteredThread, RowWriteGuard};

impl Filesystem {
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

    pub(super) fn insert_new_dentry_locked(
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
}
