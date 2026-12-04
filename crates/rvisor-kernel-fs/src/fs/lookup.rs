use super::backing::{FsBacking, Revalidated};
use super::budget::{CreateInodeSpec, LockfreeChildLookup};
use super::pending::PENDING_SELF_NAME;
use super::{
    DENTRY_FLAG_DEAD, DENTRY_FLAG_UNLINKED, DIR_STATE_DEAD, DIR_STATE_PENDING_MASK, Filesystem,
    INODE_FLAG_EVICTABLE, MAX_LOCKFREE_CHAIN_STEPS,
};
use crate::abi::{Dirent, S_IFDIR, is_dir, mode_to_dtype, validate_component_name};
use crate::name::{hash_name, hash_parent_name};
use crate::ops::FileKind;
use core::sync::atomic::Ordering;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, Inode};
use rvisor_kernel_table::{Handle, OnlinePin, RegisteredThread, SeqStamp};

impl Filesystem {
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
    pub(super) fn find_child_under_parent_lock(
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
}
