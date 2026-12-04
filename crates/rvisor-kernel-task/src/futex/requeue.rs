use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_table::{Handle, held_lock_count};

use crate::tables::TaskTables;

use super::{
    FUTEX_BITSET_MATCH_ANY, FUTEX_OP_ADD, FUTEX_OP_ANDN, FUTEX_OP_CMP_EQ, FUTEX_OP_CMP_GE,
    FUTEX_OP_CMP_GT, FUTEX_OP_CMP_LE, FUTEX_OP_CMP_LT, FUTEX_OP_CMP_NE, FUTEX_OP_OPARG_SHIFT,
    FUTEX_OP_OR, FUTEX_OP_SET, FUTEX_OP_XOR, FutexError, FutexKey, FutexMemError,
    FutexRequeueResult, FutexTable, GuestFutexMemory,
};

impl FutexTable {
    /// `FUTEX_REQUEUE`: wake up to `max_wake` waiters on `key1` and move up to
    /// `max_requeue` remaining waiters from `key1` to `key2`, returning the
    /// number of waiters **woken** (Linux `FUTEX_REQUEUE` semantics).
    pub fn futex_requeue(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
    ) -> Result<u32, FutexError> {
        let res = self.futex_requeue_impl(
            tasks,
            key1,
            key1.addr(),
            key2,
            max_wake,
            max_requeue,
            None,
            None::<&NoopFutexMem>,
        )?;
        Ok(res.woken)
    }

    /// `FUTEX_CMP_REQUEUE`: atomically verify `*uaddr1 == expected_val` under
    /// ascending bucket lock(s), wake up to `max_wake` waiters on `key1`, move
    /// up to `max_requeue` remaining waiters from `key1` to `key2`, and return
    /// `woken + requeued` (Linux `FUTEX_CMP_REQUEUE` semantics).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_cmp_requeue(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        let res = self.futex_requeue_impl(
            tasks,
            key1,
            key1.addr(),
            key2,
            max_wake,
            max_requeue,
            Some(expected_val),
            Some(mem),
        )?;
        Ok(res.total())
    }

    /// `FUTEX_CMP_REQUEUE` with an explicit guest `uaddr1` (for [`FutexKey::Shared`]).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_cmp_requeue_at(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        uaddr1: u64,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        let res = self.futex_requeue_impl(
            tasks,
            key1,
            uaddr1,
            key2,
            max_wake,
            max_requeue,
            Some(expected_val),
            Some(mem),
        )?;
        Ok(res.total())
    }

    /// Detailed variant returning separate `(woken, requeued)` counts.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_requeue_detailed(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        uaddr1: u64,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: Option<u32>,
        mem: Option<&impl GuestFutexMemory>,
    ) -> Result<FutexRequeueResult, FutexError> {
        self.futex_requeue_impl(
            tasks,
            key1,
            uaddr1,
            key2,
            max_wake,
            max_requeue,
            expected_val,
            mem,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn futex_requeue_impl<M: GuestFutexMemory>(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        uaddr1: u64,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: Option<u32>,
        mem: Option<&M>,
    ) -> Result<FutexRequeueResult, FutexError> {
        if (key1.addr() & 3) != 0 || (key2.addr() & 3) != 0 || (uaddr1 & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }
        // The caller may hold a lower lock (`AddressSpaceActive` shared, pinning the
        // word's backing); `WouldFault` drops only the bucket locks taken here.
        let entry_locks = held_lock_count();

        let idx1 = self.bucket_index(key1);
        let idx2 = self.bucket_index(key2);
        let mut to_wake = Vec::new();

        let res = if idx1 == idx2 {
            // Single bucket lock when both keys hash to the same bucket.
            let mut guard = self.lock_bucket(idx1);
            if let (Some(exp), Some(m)) = (expected_val, mem) {
                match m.load_u32_nonfaulting(uaddr1) {
                    Ok(actual) if actual == exp => {}
                    Ok(_) => {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EAGAIN));
                    }
                    Err(FutexMemError::WouldFault) => {
                        drop(guard);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr1));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            let (_, has_pi1) = self.bucket_key_waiter_kinds(&guard, key1);
            let (_, has_pi2) = self.bucket_key_waiter_kinds(&guard, key2);
            if has_pi1 || has_pi2 {
                drop(guard);
                return Err(FutexError::Errno(Errno::EINVAL));
            }

            let mut list = *guard.read(&self.bucket_head);
            let mut remaining = list.len();
            let mut cur = list.head;
            let mut woken = 0u32;
            let mut requeued = 0u32;

            while cur.is_valid() && remaining > 0 && (woken < max_wake || requeued < max_requeue) {
                remaining -= 1;
                let next = self
                    .waiter_links
                    .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                    .map_or(Handle::INVALID, |l| l.next);

                let matches = self
                    .waiter_state
                    .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                    .is_ok_and(|st| st.matches_key(key1));

                if matches {
                    if woken < max_wake {
                        let task = self
                            .waiter_state
                            .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                            .expect("waiter owned by bucket")
                            .task;
                        list.remove_container(
                            &mut guard,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            cur,
                        );
                        if let Some(flag) = self.waiter_woken.get_guarded(&self.waiters, cur) {
                            flag.store(1, Ordering::Release);
                        }
                        to_wake.push(task);
                        woken += 1;
                    } else if requeued < max_requeue {
                        if key1 != key2 {
                            self.waiter_state
                                .write(&mut guard, &self.waiter_owner, &self.waiters, cur)
                                .set_key(key2);
                            // Move to tail of same bucket to preserve FIFO order at `key2`.
                            list.remove_container(
                                &mut guard,
                                &self.waiter_owner,
                                &self.waiters,
                                &self.waiter_links,
                                cur,
                            );
                            list.push_back_container(
                                &mut guard,
                                &self.waiter_owner,
                                &self.waiters,
                                &self.waiter_links,
                                cur,
                            );
                        }
                        requeued += 1;
                    }
                }
                cur = next;
            }
            *guard.write(&self.bucket_head) = list;
            FutexRequeueResult { woken, requeued }
        } else {
            // Distinct buckets: acquire strictly in ascending bucket-index order!
            let b1 = self.bucket_handles[idx1];
            let b2 = self.bucket_handles[idx2];
            let (mut g_lo, mut g_hi) = self
                .bucket_lock
                .try_write_pair_checked(&self.buckets, b1, b2)
                .expect("ascending bucket pair lock must follow LockLevel::FutexBucket order")
                .expect("pre-allocated futex buckets must stay live");

            if let (Some(exp), Some(m)) = (expected_val, mem) {
                match m.load_u32_nonfaulting(uaddr1) {
                    Ok(actual) if actual == exp => {}
                    Ok(_) => {
                        drop(g_hi);
                        drop(g_lo);
                        return Err(FutexError::Errno(Errno::EAGAIN));
                    }
                    Err(FutexMemError::WouldFault) => {
                        drop(g_hi);
                        drop(g_lo);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr1));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(g_hi);
                        drop(g_lo);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(g_hi);
                        drop(g_lo);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            let (g_src, g_dst) = if b1.index < b2.index {
                (&mut g_lo, &mut g_hi)
            } else {
                (&mut g_hi, &mut g_lo)
            };
            debug_assert_eq!(g_src.handle(), b1);
            debug_assert_eq!(g_dst.handle(), b2);

            let (_, has_pi1) = self.bucket_key_waiter_kinds(g_src, key1);
            let (_, has_pi2) = self.bucket_key_waiter_kinds(g_dst, key2);
            if has_pi1 || has_pi2 {
                drop(g_hi);
                drop(g_lo);
                return Err(FutexError::Errno(Errno::EINVAL));
            }

            let mut src_list = *g_src.read(&self.bucket_head);
            let mut dst_list = *g_dst.read(&self.bucket_head);
            let mut cur = src_list.head;
            let mut woken = 0u32;
            let mut requeued = 0u32;

            while cur.is_valid() && (woken < max_wake || requeued < max_requeue) {
                let next = self
                    .waiter_links
                    .try_read_from_write(g_src, &self.waiter_owner, &self.waiters, cur)
                    .map_or(Handle::INVALID, |l| l.next);

                let matches = self
                    .waiter_state
                    .try_read_from_write(g_src, &self.waiter_owner, &self.waiters, cur)
                    .is_ok_and(|st| st.matches_key(key1));

                if matches {
                    if woken < max_wake {
                        let task = self
                            .waiter_state
                            .try_read_from_write(g_src, &self.waiter_owner, &self.waiters, cur)
                            .expect("waiter owned by src bucket")
                            .task;
                        src_list.remove_container(
                            g_src,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            cur,
                        );
                        if let Some(flag) = self.waiter_woken.get_guarded(&self.waiters, cur) {
                            flag.store(1, Ordering::Release);
                        }
                        to_wake.push(task);
                        woken += 1;
                    } else if requeued < max_requeue {
                        // Detach from src bucket, attach to dst bucket, update key!
                        src_list.remove_container(
                            g_src,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            cur,
                        );
                        dst_list.push_back_container(
                            g_dst,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            cur,
                        );
                        self.waiter_state
                            .write(g_dst, &self.waiter_owner, &self.waiters, cur)
                            .set_key(key2);
                        requeued += 1;
                    }
                }
                cur = next;
            }

            *g_src.write(&self.bucket_head) = src_list;
            *g_dst.write(&self.bucket_head) = dst_list;
            FutexRequeueResult { woken, requeued }
        };

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        Ok(res)
    }

    /// `FUTEX_WAKE_OP`: atomically apply the operation encoded in `val3` to the
    /// guest word at `key2.addr()`, wake up to `max_wake1` waiters on `key1`,
    /// and if the old value of `*uaddr2` satisfies the signed comparison in
    /// `val3`, also wake up to `max_wake2` waiters on `key2`.
    ///
    /// Returns the total number of woken waiters (`woken1 + woken2`).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wake_op(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        max_wake1: u32,
        max_wake2: u32,
        val3: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        self.futex_wake_op_at(
            tasks,
            key1,
            key2,
            key2.addr(),
            max_wake1,
            max_wake2,
            val3,
            mem,
        )
    }

    /// `FUTEX_WAKE_OP` with an explicit guest `uaddr2` (needed when `key2` is
    /// [`FutexKey::Shared`] whose virtual `uaddr2` differs from `offset`).
    ///
    /// Acquires bucket lock(s) in deterministic ascending bucket-index order
    /// (single bucket lock when both keys hash to the same bucket). If
    /// `mem` returns [`FutexMemError::WouldFault`], all bucket locks are
    /// dropped first before returning `Err(FutexError::WouldFault(uaddr2))`.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wake_op_at(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        uaddr2: u64,
        max_wake1: u32,
        max_wake2: u32,
        val3: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        if (key1.addr() & 3) != 0 || (key2.addr() & 3) != 0 || (uaddr2 & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let op_raw = (val3 >> 28) & 0xf;
        let op = op_raw & 0x7;
        let cmp = (val3 >> 24) & 0xf;
        if op > FUTEX_OP_XOR || cmp > FUTEX_OP_CMP_GE {
            return Err(FutexError::Errno(Errno::ENOSYS));
        }

        // Linux 12-bit signed sign-extension:
        //   oparg  = (int)(val3 << 8) >> 20
        //   cmparg = (int)(val3 << 20) >> 20
        let mut oparg = ((val3 << 8) as i32) >> 20;
        let cmparg = ((val3 << 20) as i32) >> 20;
        if (op_raw & FUTEX_OP_OPARG_SHIFT) != 0 {
            oparg = (1u32 << ((oparg as u32) & 31)) as i32;
        }
        let oparg_u32 = oparg as u32;

        let entry_locks = held_lock_count();
        let idx1 = self.bucket_index(key1);
        let idx2 = self.bucket_index(key2);
        let mut to_wake = Vec::new();

        let woken_total = if idx1 == idx2 {
            let mut guard = self.lock_bucket(idx1);
            if self.bucket_key_waiter_kinds(&guard, key1).1
                || self.bucket_key_waiter_kinds(&guard, key2).1
            {
                drop(guard);
                return Err(FutexError::Errno(Errno::EINVAL));
            }
            let oldval = match apply_futex_wake_op_atomic(mem, uaddr2, op, oparg_u32) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr2));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            let woken1 = self.wake_in_locked_bucket(
                &mut guard,
                key1,
                max_wake1,
                FUTEX_BITSET_MATCH_ANY,
                &mut to_wake,
            );
            let woken2 = if eval_futex_wake_op_cmp(cmp, oldval, cmparg) {
                self.wake_in_locked_bucket(
                    &mut guard,
                    key2,
                    max_wake2,
                    FUTEX_BITSET_MATCH_ANY,
                    &mut to_wake,
                )
            } else {
                0
            };
            woken1.saturating_add(woken2)
        } else {
            let b1 = self.bucket_handles[idx1];
            let b2 = self.bucket_handles[idx2];
            let (mut g_lo, mut g_hi) = self
                .bucket_lock
                .try_write_pair_checked(&self.buckets, b1, b2)
                .expect("ascending bucket pair lock must follow LockLevel::FutexBucket order")
                .expect("pre-allocated futex buckets must stay live");
            let (has_pi_1, has_pi_2) = if b1.index < b2.index {
                (
                    self.bucket_key_waiter_kinds(&g_lo, key1).1,
                    self.bucket_key_waiter_kinds(&g_hi, key2).1,
                )
            } else {
                (
                    self.bucket_key_waiter_kinds(&g_hi, key1).1,
                    self.bucket_key_waiter_kinds(&g_lo, key2).1,
                )
            };
            if has_pi_1 || has_pi_2 {
                drop(g_hi);
                drop(g_lo);
                return Err(FutexError::Errno(Errno::EINVAL));
            }

            let oldval = match apply_futex_wake_op_atomic(mem, uaddr2, op, oparg_u32) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(g_hi);
                    drop(g_lo);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr2));
                }
                Err(FutexMemError::Fault) => {
                    drop(g_hi);
                    drop(g_lo);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(g_hi);
                    drop(g_lo);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            let (g1, g2) = if b1.index < b2.index {
                (&mut g_lo, &mut g_hi)
            } else {
                (&mut g_hi, &mut g_lo)
            };
            debug_assert_eq!(g1.handle(), b1);
            debug_assert_eq!(g2.handle(), b2);

            let woken1 = self.wake_in_locked_bucket(
                g1,
                key1,
                max_wake1,
                FUTEX_BITSET_MATCH_ANY,
                &mut to_wake,
            );
            let woken2 = if eval_futex_wake_op_cmp(cmp, oldval, cmparg) {
                self.wake_in_locked_bucket(
                    g2,
                    key2,
                    max_wake2,
                    FUTEX_BITSET_MATCH_ANY,
                    &mut to_wake,
                )
            } else {
                0
            };
            woken1.saturating_add(woken2)
        };

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        Ok(woken_total)
    }
}

fn apply_futex_wake_op_atomic(
    mem: &impl GuestFutexMemory,
    uaddr2: u64,
    op: u32,
    oparg: u32,
) -> Result<u32, FutexMemError> {
    let mut cur = mem.load_u32_nonfaulting(uaddr2)?;
    loop {
        let new_val = match op {
            FUTEX_OP_SET => oparg,
            FUTEX_OP_ADD => cur.wrapping_add(oparg),
            FUTEX_OP_OR => cur | oparg,
            FUTEX_OP_ANDN => cur & !oparg,
            FUTEX_OP_XOR => cur ^ oparg,
            _ => unreachable!("FUTEX_WAKE_OP op validated before atomic RMW"),
        };
        match mem.cmpxchg_u32_nonfaulting(uaddr2, cur, new_val)? {
            Ok(prev) => return Ok(prev),
            Err(actual) => cur = actual,
        }
    }
}

#[inline]
fn eval_futex_wake_op_cmp(cmp: u32, oldval: u32, cmparg: i32) -> bool {
    let old = oldval as i32;
    match cmp {
        FUTEX_OP_CMP_EQ => old == cmparg,
        FUTEX_OP_CMP_NE => old != cmparg,
        FUTEX_OP_CMP_LT => old < cmparg,
        FUTEX_OP_CMP_LE => old <= cmparg,
        FUTEX_OP_CMP_GT => old > cmparg,
        FUTEX_OP_CMP_GE => old >= cmparg,
        _ => unreachable!("FUTEX_WAKE_OP cmp validated before comparison"),
    }
}

struct NoopFutexMem;

impl GuestFutexMemory for NoopFutexMem {
    fn load_u32_nonfaulting(&self, _uaddr: u64) -> Result<u32, FutexMemError> {
        Err(FutexMemError::Fault)
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        _uaddr: u64,
        _expected: u32,
        _desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        Err(FutexMemError::Fault)
    }
}
