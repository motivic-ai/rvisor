use super::{DIR_STATE_PENDING_UNIT, Filesystem};
use rvisor_kernel_core::kind::{Dentry, FrozenStr, Inode};
use rvisor_kernel_table::{Handle, RowWriteGuard};
use std::sync::{Condvar, Mutex};

// ---------------------------------------------------------------------------
// Per-Filesystem Table Set (`Filesystem`)
// ---------------------------------------------------------------------------

/// Deferred post-lock cleanup returned by [`Filesystem::rename_inner`]:
/// `(old_name_to_free, replaced_dead_dentry)`.
pub(super) type DeadDentryTriple = (Handle<Dentry>, Handle<FrozenStr>, Handle<Inode>);
pub(super) type RenameCleanup = (Option<Handle<FrozenStr>>, Option<DeadDentryTriple>);

/// Result of [`Filesystem::precheck_rename_for_backing`].
pub(super) enum RenamePrecheck<'a> {
    /// Proceed with `rename_entry_in_backing(old_parent_ino, ..., new_parent_ino, ...)`.
    Proceed(u64, u64, PendingRenameGuard<'a>),
    /// POSIX self-rename or same-inode no-op: return `Ok(())` without mutating backing or cache.
    Noop,
    /// A conflicting name or directory mark is in flight; wait outside locks and retry.
    Wait(Handle<Dentry>, Box<[u8]>),
}

pub(super) enum RenameEntriesPrecheck {
    Noop,
    Wait(Handle<Dentry>, Box<[u8]>),
    Proceed { src_is_dir: bool, dst_is_dir: bool },
}

// Empty name marks the directory itself (valid component names are non-empty).
pub(super) const PENDING_SELF_NAME: &[u8] = b"";

type PendingNameEntry = (Handle<Dentry>, Box<[u8]>);

#[derive(Default)]
pub(super) struct PendingNames {
    // Leaf lock (never acquires LockLevel::*).
    entries: Mutex<Vec<PendingNameEntry>>,
    cv: Condvar,
}

impl PendingNames {
    pub(super) fn has(entries: &[PendingNameEntry], parent: Handle<Dentry>, name: &[u8]) -> bool {
        entries.iter().any(|(p, n)| *p == parent && &**n == name)
    }

    pub(super) fn contains(&self, parent: Handle<Dentry>, name: &[u8]) -> bool {
        Self::has(
            &self.entries.lock().unwrap_or_else(|e| e.into_inner()),
            parent,
            name,
        )
    }

    pub(super) fn first_for_dir(&self, dir: Handle<Dentry>) -> Option<Box<[u8]>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(p, _)| *p == dir)
            .map(|(_, n)| n.clone())
    }

    pub(super) fn remove(&self, parent: Handle<Dentry>, name: &[u8]) {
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

    pub(super) fn wait(&self, parent: Handle<Dentry>, name: &[u8]) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        while Self::has(&entries, parent, name) {
            entries = self.cv.wait(entries).unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(super) struct PendingNameGuard<'a> {
    fs: &'a Filesystem,
    parent: Handle<Dentry>,
    name: &'a [u8],
    active: bool,
}

impl<'a> PendingNameGuard<'a> {
    pub(super) fn enter(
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

    pub(super) fn release(&mut self, locked: Option<&mut RowWriteGuard<'_, Dentry>>) {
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

    pub(super) fn finish(mut self, parent_guard: &mut RowWriteGuard<'_, Dentry>) {
        self.release(Some(parent_guard));
    }
}

impl Drop for PendingNameGuard<'_> {
    fn drop(&mut self) {
        self.release(None);
    }
}

pub(super) struct PendingRemoveGuard<'a> {
    name: PendingNameGuard<'a>,
    child_dir: Option<PendingNameGuard<'a>>,
}

impl<'a> PendingRemoveGuard<'a> {
    pub(super) fn enter(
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

    pub(super) fn finish(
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

pub(super) struct PendingRenameGuard<'a> {
    old: PendingNameGuard<'a>,
    new: PendingNameGuard<'a>,
    src_dir: Option<PendingNameGuard<'a>>,
    dst_dir: Option<PendingNameGuard<'a>>,
}

impl<'a> PendingRenameGuard<'a> {
    pub(super) fn enter_same_dir(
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

    pub(super) fn enter_two_dirs(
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

    pub(super) fn finish_dirs(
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

    pub(super) fn finish_same_dir(
        mut self,
        dir_guard: &mut RowWriteGuard<'_, Dentry>,
        src_guard: &mut RowWriteGuard<'_, Dentry>,
        dst_guard: Option<&mut RowWriteGuard<'_, Dentry>>,
    ) {
        self.finish_dirs(src_guard, dst_guard);
        self.old.finish(dir_guard);
        self.new.finish(dir_guard);
    }

    pub(super) fn finish_two_dirs(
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
