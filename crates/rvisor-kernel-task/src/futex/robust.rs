use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{AddressSpace, Task};
use rvisor_kernel_table::{Handle, RowWriteGuard, held_lock_count};

use crate::tables::TaskTables;

use super::{
    FUTEX_BITSET_MATCH_ANY, FUTEX_OWNER_DIED, FUTEX_TID_MASK, FUTEX_WAITERS, FutexBucketKind,
    FutexError, FutexKey, FutexMemError, FutexTable, GuestFutexMemory, ROBUST_LIST_LIMIT,
    RobustListExitReport, RobustListState,
};

impl FutexTable {
    /// Mark a single robust futex word as `FUTEX_OWNER_DIED` if currently owned
    /// by `tid`, and dequeue up to one waiter on `key` (or `alt_key`, e.g.
    /// `FutexKey::Private` for `MAP_PRIVATE` robust futexes), returning it for
    /// the caller to wake after releasing `AddressSpaceActive`.
    ///
    /// Handles both ordinary robust futexes and PI robust futexes: when a PI
    /// waiter is queued on `key` or `alt_key`, atomically hands ownership to
    /// `next_tid | FUTEX_OWNER_DIED | (FUTEX_WAITERS if more PI waiters)` and
    /// dequeues that PI waiter.
    ///
    /// Safe to call while holding `LockLevel::AddressSpaceActive` shared (100 < 140).
    pub fn mark_robust_futex_died_locked(
        &self,
        tid: u32,
        key: FutexKey,
        alt_key: Option<FutexKey>,
        is_pi: bool,
        uaddr: u64,
        mem: &impl GuestFutexMemory,
    ) -> Result<(bool, Option<Handle<Task>>), FutexError> {
        let target_tid = tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || target_tid == 0 {
            return Ok((false, None));
        }

        let entry_locks = held_lock_count();
        let idx1 = self.bucket_index(key);
        let alt = alt_key.filter(|k| *k != key);
        let idx2 = alt.map(|k| self.bucket_index(k));

        let run_cas = |g1: &mut RowWriteGuard<'_, FutexBucketKind>,
                       g2: Option<&mut RowWriteGuard<'_, FutexBucketKind>>|
         -> Result<(bool, Option<Handle<Task>>), FutexError> {
            let (pi_from_primary, first_pi, has_more_pi) = {
                let (fp1, more1) = self.find_first_pi_waiter_in_bucket(g1, key);
                if fp1.is_some() {
                    (true, fp1, more1)
                } else if let Some(ak) = alt {
                    let (fp2, more2) = match g2.as_deref() {
                        Some(g_alt) => self.find_first_pi_waiter_in_bucket(g_alt, ak),
                        None => self.find_first_pi_waiter_in_bucket(g1, ak),
                    };
                    (false, fp2, more2)
                } else {
                    (true, None, false)
                }
            };

            loop {
                let uval = match mem.load_u32_nonfaulting(uaddr) {
                    Ok(v) => v,
                    Err(FutexMemError::WouldFault) => {
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(_) => return Ok((false, None)),
                };
                if (uval & FUTEX_TID_MASK) != target_tid {
                    return Ok((false, None));
                }
                let nval = if let Some(pi) = first_pi {
                    pi.tid | FUTEX_OWNER_DIED | if has_more_pi { FUTEX_WAITERS } else { 0 }
                } else if is_pi {
                    FUTEX_OWNER_DIED
                } else {
                    (uval & FUTEX_WAITERS) | FUTEX_OWNER_DIED
                };
                match mem.cmpxchg_u32_nonfaulting(uaddr, uval, nval) {
                    Ok(Ok(_)) => {
                        if let Some(pi) = first_pi {
                            if pi_from_primary {
                                self.dequeue_pi_waiter_in_bucket(g1, pi.waiter);
                            } else if let Some(g_alt) = g2 {
                                self.dequeue_pi_waiter_in_bucket(g_alt, pi.waiter);
                            } else {
                                self.dequeue_pi_waiter_in_bucket(g1, pi.waiter);
                            }
                            return Ok((true, Some(pi.task)));
                        }
                        if is_pi {
                            return Ok((true, None));
                        }
                        let mut to_wake = Vec::new();
                        let _ = self.wake_in_locked_bucket(
                            g1,
                            key,
                            1,
                            FUTEX_BITSET_MATCH_ANY,
                            &mut to_wake,
                        );
                        if to_wake.is_empty()
                            && let Some(ak) = alt
                        {
                            if let Some(g_alt) = g2 {
                                let _ = self.wake_in_locked_bucket(
                                    g_alt,
                                    ak,
                                    1,
                                    FUTEX_BITSET_MATCH_ANY,
                                    &mut to_wake,
                                );
                            } else {
                                let _ = self.wake_in_locked_bucket(
                                    g1,
                                    ak,
                                    1,
                                    FUTEX_BITSET_MATCH_ANY,
                                    &mut to_wake,
                                );
                            }
                        }
                        return Ok((true, to_wake.pop()));
                    }
                    Ok(Err(_)) => continue,
                    Err(FutexMemError::WouldFault) => {
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(_) => return Ok((false, None)),
                }
            }
        };

        let result = match idx2 {
            Some(i2) if i2 != idx1 => {
                let b1 = self.bucket_handles[idx1];
                let b2 = self.bucket_handles[i2];
                let (mut g_lo, mut g_hi) = self
                    .bucket_lock
                    .try_write_pair_checked(&self.buckets, b1, b2)
                    .expect("ascending bucket pair lock must follow LockLevel::FutexBucket order")
                    .expect("pre-allocated futex buckets must stay live");
                let r = if b1.index < b2.index {
                    run_cas(&mut g_lo, Some(&mut g_hi))
                } else {
                    run_cas(&mut g_hi, Some(&mut g_lo))
                };
                drop(g_hi);
                drop(g_lo);
                r
            }
            _ => {
                let mut guard = self.lock_bucket(idx1);
                let r = run_cas(&mut guard, None);
                drop(guard);
                r
            }
        };
        debug_assert_eq!(held_lock_count(), entry_locks);
        result
    }

    // =========================================================================
    // Robust Futex List Exit Cleanup (`exit_robust_list`)
    // =========================================================================

    /// Walk a dying thread's registered robust futex list (up to
    /// [`ROBUST_LIST_LIMIT`] = 2048 entries, including `list_op_pending`),
    /// atomically set [`FUTEX_OWNER_DIED`] on each futex word owned by `tid`,
    /// and wake 1 waiter on each affected futex (defaulting to
    /// [`FutexKey::Private`] in `address_space`).
    pub fn exit_robust_list(
        &self,
        tasks: &TaskTables,
        tid: u32,
        address_space: Handle<AddressSpace>,
        robust: RobustListState,
        mem: &impl GuestFutexMemory,
    ) -> RobustListExitReport {
        self.exit_robust_list_with_hooks(
            tasks,
            tid,
            robust,
            mem,
            |uaddr| {
                Ok(FutexKey::Private {
                    address_space,
                    uaddr,
                })
            },
            |_uaddr| Err(Errno::EFAULT),
        )
    }

    /// Full-featured [`Self::exit_robust_list`] accepting a custom `resolve_key`
    /// callback (supporting both private and shared-memory robust mutexes) and
    /// a `fault_in` callback invoked outside ALL locks whenever guest memory
    /// returns [`FutexMemError::WouldFault`].
    pub fn exit_robust_list_with_hooks(
        &self,
        tasks: &TaskTables,
        tid: u32,
        robust: RobustListState,
        mem: &impl GuestFutexMemory,
        mut resolve_key: impl FnMut(u64) -> Result<FutexKey, Errno>,
        mut fault_in: impl FnMut(u64) -> Result<(), Errno>,
    ) -> RobustListExitReport {
        let mut report = RobustListExitReport::default();
        if !robust.is_active() || tid == 0 {
            return report;
        }
        let head = robust.head;

        // Read `struct robust_list_head { list.next (0), futex_offset (8), list_op_pending (16) }`
        // with ZERO kernel locks held.
        let Ok(mut entry) = load_u64_with_fault(mem, head, &mut fault_in) else {
            return report;
        };
        let Some(offset_addr) = head.checked_add(8) else {
            return report;
        };
        let Ok(futex_offset_raw) = load_u64_with_fault(mem, offset_addr, &mut fault_in) else {
            return report;
        };
        let futex_offset = futex_offset_raw as i64;
        let Some(pending_ptr_addr) = head.checked_add(16) else {
            return report;
        };
        let Ok(pending_raw) = load_u64_with_fault(mem, pending_ptr_addr, &mut fault_in) else {
            return report;
        };
        let pending_addr = pending_raw & !1u64;

        let mut count = 0usize;
        while (entry & !1u64) != head && count < ROBUST_LIST_LIMIT {
            let curr = entry & !1u64;
            if curr == 0 {
                break;
            }
            // Read `next` pointer BEFORE marking FUTEX_OWNER_DIED and waking waiters
            // (a woken waiter could free or mutate this list node immediately).
            let Ok(next_entry) = load_u64_with_fault(mem, curr, &mut fault_in) else {
                break;
            };

            if curr != pending_addr {
                report.entries_walked += 1;
                let uaddr = curr.wrapping_add(futex_offset as u64);
                let (marked, woken) = self.handle_futex_death(
                    tasks,
                    tid,
                    uaddr,
                    mem,
                    &mut resolve_key,
                    &mut fault_in,
                );
                if marked {
                    report.futexes_marked_died += 1;
                }
                report.waiters_woken = report.waiters_woken.saturating_add(woken);
            }

            if (next_entry & !1u64) == curr {
                // Self-loop protection (including PI-bit-toggled self-loops).
                break;
            }
            entry = next_entry;
            count += 1;
        }

        // Handle `list_op_pending` once at the end (covers crash mid-lock/unlock).
        if pending_addr != 0 && pending_addr != head {
            report.entries_walked += 1;
            let uaddr = pending_addr.wrapping_add(futex_offset as u64);
            let (marked, woken) =
                self.handle_futex_death(tasks, tid, uaddr, mem, &mut resolve_key, &mut fault_in);
            if marked {
                report.futexes_marked_died += 1;
            }
            report.waiters_woken = report.waiters_woken.saturating_add(woken);
        }

        report
    }

    fn handle_futex_death(
        &self,
        tasks: &TaskTables,
        tid: u32,
        uaddr: u64,
        mem: &impl GuestFutexMemory,
        resolve_key: &mut impl FnMut(u64) -> Result<FutexKey, Errno>,
        fault_in: &mut impl FnMut(u64) -> Result<(), Errno>,
    ) -> (bool, u32) {
        if (uaddr & 3) != 0 {
            return (false, 0);
        }
        let Ok(key) = resolve_key(uaddr) else {
            return (false, 0);
        };
        let bucket_idx = self.bucket_index(key);
        let target_tid = tid & FUTEX_TID_MASK;

        let mut to_wake = Vec::new();
        let mut marked = false;
        let mut woken = 0u32;

        for _attempt in 0..64 {
            let mut need_fault = false;
            {
                let mut guard = self.lock_bucket(bucket_idx);
                let uval = match mem.load_u32_nonfaulting(uaddr) {
                    Ok(v) => v,
                    Err(FutexMemError::WouldFault) => {
                        need_fault = true;
                        0
                    }
                    Err(_) => return (false, 0),
                };

                if !need_fault {
                    if (uval & FUTEX_TID_MASK) != target_tid {
                        return (false, 0);
                    }
                    let nval = (uval & FUTEX_WAITERS) | FUTEX_OWNER_DIED;
                    match mem.cmpxchg_u32_nonfaulting(uaddr, uval, nval) {
                        Ok(Ok(_prev)) => {
                            marked = true;
                            woken = self.wake_in_locked_bucket(
                                &mut guard,
                                key,
                                1,
                                FUTEX_BITSET_MATCH_ANY,
                                &mut to_wake,
                            );
                            break;
                        }
                        Ok(Err(_actual)) => {
                            // Word changed concurrently; re-check under lock on next iteration.
                            continue;
                        }
                        Err(FutexMemError::WouldFault) => {
                            need_fault = true;
                        }
                        Err(_) => return (false, 0),
                    }
                }
            }
            if need_fault {
                debug_assert_eq!(held_lock_count(), 0);
                if fault_in(uaddr).is_err() {
                    return (false, 0);
                }
            }
        }

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        (marked, woken)
    }
}

fn load_u64_with_fault(
    mem: &impl GuestFutexMemory,
    uaddr: u64,
    fault_in: &mut impl FnMut(u64) -> Result<(), Errno>,
) -> Result<u64, Errno> {
    for _ in 0..4 {
        match mem.load_u64_nonfaulting(uaddr) {
            Ok(v) => return Ok(v),
            Err(FutexMemError::WouldFault) => {
                fault_in(uaddr)?;
            }
            Err(FutexMemError::Fault) => return Err(Errno::EFAULT),
            Err(FutexMemError::Unaligned) => return Err(Errno::EINVAL),
        }
    }
    Err(Errno::EFAULT)
}
