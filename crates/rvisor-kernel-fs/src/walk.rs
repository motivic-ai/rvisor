//! Lock-free path walk (`lookup_path`) and pinned fallback walk across mounts and symlinks.
//!
//! # Contract (Hazards O:D2.1, O:D2.2, O:D2.3, O:D2.5)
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
use crate::fs::MagicLink;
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
    /// Enforce DAC directory search (`MAY_EXEC`) on every traversed directory (caller
    /// lacks both `CAP_DAC_OVERRIDE` and `CAP_DAC_READ_SEARCH`).
    pub const CHECK_DAC_SEARCH: Self = Self(1 << 4);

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

    if !effective_flags.contains(LookupFlags::CHECK_DAC_SEARCH) {
        for _attempt in 0..MAX_LOCKFREE_ATTEMPTS {
            match lookup_path_lockfree(mounts, thread, effective_root, start, path, effective_flags)
            {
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
    lookup_parent_with_flags(mounts, thread, root, start, path, LookupFlags::EMPTY, stats)
}

/// Resolve the parent directory and final component name of `path`, propagating
/// `extra_flags` (such as [`LookupFlags::CHECK_DAC_SEARCH`]) to the directory walk
/// and checking search permission on the resolved parent directory itself.
pub fn lookup_parent_with_flags(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    extra_flags: LookupFlags,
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
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR | extra_flags,
            stats,
        )?,
        None => {
            let pinned = mounts.pin_path(thread, start).ok_or(Errno::ENOENT)?;
            let Some(fs) = mounts.get_fs_for_thread(thread, pinned.mount) else {
                mounts.unpin_path(thread, pinned);
                return Err(Errno::ENOENT);
            };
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

    if extra_flags.contains(LookupFlags::CHECK_DAC_SEARCH) {
        let ok = mounts
            .get_fs_for_thread(thread, parent.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.read_inode_meta(parent.inode))
            .and_then(|m| {
                crate::perm::DacCred::NO_DAC_CAPS.check_inode(
                    m.mode,
                    m.uid,
                    m.gid,
                    crate::perm::MAY_EXEC,
                )
            });
        if let Err(e) = ok {
            mounts.unpin_path(thread, parent);
            return Err(e);
        }
    }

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

fn lookup_path_lockfree(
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

fn lookup_path_pinned(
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
