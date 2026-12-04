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
//!   [`pinned::lookup_path_pinned`], which pins each component in turn and never holds a
//!   `DentryRow` lock across a filesystem boundary.

mod lockfree;
mod pinned;

use core::ops::{BitOr, BitOrAssign};
use core::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_table::RegisteredThread;

use crate::abi::{NAME_MAX, PATH_MAX, is_dir};
use crate::mount::{MountTable, PathHandle, PinnedPath};

use self::lockfree::{LockfreeWalkOutcome, lookup_path_lockfree};
use self::pinned::lookup_path_pinned;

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
    lookup_path_with_cred(
        mounts,
        thread,
        root,
        start,
        path,
        flags,
        crate::perm::DacCred::NO_DAC_CAPS,
        stats,
    )
}

/// Resolve `path` starting from `start` (or `root` if absolute), checking intermediate
/// directory search permissions against `cred` when [`LookupFlags::CHECK_DAC_SEARCH`] is set.
#[allow(clippy::too_many_arguments)]
pub fn lookup_path_with_cred(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    flags: LookupFlags,
    cred: crate::perm::DacCred,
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
    lookup_path_pinned(
        mounts,
        thread,
        effective_root,
        start,
        path,
        effective_flags,
        cred,
    )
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
    lookup_parent_with_cred(
        mounts,
        thread,
        root,
        start,
        path,
        extra_flags,
        crate::perm::DacCred::NO_DAC_CAPS,
        stats,
    )
}

/// Resolve the parent directory and final component name of `path`, checking intermediate
/// and parent directory search permissions against `cred` when
/// [`LookupFlags::CHECK_DAC_SEARCH`] is set.
#[allow(clippy::too_many_arguments)]
pub fn lookup_parent_with_cred(
    mounts: &MountTable,
    thread: &RegisteredThread,
    root: PathHandle,
    start: PathHandle,
    path: &[u8],
    extra_flags: LookupFlags,
    cred: crate::perm::DacCred,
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
        Some(p) => lookup_path_with_cred(
            mounts,
            thread,
            root,
            start,
            p,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR | extra_flags,
            cred,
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
            .and_then(|m| cred.check_inode(m.mode, m.uid, m.gid, crate::perm::MAY_EXEC));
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

pub(super) struct PathStack {
    /// Pending path segments (top of stack is active next).
    frames: Vec<(Vec<u8>, usize)>,
}

impl PathStack {
    pub(super) fn new(initial: &[u8]) -> Self {
        Self {
            frames: vec![(initial.to_vec(), 0)],
        }
    }

    /// Pop the next non-empty path component, plus whether any components remain after it
    /// (or whether a trailing slash followed this component).
    pub(super) fn next_component(&mut self) -> Option<(Vec<u8>, bool)> {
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

    pub(super) fn has_more_components(&self) -> bool {
        for (buf, pos) in &self.frames {
            if buf[*pos..].iter().any(|&b| b != b'/') {
                return true;
            }
        }
        false
    }

    pub(super) fn push_symlink(&mut self, target: Vec<u8>) {
        self.frames.push((target, 0));
    }
}
