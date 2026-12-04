use super::budget::EvictionReport;
use super::{
    DENTRY_FLAG_DEAD, DENTRY_FLAG_EVICTABLE, DENTRY_FLAG_LRU_REF, DENTRY_FLAG_MOUNTPOINT,
    DENTRY_FLAG_PINNED_ROOT, DENTRY_PIN_MASK, DIR_STATE_DEAD, DIR_STATE_PENDING_MASK, Filesystem,
};
use crate::name::hash_parent_name;
use core::sync::atomic::Ordering;
use rvisor_kernel_core::kind::{Dentry, FrozenStr, Inode};
use rvisor_kernel_table::{Handle, RegisteredThread};

impl Filesystem {
    // -----------------------------------------------------------------------
    // Clock-sweep Dentry Evictor & Memory Reclamation (Hazard O:D2.5 & A:F5.3)
    // -----------------------------------------------------------------------

    /// Run a lock-free candidate scan followed by row-locked re-verification and
    /// eviction of up to `max_evict` unpinned, evictable leaf dentries.
    ///
    /// Takes NO cache-wide LRU lock on hot paths (Hazard O:D2.5). Drops all locks
    /// before freeing rows via `Table::free`.
    pub fn evict_unpinned(&self, thread: &RegisteredThread, max_evict: usize) -> EvictionReport {
        let mut report = EvictionReport {
            bytes_before: self.table_bytes(),
            ..EvictionReport::default()
        };
        if max_evict == 0 {
            report.bytes_after = report.bytes_before;
            return report;
        }

        // Phase 1: Collect live dentry handles without holding any DentryRow locks.
        let mut live: Vec<Handle<Dentry>> = Vec::new();
        self.dentries.for_each_live(|h| live.push(h));
        if live.is_empty() {
            report.bytes_after = report.bytes_before;
            return report;
        }

        let n = live.len();
        let start = (self.evict_cursor.load(Ordering::Relaxed) as usize) % n;
        let mut candidates: Vec<(Handle<Dentry>, Handle<Dentry>)> = Vec::new();
        let mut scanned = 0usize;

        // Two clock sweeps: first sweep gives recently-referenced entries a second chance
        // by clearing `DENTRY_FLAG_LRU_REF`; second sweep collects remaining unpinned leaves.
        {
            let pin = thread.pin();
            for pass in 0..2 {
                for offset in 0..n {
                    if candidates.len() >= max_evict {
                        break;
                    }
                    scanned += 1;
                    let idx = (start + offset) % n;
                    let h = live[idx];
                    let Some(word) = self.dentry_pin.get(&pin, &self.dentries, h) else {
                        continue;
                    };
                    let w = word.load(Ordering::Acquire);
                    if (w & DENTRY_FLAG_EVICTABLE) == 0
                        || (w & DENTRY_FLAG_DEAD) != 0
                        || (w & DENTRY_FLAG_MOUNTPOINT) != 0
                        || (w & DENTRY_FLAG_PINNED_ROOT) != 0
                    {
                        continue;
                    }
                    if (w & DENTRY_PIN_MASK) != 0 {
                        if pass == 0 {
                            report.skipped_pinned += 1;
                        }
                        continue;
                    }
                    if pass == 0 && (w & DENTRY_FLAG_LRU_REF) != 0 {
                        word.fetch_and(!DENTRY_FLAG_LRU_REF, Ordering::AcqRel);
                        continue;
                    }
                    let Some(cold) = self.dentry_cold.get(&pin, &self.dentries, h) else {
                        continue;
                    };
                    let parent = cold.parent.load(Ordering::Acquire);
                    if !parent.is_valid() || parent == h {
                        continue;
                    }
                    if !candidates.iter().any(|&(_, c)| c == h) {
                        candidates.push((parent, h));
                    }
                }
                if candidates.len() >= max_evict {
                    break;
                }
            }
        }
        self.evict_cursor
            .store(((start + scanned) % n.max(1)) as u32, Ordering::Relaxed);

        // Phase 2: Acquire parent -> child DentryRow locks per candidate, re-verify
        // parent link BEFORE locking child (prevents AB-BA deadlock against concurrent
        // rename/rmdir), leaf emptiness, and atomic unpinned CAS before evicting.
        let mut to_free: Vec<(Handle<Dentry>, Handle<FrozenStr>, Handle<Inode>)> = Vec::new();
        for (parent, child) in candidates {
            if to_free.len() >= max_evict {
                break;
            }
            if child == parent {
                continue;
            }
            let evicted = {
                let Some(mut parent_guard) = self.dentry_lock.write(&self.dentries, parent) else {
                    continue;
                };
                if (parent_guard.read(&self.dir_state).flags & DIR_STATE_PENDING_MASK) != 0 {
                    continue;
                }
                // CRITICAL lock-order validation: while holding `parent_guard`, verify
                // `child` is STILL directly owned by `parent` BEFORE locking `child`.
                // Because moving/detaching `child` from `parent` requires `parent_guard`,
                // this guarantees `parent -> child` strictly obeys global parent-before-child
                // tree ordering and cannot AB-BA deadlock with concurrent `rename`/`rmdir`.
                if self.parent_owner.owner_of(&self.dentries, child) != Some(parent) {
                    continue;
                }
                let Some(mut child_guard) = self
                    .dentry_lock
                    .try_write_child_checked(&self.dentries, &parent_guard, child)
                    .ok()
                    .flatten()
                else {
                    continue;
                };

                // Re-verify child still belongs to `parent` (guards against racing rename).
                let Some(c_cold) = self.dentry_cold.get_guarded(&self.dentries, child) else {
                    continue;
                };
                if c_cold.parent.load(Ordering::Acquire) != parent {
                    continue;
                }
                if child_guard.read(&self.dir_state).mount_refcount > 0 {
                    continue;
                }
                if !child_guard.read(&self.dir_state).children.is_empty() {
                    report.skipped_non_leaf += 1;
                    continue;
                }
                if child_guard.read(&self.dir_state).flags != 0 {
                    continue;
                }

                // Atomic single-word CAS: pin_count == 0 && EVICTABLE && !MOUNTPOINT -> DEAD.
                if !self.try_kill_dentry_if_unpinned(child, true) {
                    report.skipped_pinned += 1;
                    continue;
                }

                let name_h = c_cold.name.load(Ordering::Acquire);
                let name_hash = c_cold.name_hash.load(Ordering::Acquire);
                let inode_h = c_cold.inode.load(Ordering::Acquire);
                let key_hash = hash_parent_name(parent, name_hash);

                let p_seq = self
                    .dentry_seq
                    .get_guarded(&self.dentries, parent)
                    .expect("locked parent must exist");
                let c_seq = self
                    .dentry_seq
                    .get_guarded(&self.dentries, child)
                    .expect("locked child must exist");
                {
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
                }
                Some((child, name_h, inode_h))
            };

            if let Some(item) = evicted {
                to_free.push(item);
            }
        }

        // Phase 3: Free dead dentries, names, and unpinned cache inodes outside all locks.
        let inodes_before = self.inodes.stats().live_rows;
        for (child, name_h, inode_h) in to_free {
            self.finish_free_dead_dentry(thread, child, name_h, inode_h);
            report.evicted_dentries += 1;
        }
        let inodes_after = self.inodes.stats().live_rows;
        report.evicted_inodes = inodes_before.saturating_sub(inodes_after);
        report.bytes_after = self.table_bytes();
        report
    }

    /// Evict unpinned evictable dentries in bottom-up waves and reclaim empty chunks
    /// back to `Host` until within `self.budget()` (or no further unpinned evictable
    /// dentries remain).
    ///
    /// Caller must hold zero kernel locks (`&mut RegisteredThread` enforces no live
    /// lock-free borrows).
    pub fn evict_to_budget(&self, thread: &mut RegisteredThread) -> EvictionReport {
        let mut total = EvictionReport {
            bytes_before: self.table_bytes(),
            ..EvictionReport::default()
        };

        for _wave in 0..16 {
            if !self.is_over_budget() {
                break;
            }
            let budget = self.budget();
            let stats = self.memory_stats();
            let batch = match budget.max_dentries {
                Some(max_d) if stats.dentry_live_rows > max_d => {
                    (stats.dentry_live_rows - max_d).max(64)
                }
                _ => (stats.dentry_live_rows / 2).max(64),
            };
            let pass = self.evict_unpinned(thread, batch);
            total.evicted_dentries += pass.evicted_dentries;
            total.evicted_inodes += pass.evicted_inodes;
            total.skipped_pinned += pass.skipped_pinned;
            total.skipped_non_leaf += pass.skipped_non_leaf;

            self.reclaim_memory(thread);
            if pass.evicted_dentries == 0 {
                break;
            }
        }

        total.bytes_after = self.table_bytes();
        total
    }

    /// Drain ready limbo lists without flushing warm per-thread magazines.
    pub fn poll_reclaim(&self) {
        self.dentries.poll_reclaim();
        self.inodes.poll_reclaim();
        self.strings.poll_reclaim();
    }

    /// Flush per-thread magazines, advance quiescence, and release empty chunks back to
    /// `Host` (used by budget enforcement and snapshot safe points).
    pub fn reclaim_memory(&self, thread: &mut RegisteredThread) {
        self.dentries.flush_for_snapshot(thread);
        self.inodes.flush_for_snapshot(thread);
        self.strings.flush_for_snapshot(thread);
    }
}
