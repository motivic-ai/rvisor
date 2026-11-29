//! Local advisory byte-range lock table for exclusive-leased volume files (`B:F14.2`, `B:F14.5`).
//!
//! Locks are keyed by an opaque `owner: LockOwner` supplied by warden VFS so both POSIX
//! process-owned locks (`fcntl(F_SETLK)`) and OFD/`flock` open-file locks are supported
//! without baking Linux process semantics into the volume client.
//!
//! Implements full Linux byte-range conflict detection, splitting, upgrading/downgrading,
//! and adjacent same-kind coalescing.

use std::collections::BTreeMap;

use crate::proto::{ByteRangeLock, LockKind, LockOwner, LockResult};

/// Inclusive byte interval `[lo, hi]` held under a `Shared` or `Exclusive` lock.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct LockInterval {
    lo: u64,
    hi: u64,
    kind: LockKind,
}

impl LockInterval {
    fn from_start_len(start: u64, len: u64, kind: LockKind) -> Self {
        let hi = if len == 0 {
            u64::MAX
        } else {
            start.saturating_add(len - 1)
        };
        Self {
            lo: start,
            hi,
            kind,
        }
    }

    fn to_wire(self, owner: LockOwner) -> ByteRangeLock {
        let len = if self.hi == u64::MAX {
            0
        } else {
            (self.hi - self.lo) + 1
        };
        ByteRangeLock {
            owner,
            kind: self.kind,
            start: self.lo,
            len,
        }
    }

    const fn overlaps(self, lo: u64, hi: u64) -> bool {
        self.lo <= hi && lo <= self.hi
    }
}

/// Per-inode advisory byte-range lock table executed 100% locally while holding an
/// `Exclusive` file lease, and handed over to the volume service on recall.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalLockTable {
    by_owner: BTreeMap<LockOwner, Vec<LockInterval>>,
}

impl LocalLockTable {
    /// Create an empty local lock table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if no byte-range locks are currently held by any owner.
    pub fn is_empty(&self) -> bool {
        self.by_owner.is_empty()
    }

    /// Total number of coalesced lock ranges currently held across all owners.
    pub fn lock_count(&self) -> usize {
        self.by_owner.values().map(Vec::len).sum()
    }

    /// Returns `true` if `owner` holds at least one lock range.
    pub fn has_locks_for_owner(&self, owner: LockOwner) -> bool {
        self.by_owner
            .get(&owner)
            .is_some_and(|intervals| !intervals.is_empty())
    }

    /// Acquire, upgrade, downgrade, or release an advisory byte-range lock for `owner`.
    ///
    /// - `len == 0` denotes "to EOF" (`[start, u64::MAX]`).
    /// - Two locks from the same `owner` never conflict (supports upgrades, downgrades,
    ///   splits, and coalescing).
    /// - Locks from distinct owners conflict iff their byte ranges overlap and at least
    ///   one lock is [`LockKind::Exclusive`].
    pub fn lock(&mut self, owner: LockOwner, kind: LockKind, start: u64, len: u64) -> LockResult {
        if kind == LockKind::Unlock {
            self.unlock(owner, start, len);
            return LockResult::Acquired;
        }

        let target = LockInterval::from_start_len(start, len, kind);

        // Check conflicts against all other owners.
        for (&other_owner, intervals) in &self.by_owner {
            if other_owner == owner {
                continue;
            }
            for &iv in intervals {
                if iv.overlaps(target.lo, target.hi)
                    && (kind == LockKind::Exclusive || iv.kind == LockKind::Exclusive)
                {
                    return LockResult::Contended;
                }
            }
        }

        // Apply replacement onto `owner`'s intervals: punch out [lo, hi], insert, sort, coalesce.
        let entry = self.by_owner.entry(owner).or_default();
        let mut updated = Vec::with_capacity(entry.len() + 2);
        for iv in entry.drain(..) {
            if !iv.overlaps(target.lo, target.hi) {
                updated.push(iv);
            } else {
                if iv.lo < target.lo {
                    updated.push(LockInterval {
                        lo: iv.lo,
                        hi: target.lo - 1,
                        kind: iv.kind,
                    });
                }
                if iv.hi > target.hi {
                    updated.push(LockInterval {
                        lo: target.hi + 1,
                        hi: iv.hi,
                        kind: iv.kind,
                    });
                }
            }
        }
        updated.push(target);
        updated.sort_by_key(|iv| iv.lo);

        // Coalesce adjacent or overlapping intervals of the same lock kind.
        let mut coalesced: Vec<LockInterval> = Vec::with_capacity(updated.len());
        for iv in updated {
            if let Some(last) = coalesced.last_mut()
                && last.kind == iv.kind
                && last.hi.saturating_add(1) >= iv.lo
            {
                if iv.hi > last.hi {
                    last.hi = iv.hi;
                }
                continue;
            }
            coalesced.push(iv);
        }

        *entry = coalesced;
        LockResult::Acquired
    }

    /// Release all byte ranges owned by `owner` overlapping `[start, start + len)`
    /// (`len == 0` means to EOF), splitting any partially covered ranges.
    ///
    /// Returns `true` if any existing lock of `owner` was modified or removed.
    pub fn unlock(&mut self, owner: LockOwner, start: u64, len: u64) -> bool {
        let Some(intervals) = self.by_owner.get_mut(&owner) else {
            return false;
        };
        let target = LockInterval::from_start_len(start, len, LockKind::Unlock);
        let mut changed = false;
        let mut updated = Vec::with_capacity(intervals.len() + 1);
        for iv in intervals.drain(..) {
            if !iv.overlaps(target.lo, target.hi) {
                updated.push(iv);
            } else {
                changed = true;
                if iv.lo < target.lo {
                    updated.push(LockInterval {
                        lo: iv.lo,
                        hi: target.lo - 1,
                        kind: iv.kind,
                    });
                }
                if iv.hi > target.hi {
                    updated.push(LockInterval {
                        lo: target.hi + 1,
                        hi: iv.hi,
                        kind: iv.kind,
                    });
                }
            }
        }
        if updated.is_empty() {
            self.by_owner.remove(&owner);
        } else {
            *intervals = updated;
        }
        changed
    }

    /// Release every lock held by `owner` (used on POSIX process close semantics).
    pub fn unlock_all_for_owner(&mut self, owner: LockOwner) -> bool {
        self.by_owner.remove(&owner).is_some()
    }

    /// Export all active locks in wire format for `HandoverLocks` on lease recall or snapshot.
    pub fn export_locks(&self) -> Vec<ByteRangeLock> {
        let mut out = Vec::with_capacity(self.lock_count());
        for (&owner, intervals) in &self.by_owner {
            for &iv in intervals {
                out.push(iv.to_wire(owner));
            }
        }
        out
    }

    /// Export active locks for a specific `owner`.
    pub fn locks_for_owner(&self, owner: LockOwner) -> Vec<ByteRangeLock> {
        self.by_owner
            .get(&owner)
            .map(|ivs| ivs.iter().map(|iv| iv.to_wire(owner)).collect())
            .unwrap_or_default()
    }

    /// Restore previously exported locks (for resume restore).
    pub fn import_locks(&mut self, locks: &[ByteRangeLock]) {
        self.by_owner.clear();
        for l in locks {
            let _ = self.lock(l.owner, l.kind, l.start, l.len);
        }
    }

    /// Clear all local locks (called after `HandoverLocks` succeeds on recall).
    pub fn clear(&mut self) {
        self.by_owner.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_split_coalesce_and_upgrade_downgrade() {
        let mut tbl = LocalLockTable::new();

        // Shared locks from two distinct owners overlap without conflict.
        assert_eq!(tbl.lock(1, LockKind::Shared, 0, 100), LockResult::Acquired);
        assert_eq!(tbl.lock(2, LockKind::Shared, 50, 100), LockResult::Acquired);

        // Exclusive lock by owner 1 conflicts with owner 2 on [50..150).
        assert_eq!(
            tbl.lock(1, LockKind::Exclusive, 40, 20),
            LockResult::Contended
        );
        // Exclusive lock by owner 1 on [0..50) succeeds (no overlap with owner 2).
        assert_eq!(
            tbl.lock(1, LockKind::Exclusive, 0, 50),
            LockResult::Acquired
        );
        assert_eq!(
            tbl.locks_for_owner(1),
            vec![
                ByteRangeLock {
                    owner: 1,
                    kind: LockKind::Exclusive,
                    start: 0,
                    len: 50,
                },
                ByteRangeLock {
                    owner: 1,
                    kind: LockKind::Shared,
                    start: 50,
                    len: 50,
                },
            ]
        );

        // Owner 2 unlocks [70..90), splitting [50..150) into [50..70) and [90..150).
        assert!(tbl.unlock(2, 70, 20));
        assert_eq!(
            tbl.locks_for_owner(2),
            vec![
                ByteRangeLock {
                    owner: 2,
                    kind: LockKind::Shared,
                    start: 50,
                    len: 20,
                },
                ByteRangeLock {
                    owner: 2,
                    kind: LockKind::Shared,
                    start: 90,
                    len: 60,
                },
            ]
        );

        // Re-locking [70..90) coalesces owner 2 back into [50..150).
        assert_eq!(tbl.lock(2, LockKind::Shared, 70, 20), LockResult::Acquired);
        assert_eq!(
            tbl.locks_for_owner(2),
            vec![ByteRangeLock {
                owner: 2,
                kind: LockKind::Shared,
                start: 50,
                len: 100,
            }]
        );

        // Unlocking to EOF (len = 0) from offset 100 trims [50..150) to [50..100).
        assert!(tbl.unlock(2, 100, 0));
        assert_eq!(
            tbl.locks_for_owner(2),
            vec![ByteRangeLock {
                owner: 2,
                kind: LockKind::Shared,
                start: 50,
                len: 50,
            }]
        );

        // EOF lock by owner 1 from 100..EOF succeeds.
        assert_eq!(
            tbl.lock(1, LockKind::Exclusive, 100, 0),
            LockResult::Acquired
        );
        assert_eq!(
            tbl.lock(2, LockKind::Shared, 9999, 1),
            LockResult::Contended
        );
    }
}
