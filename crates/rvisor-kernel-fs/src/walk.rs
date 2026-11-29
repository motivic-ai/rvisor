//! Lock-free path walk (`lookup_path`) and pinned fallback walk across mounts and symlinks.
//!
//! # Contract (`design-notes/object-model.md`, Hazards O:D2.1, O:D2.2, O:D2.3, O:D2.5)
//! - Returns ONLY what a pinned walk taking a pin on every component could have returned.
//! - **Zero writes to intermediate directory cache lines:** only the final resolved leaf
//!   dentry (and its mount) is pinned on the lock-free fast path.
//! - `mount_seq` and `rename_seq` are sampled at walk start (and on mount switch).
//! - At each component hop, `child_seq` is sampled BEFORE validating `parent_seq`.
//! - `rename_seq` is validated at every `..` (and during child hash chain scans); scoped
//!   lookups (`SCOPED_BENEATH`, `SCOPED_IN_ROOT`) return `EAGAIN` on a rename/mount race.
//! - `mount_seq` is validated at every mount crossing AND again AFTER taking the final
//!   leaf mount + dentry pins so no pin ever lands on a mount/dentry detached mid-walk.
//! - Symlink resolution enforces Linux `MAXSYMLINKS = 40` -> `ELOOP`.
//! - On any seqlock / race failure (or backing-store cache miss), falls back cleanly to
//!   [`lookup_path_pinned`], which pins each component in turn and never holds a
//!   `DentryRow` lock across a filesystem boundary.

use core::ops::{BitOr, BitOrAssign};
use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, Inode, Mount};
use rvisor_kernel_table::{Handle, OnlinePin, RegisteredThread, SeqStamp};

use crate::abi::{MAXSYMLINKS, NAME_MAX, PATH_MAX, is_dir, is_symlink};
use crate::fs::{
    DENTRY_FLAG_DEAD, DENTRY_FLAG_MOUNTPOINT, DENTRY_FLAG_UNLINKED, Filesystem, LockfreeChildLookup,
};
use crate::mount::{MountMeta, MountTable, PathHandle, PinnedPath};

/// Maximum lock-free retries before falling back to pinned/locked walk.
const MAX_LOCKFREE_ATTEMPTS: usize = 2;

/// Flags governing path resolution behavior.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct LookupFlags(pub u32);

impl LookupFlags {
    pub const EMPTY: Self = Self(0);
    /// Follow a symlink if it is the final component of the path.
    pub const FOLLOW_LAST_SYMLINK: Self = Self(1 << 0);
    /// Require the resolved leaf to be a directory (else `ENOTDIR`).
    pub const MUST_BE_DIR: Self = Self(1 << 1);
    /// `RESOLVE_BENEATH`: forbid stepping above the starting directory or absolute symlinks.
    pub const SCOPED_BENEATH: Self = Self(1 << 2);
    /// `RESOLVE_IN_ROOT`: clamp `/` and `..` to the starting root; return `EAGAIN` on race.
    pub const SCOPED_IN_ROOT: Self = Self(1 << 3);

    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn is_scoped(self) -> bool {
        self.contains(Self::SCOPED_BENEATH) || self.contains(Self::SCOPED_IN_ROOT)
    }
}

impl BitOr for LookupFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for LookupFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Resolved parent directory + final component name (for `open(O_CREAT)`, `mkdir`,
/// `unlink`, `rmdir`, `rename`, `symlink`, `link`).
pub struct ResolvedParent {
    pub parent: PinnedPath,
    pub name: Vec<u8>,
    pub trailing_slash: bool,
}

/// Diagnostic counters tracking lock-free vs pinned fallback walks.
#[derive(Debug, Default)]
pub struct WalkStats {
    pub lockfree_succeeded: AtomicU64,
    pub fallback_executed: AtomicU64,
}

impl WalkStats {
    pub fn snapshot(&self) -> (u64, u64) {
        (
            self.lockfree_succeeded.load(Ordering::Relaxed),
            self.fallback_executed.load(Ordering::Relaxed),
        )
    }
}

/// Resolve `path` starting from `start` (or `root` if absolute), returning a [`PinnedPath`].
pub fn lookup_path(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    flags: LookupFlags,
    stats: Option<&WalkStats>,
) -> Result<PinnedPath, Errno> {
    validate_raw_path(path)?;

    let effective_root = if flags.contains(LookupFlags::SCOPED_IN_ROOT) {
        start
    } else {
        root
    };
    let trailing_slash = path.ends_with(b"/");
    let effective_flags = if trailing_slash {
        flags | LookupFlags::MUST_BE_DIR | LookupFlags::FOLLOW_LAST_SYMLINK
    } else {
        flags
    };

    for _attempt in 0..MAX_LOCKFREE_ATTEMPTS {
        match lookup_path_lockfree(mounts, thread, effective_root, start, path, effective_flags) {
            LockfreeWalkOutcome::Done(res) => {
                if let Some(st) = stats {
                    st.lockfree_succeeded.fetch_add(1, Ordering::Relaxed);
                }
                return res;
            }
            LockfreeWalkOutcome::Retry => {
                if effective_flags.is_scoped() {
                    return Err(Errno::EAGAIN);
                }
            }
            LockfreeWalkOutcome::NeedFallback => {
                break;
            }
        }
    }

    if let Some(st) = stats {
        st.fallback_executed.fetch_add(1, Ordering::Relaxed);
    }
    lookup_path_pinned(mounts, thread, effective_root, start, path, effective_flags)
}

/// Resolve the parent directory and final component name of `path`.
pub fn lookup_parent(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    stats: Option<&WalkStats>,
) -> Result<ResolvedParent, Errno> {
    validate_raw_path(path)?;
    let trailing_slash = path.ends_with(b"/");
    let trimmed = trim_trailing_slashes(path);
    if trimmed.is_empty() {
        // Path was "/" or "///": root has no parent component to create/unlink.
        return Err(Errno::EBUSY);
    }

    let (parent_slice, name_slice) = match trimmed.iter().rposition(|&b| b == b'/') {
        Some(pos) => {
            let p = if pos == 0 { &b"/"[..] } else { &trimmed[..pos] };
            (Some(p), &trimmed[pos + 1..])
        }
        None => (None, trimmed),
    };

    if name_slice.is_empty() {
        return Err(Errno::ENOENT);
    }
    if name_slice.len() > NAME_MAX {
        return Err(Errno::ENAMETOOLONG);
    }

    let parent = match parent_slice {
        Some(p) => lookup_path(
            mounts,
            thread,
            root,
            start,
            p,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
            stats,
        )?,
        None => {
            let pinned = mounts.pin_path(thread, start).ok_or(Errno::ENOENT)?;
            let fs = mounts
                .get_fs_for_thread(thread, pinned.mount)
                .ok_or(Errno::ENOENT)?;
            let is_directory = {
                let pin = thread.pin();
                fs.inode_mode_lockfree(&pin, pinned.inode)
                    .is_some_and(is_dir)
            };
            if !is_directory {
                mounts.unpin_path(thread, pinned);
                return Err(Errno::ENOTDIR);
            }
            pinned
        }
    };

    Ok(ResolvedParent {
        parent,
        name: name_slice.to_vec(),
        trailing_slash,
    })
}

#[inline]
fn validate_raw_path(path: &[u8]) -> Result<(), Errno> {
    if path.is_empty() {
        return Err(Errno::ENOENT);
    }
    if path.len() > PATH_MAX {
        return Err(Errno::ENAMETOOLONG);
    }
    if path.contains(&0) {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

#[inline]
fn trim_trailing_slashes(mut path: &[u8]) -> &[u8] {
    while let Some((&b'/', rest)) = path.split_last() {
        path = rest;
    }
    path
}

// ---------------------------------------------------------------------------
// Path component cursor with symlink expansion stack
// ---------------------------------------------------------------------------

struct PathStack {
    /// Pending path segments (top of stack is active next).
    frames: Vec<(Vec<u8>, usize)>,
}

impl PathStack {
    fn new(initial: &[u8]) -> Self {
        Self {
            frames: vec![(initial.to_vec(), 0)],
        }
    }

    /// Pop the next non-empty path component, plus whether any components remain after it
    /// (or whether a trailing slash followed this component).
    fn next_component(&mut self) -> Option<(Vec<u8>, bool)> {
        while let Some((buf, pos)) = self.frames.last_mut() {
            while *pos < buf.len() && buf[*pos] == b'/' {
                *pos += 1;
            }
            if *pos >= buf.len() {
                self.frames.pop();
                continue;
            }
            let start = *pos;
            while *pos < buf.len() && buf[*pos] != b'/' {
                *pos += 1;
            }
            let comp = buf[start..*pos].to_vec();

            // Check if there are trailing slashes or more components in this or lower frames.
            let mut look = *pos;
            let had_slash_after = look < buf.len() && buf[look] == b'/';
            while look < buf.len() && buf[look] == b'/' {
                look += 1;
            }
            let more_in_this = look < buf.len();
            if !more_in_this {
                // Consume trailing slashes on this frame.
                *pos = buf.len();
                self.frames.pop();
            }
            let more_below = self.has_more_components();
            let has_more_or_slash = more_in_this || more_below || had_slash_after;
            return Some((comp, has_more_or_slash));
        }
        None
    }

    fn has_more_components(&self) -> bool {
        for (buf, pos) in &self.frames {
            if buf[*pos..].iter().any(|&b| b != b'/') {
                return true;
            }
        }
        false
    }

    fn push_symlink(&mut self, target: Vec<u8>) {
        self.frames.push((target, 0));
    }
}

// ---------------------------------------------------------------------------
// 1. Lock-free path walk fast path
// ---------------------------------------------------------------------------

enum LockfreeWalkOutcome {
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
) -> Option<LockfreeCursor> {
    let mount_meta = mounts.meta_lockfree(pin, mount)?;
    let fs = mounts.get_fs_by_slot(thread, mount_meta.fs_slot)?;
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

fn lookup_path_lockfree(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    flags: LookupFlags,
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

    let Some(mut cur) = load_lockfree_cursor(mounts, thread, &pin, init.mount, init.dentry) else {
        return LockfreeWalkOutcome::Retry;
    };

    // Descend across any mount stacked directly on the starting dentry if absolute root.
    if let Err(outcome) = follow_mounts_lockfree(mounts, thread, &pin, &mut cur, mount_stamp) {
        return outcome;
    }

    let mut stack = PathStack::new(path);
    let mut symlink_depth = 0usize;

    while let Some((comp, has_more_or_slash)) = stack.next_component() {
        if comp.len() > NAME_MAX {
            return LockfreeWalkOutcome::Done(Err(Errno::ENAMETOOLONG));
        }

        // Verify current position is a directory before traversing into comp.
        let Some(cur_mode) = cur.fs.inode_mode_lockfree(&pin, cur.inode) else {
            return LockfreeWalkOutcome::Retry;
        };
        if !validate_cursor_seq(&cur, &pin) {
            return LockfreeWalkOutcome::Retry;
        }
        if !is_dir(cur_mode) {
            return LockfreeWalkOutcome::Done(Err(Errno::ENOTDIR));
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
            ) {
                return outcome;
            }
            continue;
        }

        // Normal component lookup via per-FS ChainedHashTable.
        let child_res = cur
            .fs
            .lookup_child_lockfree(&pin, cur.dentry, &comp, cur.rename_stamp);
        let (child_dentry, child_seq) = match child_res {
            LockfreeChildLookup::Found { dentry, seq_stamp } => (dentry, seq_stamp),
            LockfreeChildLookup::Retry => return LockfreeWalkOutcome::Retry,
            LockfreeChildLookup::NotFound => {
                // Re-validate parent_seq and rename_seq before trusting ENOENT.
                if !validate_cursor_seq(&cur, &pin)
                    || !cur.fs.rename_seq.read_validate(cur.rename_stamp)
                {
                    return LockfreeWalkOutcome::Retry;
                }
                if cur.fs.has_backing() {
                    // Backing store might materialize this entry under lock.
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

        // Save parent position in case `child` is a relative symlink.
        let parent_mount = cur.mount;
        let parent_dentry = cur.dentry;

        // Advance cursor to child.
        cur.dentry = child_dentry;
        cur.inode = child_inode;
        cur.dentry_seq = child_seq;

        // Cross forward into any mounted filesystem(s) attached on `child`.
        if (child_pin_word & DENTRY_FLAG_MOUNTPOINT) != 0
            && let Err(outcome) =
                follow_mounts_lockfree(mounts, thread, &pin, &mut cur, mount_stamp)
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
                symlink_depth += 1;
                if symlink_depth > MAXSYMLINKS {
                    return LockfreeWalkOutcome::Done(Err(Errno::ELOOP));
                }
                let Some(target) = cur.fs.readlink_lockfree(&pin, cur.inode) else {
                    return LockfreeWalkOutcome::Retry;
                };
                if !validate_cursor_seq(&cur, &pin) {
                    return LockfreeWalkOutcome::Retry;
                }
                if target.is_empty() {
                    return LockfreeWalkOutcome::Done(Err(Errno::ENOENT));
                }
                if target[0] == b'/' {
                    if flags.contains(LookupFlags::SCOPED_BENEATH) {
                        return LockfreeWalkOutcome::Done(Err(Errno::EXDEV));
                    }
                    let Some(next_cur) =
                        load_lockfree_cursor(mounts, thread, &pin, root.mount, root.dentry)
                    else {
                        return LockfreeWalkOutcome::Retry;
                    };
                    cur = next_cur;
                    if let Err(outcome) =
                        follow_mounts_lockfree(mounts, thread, &pin, &mut cur, mount_stamp)
                    {
                        return outcome;
                    }
                } else {
                    // Relative symlink resolves from its parent directory.
                    let Some(next_cur) =
                        load_lockfree_cursor(mounts, thread, &pin, parent_mount, parent_dentry)
                    else {
                        return LockfreeWalkOutcome::Retry;
                    };
                    cur = next_cur;
                }
                stack.push_symlink(target);
            }
        }
    }

    // Final leaf checks & leaf-only atomic pin (ZERO writes to intermediate directories!).
    if !validate_cursor_seq(&cur, &pin)
        || !cur.fs.rename_seq.read_validate(cur.rename_stamp)
        || !mounts.mount_seq.read_validate(mount_stamp)
    {
        return LockfreeWalkOutcome::Retry;
    }

    if flags.contains(LookupFlags::MUST_BE_DIR) {
        let Some(mode) = cur.fs.inode_mode_lockfree(&pin, cur.inode) else {
            return LockfreeWalkOutcome::Retry;
        };
        if !validate_cursor_seq(&cur, &pin) {
            return LockfreeWalkOutcome::Retry;
        }
        if !is_dir(mode) {
            return LockfreeWalkOutcome::Done(Err(Errno::ENOTDIR));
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

    if !mounts.mount_seq.read_validate(mount_stamp)
        || !validate_cursor_seq(&cur, &pin)
        || !cur.fs.rename_seq.read_validate(cur.rename_stamp)
    {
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
        if !mounts.mount_seq.read_validate(mount_stamp) {
            return Err(LockfreeWalkOutcome::Retry);
        }
        let Some(next_cur) =
            load_lockfree_cursor(mounts, thread, pin, child_mount, child_meta.root_dentry)
        else {
            return Err(LockfreeWalkOutcome::Retry);
        };
        *cur = next_cur;
    }
    Err(LockfreeWalkOutcome::Retry)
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
) -> Result<(), LockfreeWalkOutcome> {
    if cur.mount == root.mount && cur.dentry == root.dentry {
        if flags.contains(LookupFlags::SCOPED_BENEATH) {
            return Err(LockfreeWalkOutcome::Done(Err(Errno::EXDEV)));
        }
        return Ok(());
    }
    if flags.contains(LookupFlags::SCOPED_BENEATH)
        && cur.mount == start.mount
        && cur.dentry == start.dentry
    {
        return Err(LockfreeWalkOutcome::Done(Err(Errno::EXDEV)));
    }

    // Cross backwards out of mount root(s) to parent mountpoint (handling stacked mounts).
    while cur.dentry == cur.mount_meta.root_dentry && cur.mount_meta.parent_mount.is_valid() {
        if cur.mount == root.mount && cur.dentry == root.dentry {
            return Ok(());
        }
        if flags.contains(LookupFlags::SCOPED_BENEATH)
            && cur.mount == start.mount
            && cur.dentry == start.dentry
        {
            return Err(LockfreeWalkOutcome::Done(Err(Errno::EXDEV)));
        }
        let parent_mount = cur.mount_meta.parent_mount;
        let mp_dentry = cur.mount_meta.mountpoint_dentry;
        if !mounts.mount_seq.read_validate(mount_stamp) {
            return Err(LockfreeWalkOutcome::Retry);
        }
        let Some(next_cur) = load_lockfree_cursor(mounts, thread, pin, parent_mount, mp_dentry)
        else {
            return Err(LockfreeWalkOutcome::Retry);
        };
        *cur = next_cur;
    }

    // Re-check root clamp after crossing mount root.
    if cur.mount == root.mount && cur.dentry == root.dentry {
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
        // At filesystem root with no parent mount -> stay put.
        if !cur
            .fs
            .dentry_seq
            .get_slot(cur_slot)
            .read_validate(cur.dentry_seq)
            || !cur.fs.rename_seq.read_validate(cur.rename_stamp)
        {
            return Err(LockfreeWalkOutcome::Retry);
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
    {
        return Err(LockfreeWalkOutcome::Retry);
    }

    cur.dentry = parent_h;
    cur.inode = parent_inode;
    cur.dentry_seq = parent_seq;
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. Pinned / locked fallback walk (never holds tree locks across mounts)
// ---------------------------------------------------------------------------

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

fn follow_mounts_pinned(
    mounts: &MountTable,
    thread: &RegisteredThread,
    cur: &mut PinnedCursor,
) -> Result<(), Errno> {
    for _ in 0..64 {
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
                let old = core::mem::replace(cur, next);
                old.release(mounts, thread);
            }
            None => return Ok(()),
        }
    }
    Err(Errno::ELOOP)
}

fn step_dotdot_pinned(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    flags: LookupFlags,
    cur: &mut PinnedCursor,
) -> Result<(), Errno> {
    if cur.mount == root.mount && cur.dentry == root.dentry {
        if flags.contains(LookupFlags::SCOPED_BENEATH) {
            return Err(Errno::EXDEV);
        }
        return Ok(());
    }
    if flags.contains(LookupFlags::SCOPED_BENEATH)
        && cur.mount == start.mount
        && cur.dentry == start.dentry
    {
        return Err(Errno::EXDEV);
    }

    // Climb out of mount roots under MountTable read lock (never holding DentryRow lock).
    loop {
        if cur.mount == root.mount && cur.dentry == root.dentry {
            return Ok(());
        }
        if flags.contains(LookupFlags::SCOPED_BENEATH)
            && cur.mount == start.mount
            && cur.dentry == start.dentry
        {
            return Err(Errno::EXDEV);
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
                let old = core::mem::replace(cur, next);
                old.release(mounts, thread);
            }
            None => break,
        }
    }

    if cur.mount == root.mount && cur.dentry == root.dentry {
        return Ok(());
    }

    // Step to parent within `cur.fs` under shared `FsRename` lock so parent pointer is stable.
    let parent_opt = {
        let _rguard = cur.fs.rename_lock.read();
        let pin = thread.pin();
        let parent_h = cur
            .fs
            .dentry_cold
            .get(&pin, &cur.fs.dentries, cur.dentry)
            .ok_or(Errno::ENOENT)?
            .parent
            .load(Ordering::Acquire);
        if !parent_h.is_valid() {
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
    Ok(())
}

fn lookup_path_pinned(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    flags: LookupFlags,
) -> Result<PinnedPath, Errno> {
    let is_abs = path[0] == b'/';
    if is_abs && flags.contains(LookupFlags::SCOPED_BENEATH) {
        return Err(Errno::EXDEV);
    }
    let init = if is_abs { root } else { start };
    let mut cur = pin_cursor(mounts, thread, init.mount, init.dentry)?;
    if let Err(e) = follow_mounts_pinned(mounts, thread, &mut cur) {
        cur.release(mounts, thread);
        return Err(e);
    }

    let mut stack = PathStack::new(path);
    let mut symlink_depth = 0usize;

    while let Some((comp, has_more_or_slash)) = stack.next_component() {
        if comp.len() > NAME_MAX {
            cur.release(mounts, thread);
            return Err(Errno::ENAMETOOLONG);
        }

        let is_cur_dir = {
            let pin = thread.pin();
            cur.fs
                .inode_mode_lockfree(&pin, cur.inode)
                .is_some_and(is_dir)
        };
        if !is_cur_dir {
            cur.release(mounts, thread);
            return Err(Errno::ENOTDIR);
        }

        if comp == b"." {
            continue;
        }
        if comp == b".." {
            if let Err(e) = step_dotdot_pinned(mounts, thread, root, start, flags, &mut cur) {
                cur.release(mounts, thread);
                return Err(e);
            }
            continue;
        }

        // Look up & pin child under DentryRow lock (materializing from backing if configured).
        let child_dentry = match cur.fs.lookup_child_pinned(thread, cur.dentry, &comp) {
            Ok(h) => h,
            Err(e) => {
                cur.release(mounts, thread);
                return Err(e);
            }
        };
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
                cur.release(mounts, thread);
                return Err(e);
            }
        };

        let old_dentry = core::mem::replace(&mut cur.dentry, child_dentry);
        cur.inode = child_inode;
        cur.fs.unpin_dentry(thread, old_dentry);

        if let Err(e) = follow_mounts_pinned(mounts, thread, &mut cur) {
            parent_saved.release(mounts, thread);
            cur.release(mounts, thread);
            return Err(e);
        }

        let should_follow = has_more_or_slash || flags.contains(LookupFlags::FOLLOW_LAST_SYMLINK);
        let sym_target = if should_follow {
            let pin = thread.pin();
            if cur
                .fs
                .inode_mode_lockfree(&pin, cur.inode)
                .is_some_and(is_symlink)
            {
                cur.fs.readlink_lockfree(&pin, cur.inode)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(target) = sym_target {
            symlink_depth += 1;
            if symlink_depth > MAXSYMLINKS {
                parent_saved.release(mounts, thread);
                cur.release(mounts, thread);
                return Err(Errno::ELOOP);
            }
            if target.is_empty() {
                parent_saved.release(mounts, thread);
                cur.release(mounts, thread);
                return Err(Errno::ENOENT);
            }
            if target[0] == b'/' {
                parent_saved.release(mounts, thread);
                if flags.contains(LookupFlags::SCOPED_BENEATH) {
                    cur.release(mounts, thread);
                    return Err(Errno::EXDEV);
                }
                let next = match pin_cursor(mounts, thread, root.mount, root.dentry) {
                    Ok(c) => c,
                    Err(e) => {
                        cur.release(mounts, thread);
                        return Err(e);
                    }
                };
                let old = core::mem::replace(&mut cur, next);
                old.release(mounts, thread);
                if let Err(e) = follow_mounts_pinned(mounts, thread, &mut cur) {
                    cur.release(mounts, thread);
                    return Err(e);
                }
            } else {
                let old = core::mem::replace(&mut cur, parent_saved);
                old.release(mounts, thread);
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
            cur.release(mounts, thread);
            return Err(Errno::ENOTDIR);
        }
    }

    Ok(PinnedPath {
        mount: cur.mount,
        dentry: cur.dentry,
        inode: cur.inode,
    })
}
