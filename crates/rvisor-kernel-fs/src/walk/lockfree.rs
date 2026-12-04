//! Lock-free path walk fast path (seqlock hand-over-hand validation with leaf-only pinning).

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, Inode, Mount};
use rvisor_kernel_table::{Handle, OnlinePin, RegisteredThread, SeqStamp};

use crate::abi::{MAXSYMLINKS, NAME_MAX, is_dir, is_symlink};
use crate::fs::{
    DENTRY_FLAG_DEAD, DENTRY_FLAG_MOUNTPOINT, DENTRY_FLAG_UNLINKED, Filesystem, LockfreeChildLookup,
};
use crate::mount::{MountMeta, MountTable, PathHandle, PinnedPath};

use super::{LookupFlags, PathStack};

pub(super) enum LockfreeWalkOutcome {
    Done(Result<PinnedPath, Errno>),
    Retry,
    NeedFallback,
}

struct LockfreeCursor {
    mount: Handle<Mount>,
    mount_meta: MountMeta,
    fs: Arc<Filesystem>,
    dentry: Handle<Dentry>,
    inode: Handle<Inode>,
    dentry_seq: SeqStamp,
    rename_stamp: SeqStamp,
}

fn load_lockfree_cursor(
    mounts: &MountTable,
    thread: &RegisteredThread,
    pin: &OnlinePin<'_>,
    mount: Handle<Mount>,
    dentry: Handle<Dentry>,
    mount_stamp: SeqStamp,
) -> Option<LockfreeCursor> {
    let mount_meta = mounts.meta_lockfree(pin, mount)?;
    let fs = mounts.get_fs_by_slot(thread, mount_meta.fs_slot)?;
    if !mounts.mount_seq.read_validate(mount_stamp) {
        return None;
    }
    let rename_stamp = fs.rename_seq.try_read_begin()?;
    let slot = fs.dentries.resolve(pin, dentry)?;
    let dentry_seq = fs.dentry_seq.get_slot(slot).try_read_begin()?;
    let inode = fs.dentry_cold.get_slot(slot).inode.load(Ordering::Relaxed);
    if !fs.dentry_seq.get_slot(slot).read_validate(dentry_seq) {
        return None;
    }
    Some(LockfreeCursor {
        mount,
        mount_meta,
        fs,
        dentry,
        inode,
        dentry_seq,
        rename_stamp,
    })
}

/// Validate `cur.dentry_seq`, `cur.rename_stamp`, `mounts.mount_seq`, and every
/// previously visited filesystem's `rename_stamp` (from mount crossings).
#[inline]
fn validate_all_stamps(
    mounts: &MountTable,
    pin: &OnlinePin<'_>,
    cur: &LockfreeCursor,
    mount_stamp: SeqStamp,
    extra_fs_stamps: &[(Arc<Filesystem>, SeqStamp)],
) -> bool {
    validate_cursor_seq(cur, pin)
        && cur.fs.rename_seq.read_validate(cur.rename_stamp)
        && mounts.mount_seq.read_validate(mount_stamp)
        && extra_fs_stamps
            .iter()
            .all(|(f, st)| f.rename_seq.read_validate(*st))
}

/// Validate all seqlocks before returning ANY error from `lookup_path_lockfree`,
/// converting stale/cross-FS race errors into `LockfreeWalkOutcome::Retry`.
#[inline]
fn validate_before_error(
    mounts: &MountTable,
    pin: &OnlinePin<'_>,
    cur: &LockfreeCursor,
    mount_stamp: SeqStamp,
    extra_fs_stamps: &[(Arc<Filesystem>, SeqStamp)],
    err: Errno,
) -> LockfreeWalkOutcome {
    if !validate_all_stamps(mounts, pin, cur, mount_stamp, extra_fs_stamps) {
        return LockfreeWalkOutcome::Retry;
    }
    LockfreeWalkOutcome::Done(Err(err))
}

/// Record `(fs, stamp)` in `extra_fs_stamps` before switching away from `fs`,
/// or validate an existing stamp for `fs`. Returns `false` if any rename raced.
fn record_or_validate_fs(
    extra_fs_stamps: &mut Vec<(Arc<Filesystem>, SeqStamp)>,
    fs: &Arc<Filesystem>,
    stamp: SeqStamp,
) -> bool {
    if !fs.rename_seq.read_validate(stamp) {
        return false;
    }
    if let Some((prev_fs, prev_stamp)) = extra_fs_stamps.iter().find(|(f, _)| f.id() == fs.id()) {
        return prev_fs.rename_seq.read_validate(*prev_stamp);
    }
    extra_fs_stamps.push((Arc::clone(fs), stamp));
    true
}

/// If `next_cur.fs` was already visited earlier in this walk, adopt and validate
/// its original `rename_stamp` so a concurrent rename while in another mount is
/// never silently masked.
fn adopt_existing_fs_stamp(
    extra_fs_stamps: &[(Arc<Filesystem>, SeqStamp)],
    next_cur: &mut LockfreeCursor,
) -> bool {
    if let Some((_, prev_stamp)) = extra_fs_stamps
        .iter()
        .find(|(f, _)| f.id() == next_cur.fs.id())
    {
        if !next_cur.fs.rename_seq.read_validate(*prev_stamp) {
            return false;
        }
        next_cur.rename_stamp = *prev_stamp;
    }
    true
}

pub(super) fn lookup_path_lockfree(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    mut flags: LookupFlags,
) -> LockfreeWalkOutcome {
    let pin = thread.pin();

    // Sample mount_seq once at walk start (Hazard O:D2.2).
    let Some(mount_stamp) = mounts.mount_seq.try_read_begin() else {
        return LockfreeWalkOutcome::Retry;
    };

    let is_abs = path[0] == b'/';
    if is_abs && flags.contains(LookupFlags::SCOPED_BENEATH) {
        return LockfreeWalkOutcome::Done(Err(Errno::EXDEV));
    }
    let init = if is_abs { root } else { start };

    let Some(mut cur) =
        load_lockfree_cursor(mounts, thread, &pin, init.mount, init.dentry, mount_stamp)
    else {
        return LockfreeWalkOutcome::Retry;
    };
    // Zero-allocation on single-FS walks; populated only if the walk crosses a mount boundary.
    let mut extra_fs_stamps: Vec<(Arc<Filesystem>, SeqStamp)> = Vec::new();

    // Descend across mounts at walk entry ONLY when starting at absolute `/` (and not
    // `SCOPED_IN_ROOT` where `/` is anchored to `start`), never on a relative `start`/`cwd`
    // (matching Linux semantics when a directory is overmounted after `chdir`).
    if is_abs
        && !flags.contains(LookupFlags::SCOPED_IN_ROOT)
        && let Err(outcome) = follow_mounts_lockfree(
            mounts,
            thread,
            &pin,
            &mut cur,
            mount_stamp,
            &mut extra_fs_stamps,
        )
    {
        return outcome;
    }

    let mut stack = PathStack::new(path);
    let mut symlink_depth = 0usize;

    while let Some((comp, has_more_or_slash)) = stack.next_component() {
        if comp.len() > NAME_MAX {
            return validate_before_error(
                mounts,
                &pin,
                &cur,
                mount_stamp,
                &extra_fs_stamps,
                Errno::ENAMETOOLONG,
            );
        }

        // Verify current position is a directory before traversing into comp.
        let Some(cur_mode) = cur.fs.inode_mode_lockfree(&pin, cur.inode) else {
            return LockfreeWalkOutcome::Retry;
        };
        if !validate_cursor_seq(&cur, &pin) {
            return LockfreeWalkOutcome::Retry;
        }
        if !is_dir(cur_mode) {
            return validate_before_error(
                mounts,
                &pin,
                &cur,
                mount_stamp,
                &extra_fs_stamps,
                Errno::ENOTDIR,
            );
        }

        if comp == b"." {
            continue;
        }

        if comp == b".." {
            if let Err(outcome) = step_dotdot_lockfree(
                mounts,
                thread,
                &pin,
                root,
                start,
                flags,
                &mut cur,
                mount_stamp,
                &mut extra_fs_stamps,
            ) {
                return outcome;
            }
            continue;
        }

        // Dynamic virtual filesystems (e.g. `procfs`) must revalidate cached dentries
        // via pinned lookup so exited PIDs / closed FDs immediately return `ENOENT`.
        if cur.fs.needs_revalidate() {
            return LockfreeWalkOutcome::NeedFallback;
        }

        // Normal component lookup via per-FS ChainedHashTable.
        let child_res = cur
            .fs
            .lookup_child_lockfree(&pin, cur.dentry, &comp, cur.rename_stamp);
        let (child_dentry, child_seq) = match child_res {
            LockfreeChildLookup::Found { dentry, seq_stamp } => (dentry, seq_stamp),
            LockfreeChildLookup::Retry => return LockfreeWalkOutcome::Retry,
            LockfreeChildLookup::NotFound => {
                // Re-validate parent_seq, rename_seq, and mount_seq before trusting ENOENT
                // or requesting a backing-store fallback!
                if !validate_all_stamps(mounts, &pin, &cur, mount_stamp, &extra_fs_stamps) {
                    return LockfreeWalkOutcome::Retry;
                }
                if cur.fs.supports_lookup_miss() {
                    // Lazy read-through backing store might materialize this entry under lock.
                    return LockfreeWalkOutcome::NeedFallback;
                }
                return LockfreeWalkOutcome::Done(Err(Errno::ENOENT));
            }
        };

        // Hand-over-hand seqlock validation (Hazard O:D2.1):
        // child_seq was sampled BEFORE validating parent's dentry_seq!
        if !validate_cursor_seq(&cur, &pin) {
            return LockfreeWalkOutcome::Retry;
        }

        // Read child's inode & mountpoint flag cleanly.
        let Some(child_slot) = cur.fs.dentries.resolve(&pin, child_dentry) else {
            return LockfreeWalkOutcome::Retry;
        };
        let child_inode = cur
            .fs
            .dentry_cold
            .get_slot(child_slot)
            .inode
            .load(Ordering::Relaxed);
        let child_pin_word = cur
            .fs
            .dentry_pin
            .get_slot(child_slot)
            .load(Ordering::Acquire);
        if !cur
            .fs
            .dentry_seq
            .get_slot(child_slot)
            .read_validate(child_seq)
        {
            return LockfreeWalkOutcome::Retry;
        }
        if (child_pin_word & (DENTRY_FLAG_DEAD | DENTRY_FLAG_UNLINKED)) != 0 {
            return LockfreeWalkOutcome::Retry;
        }

        // Save parent position & seqlock stamps in case `child` is a relative symlink.
        let parent_mount = cur.mount;
        let parent_dentry = cur.dentry;
        let parent_inode = cur.inode;
        let parent_dentry_seq = cur.dentry_seq;
        let parent_rename_stamp = cur.rename_stamp;

        // Advance cursor to child.
        cur.dentry = child_dentry;
        cur.inode = child_inode;
        cur.dentry_seq = child_seq;

        // Cross forward into any mounted filesystem(s) attached on `child`.
        if (child_pin_word & DENTRY_FLAG_MOUNTPOINT) != 0
            && let Err(outcome) = follow_mounts_lockfree(
                mounts,
                thread,
                &pin,
                &mut cur,
                mount_stamp,
                &mut extra_fs_stamps,
            )
        {
            return outcome;
        }

        // Symlink handling: follow if intermediate component, trailing slash, or FOLLOW_LAST_SYMLINK.
        let should_follow = has_more_or_slash || flags.contains(LookupFlags::FOLLOW_LAST_SYMLINK);
        if should_follow {
            let Some(mode) = cur.fs.inode_mode_lockfree(&pin, cur.inode) else {
                return LockfreeWalkOutcome::Retry;
            };
            if is_symlink(mode) {
                if cur.fs.has_dynamic_symlinks() {
                    return LockfreeWalkOutcome::NeedFallback;
                }
                symlink_depth += 1;
                if symlink_depth > MAXSYMLINKS {
                    return validate_before_error(
                        mounts,
                        &pin,
                        &cur,
                        mount_stamp,
                        &extra_fs_stamps,
                        Errno::ELOOP,
                    );
                }
                let Some(target) = cur.fs.readlink_lockfree(&pin, cur.inode) else {
                    return LockfreeWalkOutcome::Retry;
                };
                // Validate cursor, rename_seq, and mount_seq BEFORE acting on symlink target
                // or calling `load_lockfree_cursor` so concurrent renames are never masked!
                if !validate_all_stamps(mounts, &pin, &cur, mount_stamp, &extra_fs_stamps) {
                    return LockfreeWalkOutcome::Retry;
                }
                if target.is_empty() {
                    return LockfreeWalkOutcome::Done(Err(Errno::ENOENT));
                }
                // If this final symlink's target ends with `/`, the resolved target MUST be
                // a directory (and any trailing symlink must be followed).
                if target.ends_with(b"/") && !stack.has_more_components() {
                    flags |= LookupFlags::MUST_BE_DIR | LookupFlags::FOLLOW_LAST_SYMLINK;
                }
                if target[0] == b'/' {
                    if flags.contains(LookupFlags::SCOPED_BENEATH) {
                        return LockfreeWalkOutcome::Done(Err(Errno::EXDEV));
                    }
                    let prev_fs_id = cur.fs.id();
                    let prev_rename_stamp = cur.rename_stamp;
                    if root.mount != cur.mount
                        && !record_or_validate_fs(&mut extra_fs_stamps, &cur.fs, cur.rename_stamp)
                    {
                        return LockfreeWalkOutcome::Retry;
                    }
                    let Some(mut next_cur) = load_lockfree_cursor(
                        mounts,
                        thread,
                        &pin,
                        root.mount,
                        root.dentry,
                        mount_stamp,
                    ) else {
                        return LockfreeWalkOutcome::Retry;
                    };
                    if next_cur.fs.id() == prev_fs_id {
                        if !next_cur.fs.rename_seq.read_validate(prev_rename_stamp) {
                            return LockfreeWalkOutcome::Retry;
                        }
                        next_cur.rename_stamp = prev_rename_stamp;
                    } else if !adopt_existing_fs_stamp(&extra_fs_stamps, &mut next_cur) {
                        return LockfreeWalkOutcome::Retry;
                    }
                    cur = next_cur;
                    if !flags.contains(LookupFlags::SCOPED_IN_ROOT)
                        && let Err(outcome) = follow_mounts_lockfree(
                            mounts,
                            thread,
                            &pin,
                            &mut cur,
                            mount_stamp,
                            &mut extra_fs_stamps,
                        )
                    {
                        return outcome;
                    }
                } else {
                    // Relative symlink resolves from its parent directory.
                    // Validate `parent_dentry` seqlock & `rename_seq` BEFORE resuming from parent!
                    if parent_mount == cur.mount {
                        let parent_ok =
                            cur.fs
                                .dentries
                                .resolve(&pin, parent_dentry)
                                .is_some_and(|slot| {
                                    cur.fs
                                        .dentry_seq
                                        .get_slot(slot)
                                        .read_validate(parent_dentry_seq)
                                });
                        if !parent_ok
                            || !cur.fs.rename_seq.read_validate(parent_rename_stamp)
                            || !mounts.mount_seq.read_validate(mount_stamp)
                        {
                            return LockfreeWalkOutcome::Retry;
                        }
                        cur.dentry = parent_dentry;
                        cur.inode = parent_inode;
                        cur.dentry_seq = parent_dentry_seq;
                        cur.rename_stamp = parent_rename_stamp;
                    } else {
                        if !record_or_validate_fs(&mut extra_fs_stamps, &cur.fs, cur.rename_stamp) {
                            return LockfreeWalkOutcome::Retry;
                        }
                        let Some(mut next_cur) = load_lockfree_cursor(
                            mounts,
                            thread,
                            &pin,
                            parent_mount,
                            parent_dentry,
                            mount_stamp,
                        ) else {
                            return LockfreeWalkOutcome::Retry;
                        };
                        let parent_ok = next_cur
                            .fs
                            .dentries
                            .resolve(&pin, parent_dentry)
                            .is_some_and(|slot| {
                                next_cur
                                    .fs
                                    .dentry_seq
                                    .get_slot(slot)
                                    .read_validate(parent_dentry_seq)
                            });
                        if !parent_ok
                            || !next_cur.fs.rename_seq.read_validate(parent_rename_stamp)
                            || !adopt_existing_fs_stamp(&extra_fs_stamps, &mut next_cur)
                        {
                            return LockfreeWalkOutcome::Retry;
                        }
                        next_cur.dentry_seq = parent_dentry_seq;
                        next_cur.rename_stamp = parent_rename_stamp;
                        cur = next_cur;
                    }
                }
                stack.push_symlink(target);
            }
        }
    }

    // Final leaf checks & leaf-only atomic pin (ZERO writes to intermediate directories!).
    if !validate_all_stamps(mounts, &pin, &cur, mount_stamp, &extra_fs_stamps) {
        return LockfreeWalkOutcome::Retry;
    }

    if flags.contains(LookupFlags::MUST_BE_DIR) {
        let Some(mode) = cur.fs.inode_mode_lockfree(&pin, cur.inode) else {
            return LockfreeWalkOutcome::Retry;
        };
        if !is_dir(mode) {
            return validate_before_error(
                mounts,
                &pin,
                &cur,
                mount_stamp,
                &extra_fs_stamps,
                Errno::ENOTDIR,
            );
        }
        if !validate_all_stamps(mounts, &pin, &cur, mount_stamp, &extra_fs_stamps) {
            return LockfreeWalkOutcome::Retry;
        }
    }

    // Pin ONLY the leaf mount + leaf dentry, then re-validate mount_seq & dentry_seq (Hazard O:D2.2, O:D2.5)!
    if !mounts.try_pin_mount(&pin, cur.mount) {
        return LockfreeWalkOutcome::Retry;
    }
    if !cur.fs.try_pin_dentry(&pin, cur.dentry) {
        mounts.unpin_mount(cur.mount);
        return LockfreeWalkOutcome::Retry;
    }

    if !validate_all_stamps(mounts, &pin, &cur, mount_stamp, &extra_fs_stamps) {
        let mount_h = cur.mount;
        let dentry_h = cur.dentry;
        let fs = cur.fs;
        fs.unpin_dentry(thread, dentry_h);
        mounts.unpin_mount(mount_h);
        return LockfreeWalkOutcome::Retry;
    }

    LockfreeWalkOutcome::Done(Ok(PinnedPath {
        mount: cur.mount,
        dentry: cur.dentry,
        inode: cur.inode,
    }))
}

#[inline]
fn validate_cursor_seq(cur: &LockfreeCursor, pin: &OnlinePin<'_>) -> bool {
    cur.fs
        .dentries
        .resolve(pin, cur.dentry)
        .is_some_and(|slot| {
            cur.fs
                .dentry_seq
                .get_slot(slot)
                .read_validate(cur.dentry_seq)
        })
}

fn follow_mounts_lockfree(
    mounts: &MountTable,
    thread: &RegisteredThread,
    pin: &OnlinePin<'_>,
    cur: &mut LockfreeCursor,
    mount_stamp: SeqStamp,
    extra_fs_stamps: &mut Vec<(Arc<Filesystem>, SeqStamp)>,
) -> Result<(), LockfreeWalkOutcome> {
    // Handle arbitrarily stacked overmounts at the same mountpoint.
    for _ in 0..64 {
        let Some(pw) = cur.fs.dentry_pin_word(pin, cur.dentry) else {
            return Err(LockfreeWalkOutcome::Retry);
        };
        if (pw & DENTRY_FLAG_MOUNTPOINT) == 0 {
            return Ok(());
        }
        let Some((child_mount, child_meta)) =
            mounts.lookup_child_mount_lockfree(pin, cur.mount, cur.dentry)
        else {
            if !mounts.mount_seq.read_validate(mount_stamp) {
                return Err(LockfreeWalkOutcome::Retry);
            }
            return Ok(());
        };
        if !validate_cursor_seq(cur, pin)
            || !mounts.mount_seq.read_validate(mount_stamp)
            || !record_or_validate_fs(extra_fs_stamps, &cur.fs, cur.rename_stamp)
        {
            return Err(LockfreeWalkOutcome::Retry);
        }
        let Some(mut next_cur) = load_lockfree_cursor(
            mounts,
            thread,
            pin,
            child_mount,
            child_meta.root_dentry,
            mount_stamp,
        ) else {
            return Err(LockfreeWalkOutcome::Retry);
        };
        if !adopt_existing_fs_stamp(extra_fs_stamps, &mut next_cur) {
            return Err(LockfreeWalkOutcome::Retry);
        }
        *cur = next_cur;
    }
    Err(LockfreeWalkOutcome::Retry)
}

#[allow(clippy::too_many_arguments)]
fn check_dotdot_boundary_lockfree(
    mounts: &MountTable,
    pin: &OnlinePin<'_>,
    root: PathHandle,
    start: PathHandle,
    flags: LookupFlags,
    cur: &LockfreeCursor,
    mount_stamp: SeqStamp,
    extra_fs_stamps: &[(Arc<Filesystem>, SeqStamp)],
) -> Result<bool, LockfreeWalkOutcome> {
    // Always check SCOPED_BENEATH BEFORE root clamping so stepping above `start`
    // returns EXDEV even when `start == root` or `start` is a mountpoint!
    if flags.contains(LookupFlags::SCOPED_BENEATH)
        && cur.mount == start.mount
        && cur.dentry == start.dentry
    {
        return Err(validate_before_error(
            mounts,
            pin,
            cur,
            mount_stamp,
            extra_fs_stamps,
            Errno::EXDEV,
        ));
    }
    if flags.contains(LookupFlags::SCOPED_IN_ROOT)
        && cur.mount == start.mount
        && cur.dentry == start.dentry
    {
        if !validate_all_stamps(mounts, pin, cur, mount_stamp, extra_fs_stamps) {
            return Err(LockfreeWalkOutcome::Retry);
        }
        return Ok(true);
    }
    if cur.mount == root.mount && cur.dentry == root.dentry {
        if flags.contains(LookupFlags::SCOPED_BENEATH) {
            return Err(validate_before_error(
                mounts,
                pin,
                cur,
                mount_stamp,
                extra_fs_stamps,
                Errno::EXDEV,
            ));
        }
        if !validate_all_stamps(mounts, pin, cur, mount_stamp, extra_fs_stamps) {
            return Err(LockfreeWalkOutcome::Retry);
        }
        return Ok(true);
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn step_dotdot_lockfree(
    mounts: &MountTable,
    thread: &RegisteredThread,
    pin: &OnlinePin<'_>,
    root: PathHandle,
    start: PathHandle,
    flags: LookupFlags,
    cur: &mut LockfreeCursor,
    mount_stamp: SeqStamp,
    extra_fs_stamps: &mut Vec<(Arc<Filesystem>, SeqStamp)>,
) -> Result<(), LockfreeWalkOutcome> {
    if check_dotdot_boundary_lockfree(
        mounts,
        pin,
        root,
        start,
        flags,
        cur,
        mount_stamp,
        extra_fs_stamps,
    )? {
        return Ok(());
    }

    // Cross backwards out of mount root(s) to parent mountpoint (handling stacked mounts).
    while cur.dentry == cur.mount_meta.root_dentry && cur.mount_meta.parent_mount.is_valid() {
        if check_dotdot_boundary_lockfree(
            mounts,
            pin,
            root,
            start,
            flags,
            cur,
            mount_stamp,
            extra_fs_stamps,
        )? {
            return Ok(());
        }
        let parent_mount = cur.mount_meta.parent_mount;
        let mp_dentry = cur.mount_meta.mountpoint_dentry;
        if !validate_cursor_seq(cur, pin)
            || !mounts.mount_seq.read_validate(mount_stamp)
            || !record_or_validate_fs(extra_fs_stamps, &cur.fs, cur.rename_stamp)
        {
            return Err(LockfreeWalkOutcome::Retry);
        }
        let Some(mut next_cur) =
            load_lockfree_cursor(mounts, thread, pin, parent_mount, mp_dentry, mount_stamp)
        else {
            return Err(LockfreeWalkOutcome::Retry);
        };
        if !adopt_existing_fs_stamp(extra_fs_stamps, &mut next_cur) {
            return Err(LockfreeWalkOutcome::Retry);
        }
        *cur = next_cur;
    }

    // ALWAYS re-check SCOPED_BENEATH, SCOPED_IN_ROOT, and root clamp AFTER climbing
    // out of mount root(s) so landing on a mountpoint `start` cannot escape via `..`!
    if check_dotdot_boundary_lockfree(
        mounts,
        pin,
        root,
        start,
        flags,
        cur,
        mount_stamp,
        extra_fs_stamps,
    )? {
        return Ok(());
    }

    // Step to parent inside `cur.fs`, validating rename_seq at EVERY `..` (Hazard O:D2.3).
    let Some(cur_slot) = cur.fs.dentries.resolve(pin, cur.dentry) else {
        return Err(LockfreeWalkOutcome::Retry);
    };
    let parent_h = cur
        .fs
        .dentry_cold
        .get_slot(cur_slot)
        .parent
        .load(Ordering::Relaxed);
    if !parent_h.is_valid() {
        // At filesystem root with no parent mount -> validate all stamps first.
        if !validate_all_stamps(mounts, pin, cur, mount_stamp, extra_fs_stamps) {
            return Err(LockfreeWalkOutcome::Retry);
        }
        if flags.contains(LookupFlags::SCOPED_BENEATH) {
            return Err(LockfreeWalkOutcome::Done(Err(Errno::EXDEV)));
        }
        return Ok(());
    }

    let Some(parent_slot) = cur.fs.dentries.resolve(pin, parent_h) else {
        return Err(LockfreeWalkOutcome::Retry);
    };
    let Some(parent_seq) = cur.fs.dentry_seq.get_slot(parent_slot).try_read_begin() else {
        return Err(LockfreeWalkOutcome::Retry);
    };
    let parent_inode = cur
        .fs
        .dentry_cold
        .get_slot(parent_slot)
        .inode
        .load(Ordering::Relaxed);

    if !cur
        .fs
        .dentry_seq
        .get_slot(cur_slot)
        .read_validate(cur.dentry_seq)
        || !cur
            .fs
            .dentry_seq
            .get_slot(parent_slot)
            .read_validate(parent_seq)
        || !cur.fs.rename_seq.read_validate(cur.rename_stamp)
        || !mounts.mount_seq.read_validate(mount_stamp)
        || !extra_fs_stamps
            .iter()
            .all(|(f, st)| f.rename_seq.read_validate(*st))
    {
        return Err(LockfreeWalkOutcome::Retry);
    }

    cur.dentry = parent_h;
    cur.inode = parent_inode;
    cur.dentry_seq = parent_seq;
    Ok(())
}
