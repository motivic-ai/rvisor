//! Pinned / locked fallback path walk (never holds tree locks across mounts).

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, Inode, Mount};
use rvisor_kernel_table::{Handle, RegisteredThread, SeqStamp};

use crate::abi::{MAXSYMLINKS, NAME_MAX, is_dir, is_symlink};
use crate::fs::{DENTRY_FLAG_MOUNTPOINT, Filesystem, MagicLink};
use crate::mount::{MountTable, PathHandle, PinnedPath};

use super::{LookupFlags, PathStack};

struct PinnedCursor {
    mount: Handle<Mount>,
    fs: Arc<Filesystem>,
    dentry: Handle<Dentry>,
    inode: Handle<Inode>,
}

impl PinnedCursor {
    fn release(self, mounts: &MountTable, thread: &RegisteredThread) {
        self.fs.unpin_dentry(thread, self.dentry);
        mounts.unpin_mount(self.mount);
    }

    fn clone_pinned(&self, mounts: &MountTable, thread: &RegisteredThread) -> Result<Self, Errno> {
        let pin = thread.pin();
        if !mounts.try_pin_mount(&pin, self.mount) {
            return Err(Errno::ENOENT);
        }
        if !self.fs.try_pin_dentry(&pin, self.dentry) {
            mounts.unpin_mount(self.mount);
            return Err(Errno::ENOENT);
        }
        Ok(Self {
            mount: self.mount,
            fs: Arc::clone(&self.fs),
            dentry: self.dentry,
            inode: self.inode,
        })
    }
}

fn pin_cursor(
    mounts: &MountTable,
    thread: &RegisteredThread,
    mount: Handle<Mount>,
    dentry: Handle<Dentry>,
) -> Result<PinnedCursor, Errno> {
    let fs = mounts
        .get_fs_for_thread(thread, mount)
        .ok_or(Errno::ENOENT)?;
    let pin = thread.pin();
    if !mounts.try_pin_mount(&pin, mount) {
        return Err(Errno::ENOENT);
    }
    if !fs.try_pin_dentry(&pin, dentry) {
        mounts.unpin_mount(mount);
        return Err(Errno::ENOENT);
    }
    let inode = fs
        .dentry_cold
        .get(&pin, &fs.dentries, dentry)
        .ok_or_else(|| {
            fs.unpin_dentry(thread, dentry);
            mounts.unpin_mount(mount);
            Errno::ENOENT
        })?
        .inode
        .load(Ordering::Acquire);
    Ok(PinnedCursor {
        mount,
        fs,
        dentry,
        inode,
    })
}

/// Tracks `mount_seq` and every visited filesystem's `rename_seq` across a scoped
/// pinned walk (`SCOPED_BENEATH` / `SCOPED_IN_ROOT`). Any concurrent mount mutation
/// or rename causes the walk to fail with `Errno::EAGAIN` so a concurrent rename of
/// a traversed directory outside `start` can never let `..` escape `start`.
struct ScopedRaceGuard {
    mount_stamp: SeqStamp,
    fs_stamps: Vec<(Arc<Filesystem>, SeqStamp)>,
}

impl ScopedRaceGuard {
    fn begin(mounts: &MountTable) -> Result<Self, Errno> {
        let mount_stamp = mounts.mount_seq.try_read_begin().ok_or(Errno::EAGAIN)?;
        Ok(Self {
            mount_stamp,
            fs_stamps: Vec::new(),
        })
    }

    fn track_fs(&mut self, fs: &Arc<Filesystem>) -> Result<(), Errno> {
        if let Some((prev_fs, prev_stamp)) = self.fs_stamps.iter().find(|(f, _)| f.id() == fs.id())
        {
            if !prev_fs.rename_seq.read_validate(*prev_stamp) {
                return Err(Errno::EAGAIN);
            }
            return Ok(());
        }
        let stamp = fs.rename_seq.try_read_begin().ok_or(Errno::EAGAIN)?;
        self.fs_stamps.push((Arc::clone(fs), stamp));
        Ok(())
    }

    fn validate(&self, mounts: &MountTable) -> Result<(), Errno> {
        if !mounts.mount_seq.read_validate(self.mount_stamp) {
            return Err(Errno::EAGAIN);
        }
        for (fs, stamp) in &self.fs_stamps {
            if !fs.rename_seq.read_validate(*stamp) {
                return Err(Errno::EAGAIN);
            }
        }
        Ok(())
    }
}

fn finish_pinned_err(
    mounts: &MountTable,
    thread: &RegisteredThread,
    cur: PinnedCursor,
    scoped: Option<&ScopedRaceGuard>,
    err: Errno,
) -> Errno {
    cur.release(mounts, thread);
    if let Some(sc) = scoped
        && sc.validate(mounts).is_err()
    {
        return Errno::EAGAIN;
    }
    err
}

fn follow_mounts_pinned(
    mounts: &MountTable,
    thread: &RegisteredThread,
    cur: &mut PinnedCursor,
    mut scoped: Option<&mut ScopedRaceGuard>,
) -> Result<(), Errno> {
    for _ in 0..64 {
        if let Some(sc) = scoped.as_deref() {
            sc.validate(mounts)?;
        }
        let is_mp = {
            let pin = thread.pin();
            cur.fs
                .dentry_pin_word(&pin, cur.dentry)
                .is_some_and(|w| (w & DENTRY_FLAG_MOUNTPOINT) != 0)
        };
        if !is_mp {
            return Ok(());
        }
        let next_opt = {
            let _mt_guard = mounts.lock.read();
            let pin = thread.pin();
            mounts
                .lookup_child_mount_lockfree(&pin, cur.mount, cur.dentry)
                .and_then(|(child_mount, child_meta)| {
                    if !mounts.try_pin_mount(&pin, child_mount) {
                        return None;
                    }
                    let cfs = mounts.get_fs_by_slot(thread, child_meta.fs_slot)?;
                    if !cfs.try_pin_dentry(&pin, child_meta.root_dentry) {
                        mounts.unpin_mount(child_mount);
                        return None;
                    }
                    let c_inode = cfs
                        .dentry_cold
                        .get(&pin, &cfs.dentries, child_meta.root_dentry)
                        .map_or(cfs.root_inode(), |c| c.inode.load(Ordering::Acquire));
                    Some(PinnedCursor {
                        mount: child_mount,
                        fs: cfs,
                        dentry: child_meta.root_dentry,
                        inode: c_inode,
                    })
                })
        };
        match next_opt {
            Some(next) => {
                if let Some(sc) = scoped.as_deref_mut()
                    && let Err(e) = sc.validate(mounts).and_then(|()| sc.track_fs(&next.fs))
                {
                    next.release(mounts, thread);
                    return Err(e);
                }
                let old = core::mem::replace(cur, next);
                old.release(mounts, thread);
            }
            None => {
                if let Some(sc) = scoped.as_deref() {
                    sc.validate(mounts)?;
                }
                return Ok(());
            }
        }
    }
    Err(Errno::ELOOP)
}

fn check_dotdot_boundary_pinned(
    mounts: &MountTable,
    root: PathHandle,
    start: PathHandle,
    flags: LookupFlags,
    cur: &PinnedCursor,
    scoped: Option<&ScopedRaceGuard>,
) -> Result<bool, Errno> {
    if let Some(sc) = scoped {
        sc.validate(mounts)?;
    }
    // Always check SCOPED_BENEATH BEFORE root clamping so stepping above `start`
    // returns EXDEV even when `start == root` or `start` is a mountpoint!
    if flags.contains(LookupFlags::SCOPED_BENEATH)
        && cur.mount == start.mount
        && cur.dentry == start.dentry
    {
        return Err(Errno::EXDEV);
    }
    if flags.contains(LookupFlags::SCOPED_IN_ROOT)
        && cur.mount == start.mount
        && cur.dentry == start.dentry
    {
        return Ok(true);
    }
    if cur.mount == root.mount && cur.dentry == root.dentry {
        if flags.contains(LookupFlags::SCOPED_BENEATH) {
            return Err(Errno::EXDEV);
        }
        return Ok(true);
    }
    Ok(false)
}

fn step_dotdot_pinned(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    flags: LookupFlags,
    cur: &mut PinnedCursor,
    mut scoped: Option<&mut ScopedRaceGuard>,
) -> Result<(), Errno> {
    if check_dotdot_boundary_pinned(mounts, root, start, flags, cur, scoped.as_deref())? {
        return Ok(());
    }

    // Climb out of mount roots under MountTable read lock (never holding DentryRow lock).
    loop {
        if check_dotdot_boundary_pinned(mounts, root, start, flags, cur, scoped.as_deref())? {
            return Ok(());
        }
        let parent_mp = {
            let _mt_guard = mounts.lock.read();
            let pin = thread.pin();
            let Some(meta) = mounts.meta_lockfree(&pin, cur.mount) else {
                return Err(Errno::ENOENT);
            };
            if cur.dentry != meta.root_dentry || !meta.parent_mount.is_valid() {
                None
            } else {
                let pfs = mounts
                    .get_fs_for_thread(thread, meta.parent_mount)
                    .ok_or(Errno::ENOENT)?;
                if !mounts.try_pin_mount(&pin, meta.parent_mount) {
                    return Err(Errno::ENOENT);
                }
                if !pfs.try_pin_dentry(&pin, meta.mountpoint_dentry) {
                    mounts.unpin_mount(meta.parent_mount);
                    return Err(Errno::ENOENT);
                }
                let p_ino = pfs
                    .dentry_cold
                    .get(&pin, &pfs.dentries, meta.mountpoint_dentry)
                    .map_or(Handle::INVALID, |c| c.inode.load(Ordering::Acquire));
                Some(PinnedCursor {
                    mount: meta.parent_mount,
                    fs: pfs,
                    dentry: meta.mountpoint_dentry,
                    inode: p_ino,
                })
            }
        };
        match parent_mp {
            Some(next) => {
                if let Some(sc) = scoped.as_deref_mut()
                    && let Err(e) = sc.validate(mounts).and_then(|()| sc.track_fs(&next.fs))
                {
                    next.release(mounts, thread);
                    return Err(e);
                }
                let old = core::mem::replace(cur, next);
                old.release(mounts, thread);
            }
            None => break,
        }
    }

    // ALWAYS re-check SCOPED_BENEATH, SCOPED_IN_ROOT, and root clamp AFTER climbing
    // out of mount root(s) so landing on a mountpoint `start` cannot escape via `..`!
    if check_dotdot_boundary_pinned(mounts, root, start, flags, cur, scoped.as_deref())? {
        return Ok(());
    }

    // Step to parent within `cur.fs` under shared `FsRename` lock so parent pointer is stable.
    let parent_opt = {
        let _rguard = cur.fs.rename_lock.read();
        if let Some(sc) = scoped.as_deref() {
            sc.validate(mounts)?;
        }
        let pin = thread.pin();
        let parent_h = cur
            .fs
            .dentry_cold
            .get(&pin, &cur.fs.dentries, cur.dentry)
            .ok_or(Errno::ENOENT)?
            .parent
            .load(Ordering::Acquire);
        if !parent_h.is_valid() {
            if flags.contains(LookupFlags::SCOPED_BENEATH) {
                return Err(Errno::EXDEV);
            }
            None
        } else {
            if !cur.fs.try_pin_dentry(&pin, parent_h) {
                return Err(Errno::ENOENT);
            }
            let p_ino = cur
                .fs
                .dentry_cold
                .get(&pin, &cur.fs.dentries, parent_h)
                .ok_or_else(|| {
                    cur.fs.unpin_dentry(thread, parent_h);
                    Errno::ENOENT
                })?
                .inode
                .load(Ordering::Acquire);
            Some((parent_h, p_ino))
        }
    };

    if let Some((parent_h, parent_ino)) = parent_opt {
        let old_dentry = core::mem::replace(&mut cur.dentry, parent_h);
        cur.inode = parent_ino;
        cur.fs.unpin_dentry(thread, old_dentry);
    }
    if let Some(sc) = scoped.as_deref() {
        sc.validate(mounts)?;
    }
    Ok(())
}

pub(super) fn lookup_path_pinned(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    mut flags: LookupFlags,
) -> Result<PinnedPath, Errno> {
    let mut scoped = if flags.is_scoped() {
        Some(ScopedRaceGuard::begin(mounts)?)
    } else {
        None
    };

    let is_abs = path[0] == b'/';
    if is_abs && flags.contains(LookupFlags::SCOPED_BENEATH) {
        return Err(Errno::EXDEV);
    }
    let init = if is_abs { root } else { start };
    let mut cur = match pin_cursor(mounts, thread, init.mount, init.dentry) {
        Ok(c) => c,
        Err(e) => {
            if let Some(sc) = scoped.as_ref()
                && sc.validate(mounts).is_err()
            {
                return Err(Errno::EAGAIN);
            }
            return Err(e);
        }
    };
    if let Some(sc) = scoped.as_mut()
        && let Err(e) = sc.track_fs(&cur.fs)
    {
        cur.release(mounts, thread);
        return Err(e);
    }
    // Only follow mounts at walk entry for absolute `/` (not relative `start`/`cwd`
    // or `SCOPED_IN_ROOT`), matching Linux overmounted-chdir semantics.
    if is_abs
        && !flags.contains(LookupFlags::SCOPED_IN_ROOT)
        && let Err(e) = follow_mounts_pinned(mounts, thread, &mut cur, scoped.as_mut())
    {
        return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
    }

    let mut stack = PathStack::new(path);
    let mut symlink_depth = 0usize;

    while let Some((comp, has_more_or_slash)) = stack.next_component() {
        if comp.len() > NAME_MAX {
            return Err(finish_pinned_err(
                mounts,
                thread,
                cur,
                scoped.as_ref(),
                Errno::ENAMETOOLONG,
            ));
        }

        let is_cur_dir = {
            let pin = thread.pin();
            cur.fs
                .inode_mode_lockfree(&pin, cur.inode)
                .is_some_and(is_dir)
        };
        if !is_cur_dir {
            return Err(finish_pinned_err(
                mounts,
                thread,
                cur,
                scoped.as_ref(),
                Errno::ENOTDIR,
            ));
        }
        if flags.contains(LookupFlags::CHECK_DAC_SEARCH) {
            let meta = match cur.fs.read_inode_meta(cur.inode) {
                Ok(m) => m,
                Err(e) => {
                    return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
                }
            };
            if let Err(e) = crate::perm::DacCred::NO_DAC_CAPS.check_inode(
                meta.mode,
                meta.uid,
                meta.gid,
                crate::perm::MAY_EXEC,
            ) {
                return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
            }
        }

        if comp == b"." {
            continue;
        }
        if comp == b".." {
            if let Err(e) = step_dotdot_pinned(
                mounts,
                thread,
                root,
                start,
                flags,
                &mut cur,
                scoped.as_mut(),
            ) {
                return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
            }
            continue;
        }

        // Look up & pin child under DentryRow lock (materializing from backing if configured).
        let child_dentry = match cur.fs.lookup_child_pinned(thread, cur.dentry, &comp) {
            Ok(h) => h,
            Err(e) => {
                return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
            }
        };
        if let Some(sc) = scoped.as_ref()
            && let Err(e) = sc.validate(mounts)
        {
            cur.fs.unpin_dentry(thread, child_dentry);
            cur.release(mounts, thread);
            return Err(e);
        }
        let child_inode = {
            let pin = thread.pin();
            cur.fs
                .dentry_cold
                .get(&pin, &cur.fs.dentries, child_dentry)
                .map_or(Handle::INVALID, |c| c.inode.load(Ordering::Acquire))
        };

        // Keep parent pinned briefly in case child is a relative symlink.
        let parent_saved = match cur.clone_pinned(mounts, thread) {
            Ok(p) => p,
            Err(e) => {
                cur.fs.unpin_dentry(thread, child_dentry);
                return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
            }
        };

        let old_dentry = core::mem::replace(&mut cur.dentry, child_dentry);
        cur.inode = child_inode;
        cur.fs.unpin_dentry(thread, old_dentry);

        if let Err(e) = follow_mounts_pinned(mounts, thread, &mut cur, scoped.as_mut()) {
            parent_saved.release(mounts, thread);
            return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
        }

        let should_follow = has_more_or_slash || flags.contains(LookupFlags::FOLLOW_LAST_SYMLINK);
        let sym_target = if should_follow {
            let is_sym = {
                let pin = thread.pin();
                cur.fs
                    .inode_mode_lockfree(&pin, cur.inode)
                    .is_some_and(is_symlink)
            };
            let magic = if is_sym {
                cur.fs.magic_link(thread, cur.inode)
            } else {
                None
            };
            if let Some(link) = magic {
                parent_saved.release(mounts, thread);
                symlink_depth += 1;
                let jump = match link {
                    _ if scoped.is_some() => Err(Errno::EXDEV),
                    _ if symlink_depth > MAXSYMLINKS => Err(Errno::ELOOP),
                    // A pathless file ends the walk on the link itself, which `open` reopens.
                    MagicLink::File(_) if has_more_or_slash => Err(Errno::ENOTDIR),
                    MagicLink::File(_) => continue,
                    MagicLink::Path(mount, dentry) => pin_cursor(mounts, thread, mount, dentry),
                };
                match jump {
                    Ok(next) => {
                        let old = core::mem::replace(&mut cur, next);
                        old.release(mounts, thread);
                        continue;
                    }
                    Err(e) => return Err(finish_pinned_err(mounts, thread, cur, None, e)),
                }
            }
            if is_sym {
                match cur.fs.readlink_inode(thread, cur.inode) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        parent_saved.release(mounts, thread);
                        return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(target) = sym_target {
            if let Some(sc) = scoped.as_ref()
                && let Err(e) = sc.validate(mounts)
            {
                parent_saved.release(mounts, thread);
                cur.release(mounts, thread);
                return Err(e);
            }
            symlink_depth += 1;
            if symlink_depth > MAXSYMLINKS {
                parent_saved.release(mounts, thread);
                return Err(finish_pinned_err(
                    mounts,
                    thread,
                    cur,
                    scoped.as_ref(),
                    Errno::ELOOP,
                ));
            }
            if target.is_empty() {
                parent_saved.release(mounts, thread);
                return Err(finish_pinned_err(
                    mounts,
                    thread,
                    cur,
                    scoped.as_ref(),
                    Errno::ENOENT,
                ));
            }
            // If this final symlink's target ends with `/`, the resolved target MUST be
            // a directory (and any trailing symlink must be followed).
            if target.ends_with(b"/") && !stack.has_more_components() {
                flags |= LookupFlags::MUST_BE_DIR | LookupFlags::FOLLOW_LAST_SYMLINK;
            }
            if target[0] == b'/' {
                parent_saved.release(mounts, thread);
                if flags.contains(LookupFlags::SCOPED_BENEATH) {
                    return Err(finish_pinned_err(
                        mounts,
                        thread,
                        cur,
                        scoped.as_ref(),
                        Errno::EXDEV,
                    ));
                }
                let next = match pin_cursor(mounts, thread, root.mount, root.dentry) {
                    Ok(c) => c,
                    Err(e) => {
                        return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
                    }
                };
                if let Some(sc) = scoped.as_mut()
                    && let Err(e) = sc.validate(mounts).and_then(|()| sc.track_fs(&next.fs))
                {
                    next.release(mounts, thread);
                    cur.release(mounts, thread);
                    return Err(e);
                }
                let old = core::mem::replace(&mut cur, next);
                old.release(mounts, thread);
                if !flags.contains(LookupFlags::SCOPED_IN_ROOT)
                    && let Err(e) = follow_mounts_pinned(mounts, thread, &mut cur, scoped.as_mut())
                {
                    return Err(finish_pinned_err(mounts, thread, cur, scoped.as_ref(), e));
                }
            } else {
                let old = core::mem::replace(&mut cur, parent_saved);
                old.release(mounts, thread);
                if let Some(sc) = scoped.as_mut()
                    && let Err(e) = sc.validate(mounts).and_then(|()| sc.track_fs(&cur.fs))
                {
                    cur.release(mounts, thread);
                    return Err(e);
                }
            }
            stack.push_symlink(target);
        } else {
            parent_saved.release(mounts, thread);
        }
    }

    if flags.contains(LookupFlags::MUST_BE_DIR) {
        let ok = {
            let pin = thread.pin();
            cur.fs
                .inode_mode_lockfree(&pin, cur.inode)
                .is_some_and(is_dir)
        };
        if !ok {
            return Err(finish_pinned_err(
                mounts,
                thread,
                cur,
                scoped.as_ref(),
                Errno::ENOTDIR,
            ));
        }
    }

    if let Some(sc) = scoped.as_ref()
        && let Err(e) = sc.validate(mounts)
    {
        cur.release(mounts, thread);
        return Err(e);
    }

    Ok(PinnedPath {
        mount: cur.mount,
        dentry: cur.dentry,
        inode: cur.inode,
    })
}
