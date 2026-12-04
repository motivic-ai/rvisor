use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{
    Handle, ListLinks, PrivateOwner, RegisteredThread, RowWriteGuard, held_lock_count,
};

use crate::clock::Deadline;
use crate::restart::{RESTART_FLAG_ACTIVE, RestartKind};
use crate::tables::TaskTables;
use crate::wait::{WaitKind, WaitResult};

use super::types::{ERRNO_EDEADLK, FutexWaiterState, PiWaiterEntry};
use super::{
    FUTEX_OWNER_DIED, FUTEX_TID_MASK, FUTEX_WAITERS, FutexBucketKind, FutexError, FutexKey,
    FutexMemError, FutexTable, FutexWaiterKind, GuestFutexMemory, PiLockBegin,
};

impl FutexTable {
    // =========================================================================
    // Priority-Inheritance Futex Operations (`FUTEX_LOCK_PI`/`UNLOCK_PI`/`TRYLOCK_PI`)
    // =========================================================================

    /// Phase 1 of `FUTEX_LOCK_PI`: atomically inspect/CAS `*uaddr` under
    /// `LockLevel::FutexBucket`, either acquiring immediately or setting
    /// `FUTEX_WAITERS` and enqueueing a PI waiter.
    ///
    /// Caller may hold `LockLevel::AddressSpaceActive` shared (100 < 140) so
    /// `mem` can perform lock-free atomic loads/CAS without CoW races. Never
    /// blocks; if `PiLockBegin::Queued(h)` is returned, drop all locks and call
    /// [`Self::futex_lock_pi_wait`].
    #[allow(clippy::too_many_arguments)]
    pub fn futex_lock_pi_begin(
        &self,
        owner: &PrivateOwner<Task>,
        key: FutexKey,
        uaddr: u64,
        caller_tid: u32,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<PiLockBegin, FutexError> {
        let tid = caller_tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || tid == 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let entry_locks = held_lock_count();
        let task = owner.handle();
        let bucket_idx = self.bucket_index(key);

        let mut draft = self
            .waiters
            .alloc_draft(thread)
            .map_err(|_| FutexError::Errno(Errno::ENOMEM))?;
        self.waiter_state
            .init(&mut draft, FutexWaiterState::from_pi_key(key, tid, task));
        self.waiter_links.init(&mut draft, ListLinks::unlinked());
        self.waiter_woken
            .init(&draft, |w| w.store(0, Ordering::Relaxed));

        let mut guard = self.lock_bucket(bucket_idx);
        let (has_ordinary, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
        if has_ordinary {
            drop(guard);
            drop(draft);
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        loop {
            let uval = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    drop(draft);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    drop(draft);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    drop(draft);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            let owner_tid = uval & FUTEX_TID_MASK;
            if owner_tid == tid {
                drop(guard);
                drop(draft);
                return Err(FutexError::Errno(ERRNO_EDEADLK));
            }

            if owner_tid == 0 {
                let new_val =
                    tid | (uval & FUTEX_OWNER_DIED) | if has_pi { FUTEX_WAITERS } else { 0 };
                match mem.cmpxchg_u32_nonfaulting(uaddr, uval, new_val) {
                    Ok(Ok(_)) => {
                        drop(guard);
                        drop(draft);
                        return Ok(PiLockBegin::Acquired);
                    }
                    Ok(Err(_)) => continue,
                    Err(FutexMemError::WouldFault) => {
                        drop(guard);
                        drop(draft);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            if (uval & FUTEX_WAITERS) == 0 {
                match mem.cmpxchg_u32_nonfaulting(uaddr, uval, uval | FUTEX_WAITERS) {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => continue,
                    Err(FutexMemError::WouldFault) => {
                        drop(guard);
                        drop(draft);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            let h = draft.publish();
            let mut list = *guard.read(&self.bucket_head);
            list.push_back_container(
                &mut guard,
                &self.waiter_owner,
                &self.waiters,
                &self.waiter_links,
                h,
            );
            *guard.write(&self.bucket_head) = list;
            drop(guard);
            return Ok(PiLockBegin::Queued(h));
        }
    }

    /// Phase 2 of `FUTEX_LOCK_PI`: block with zero kernel locks held until
    /// `FUTEX_UNLOCK_PI` transfers ownership, the deadline expires, or a
    /// signal/stop interrupts the wait.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_lock_pi_wait(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        waiter_handle: Handle<FutexWaiterKind>,
        key: FutexKey,
        uaddr: u64,
        deadline: Option<Deadline>,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        debug_assert_eq!(held_lock_count(), 0);
        let task = owner.handle();

        if let Some(dl) = deadline {
            tasks.restart_record_mut(owner).set_deadline(dl);
        }

        let wait_res = loop {
            if self.is_waiter_woken(waiter_handle) {
                break WaitResult::Woken;
            }
            let ticket = tasks.prepare_wait(task);
            if self.is_waiter_woken(waiter_handle) {
                break WaitResult::Woken;
            }
            match tasks.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, deadline) {
                WaitResult::Woken => {
                    if self.is_waiter_woken(waiter_handle) {
                        break WaitResult::Woken;
                    }
                }
                other => break other,
            }
        };

        let (was_woken, final_key) = self.unqueue_waiter(waiter_handle, thread);

        if was_woken {
            if deadline.is_some() {
                tasks.restart_record_mut(owner).clear_deadline();
            }
            return Ok(());
        }

        match wait_res {
            WaitResult::Woken => {
                if deadline.is_some() {
                    tasks.restart_record_mut(owner).clear_deadline();
                }
                Ok(())
            }
            WaitResult::TimedOut => {
                if deadline.is_some() {
                    tasks.restart_record_mut(owner).clear_deadline();
                }
                Err(FutexError::Errno(Errno::ETIMEDOUT))
            }
            WaitResult::InterruptedBySignal => Err(FutexError::Errno(Errno::EINTR)),
            WaitResult::InterruptedByStop => {
                let rec = tasks.restart_record_mut(owner);
                rec.flags |= RESTART_FLAG_ACTIVE;
                rec.restart_kind = RestartKind::StopTheWorld.to_u32();
                rec.set_bypass_seccomp(true);
                if let Some(dl) = deadline {
                    rec.set_deadline(dl);
                }
                let k = final_key.unwrap_or(key);
                rec.args[0] = match k {
                    FutexKey::Private {
                        uaddr: final_uaddr, ..
                    }
                    | FutexKey::SharedPrivate {
                        uaddr: final_uaddr, ..
                    } => final_uaddr,
                    FutexKey::Shared { .. } | FutexKey::SharedAnon { .. } if k == key => uaddr,
                    FutexKey::Shared { offset, .. } | FutexKey::SharedAnon { offset, .. } => offset,
                };
                rec.args[1] = k.addr();
                rec.pinned_aux = k.id();
                Err(FutexError::InterruptedForStop)
            }
        }
    }

    /// `FUTEX_TRYLOCK_PI`: non-blocking PI acquire under `LockLevel::FutexBucket`.
    /// Caller may hold `LockLevel::AddressSpaceActive` shared (100 < 140).
    pub fn futex_trylock_pi_at(
        &self,
        key: FutexKey,
        uaddr: u64,
        caller_tid: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<(), FutexError> {
        let tid = caller_tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || tid == 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let entry_locks = held_lock_count();
        let bucket_idx = self.bucket_index(key);
        let guard = self.lock_bucket(bucket_idx);
        let (has_ordinary, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
        if has_ordinary {
            drop(guard);
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        loop {
            let uval = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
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

            let owner_tid = uval & FUTEX_TID_MASK;
            if owner_tid == tid {
                drop(guard);
                return Err(FutexError::Errno(ERRNO_EDEADLK));
            }
            if owner_tid != 0 {
                drop(guard);
                return Err(FutexError::Errno(Errno::EAGAIN));
            }

            let new_val = tid | (uval & FUTEX_OWNER_DIED) | if has_pi { FUTEX_WAITERS } else { 0 };
            match mem.cmpxchg_u32_nonfaulting(uaddr, uval, new_val) {
                Ok(Ok(_)) => {
                    drop(guard);
                    return Ok(());
                }
                Ok(Err(_)) => continue,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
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
    }

    /// `FUTEX_UNLOCK_PI`: release PI futex owned by `caller_tid`, handing off
    /// ownership to the next queued PI waiter (if any) and returning its task
    /// handle so the caller can wake it after dropping `AddressSpaceActive`.
    pub fn futex_unlock_pi_at(
        &self,
        key: FutexKey,
        uaddr: u64,
        caller_tid: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<Option<Handle<Task>>, FutexError> {
        let tid = caller_tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || tid == 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let entry_locks = held_lock_count();
        let bucket_idx = self.bucket_index(key);
        let mut guard = self.lock_bucket(bucket_idx);

        // Scan waiters on `key`: reject if any ordinary waiter exists; find first
        // PI waiter and whether another PI waiter follows it.
        let mut first_pi: Option<(Handle<FutexWaiterKind>, u32, Handle<Task>)> = None;
        let mut has_more_pi = false;
        {
            let mut cur = guard.read(&self.bucket_head).head;
            while cur.is_valid() {
                let next = self
                    .waiter_links
                    .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                    .map_or(Handle::INVALID, |l| l.next);
                if let Ok(st) = self.waiter_state.try_read_from_write(
                    &guard,
                    &self.waiter_owner,
                    &self.waiters,
                    cur,
                ) && st.matches_key(key)
                {
                    if !st.is_pi() {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                    if first_pi.is_none() {
                        first_pi = Some((cur, st.pi_waiter_tid(), st.task));
                    } else {
                        has_more_pi = true;
                    }
                }
                cur = next;
            }
        }

        loop {
            let uval = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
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

            if (uval & FUTEX_TID_MASK) != tid {
                drop(guard);
                return Err(FutexError::Errno(Errno::EPERM));
            }

            let new_val = match first_pi {
                Some((_, next_tid, _)) => next_tid | if has_more_pi { FUTEX_WAITERS } else { 0 },
                None => 0,
            };

            match mem.cmpxchg_u32_nonfaulting(uaddr, uval, new_val) {
                Ok(Ok(_)) => {
                    if let Some((waiter_h, _, waiter_task)) = first_pi {
                        let mut list = *guard.read(&self.bucket_head);
                        list.remove_container(
                            &mut guard,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            waiter_h,
                        );
                        *guard.write(&self.bucket_head) = list;
                        if let Some(flag) = self.waiter_woken.get_guarded(&self.waiters, waiter_h) {
                            flag.store(1, Ordering::Release);
                        }
                        drop(guard);
                        return Ok(Some(waiter_task));
                    }
                    drop(guard);
                    return Ok(None);
                }
                Ok(Err(_)) => continue,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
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
    }

    pub(super) fn find_first_pi_waiter_in_bucket(
        &self,
        guard: &RowWriteGuard<'_, FutexBucketKind>,
        key: FutexKey,
    ) -> (Option<PiWaiterEntry>, bool) {
        let mut first_pi: Option<PiWaiterEntry> = None;
        let mut has_more_pi = false;
        let mut cur = guard.read(&self.bucket_head).head;
        while cur.is_valid() {
            let next = self
                .waiter_links
                .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if let Ok(st) =
                self.waiter_state
                    .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                && st.matches_key(key)
                && st.is_pi()
            {
                if first_pi.is_none() {
                    first_pi = Some(PiWaiterEntry {
                        waiter: cur,
                        tid: st.pi_waiter_tid(),
                        task: st.task,
                    });
                } else {
                    has_more_pi = true;
                }
            }
            cur = next;
        }
        (first_pi, has_more_pi)
    }

    pub(super) fn dequeue_pi_waiter_in_bucket(
        &self,
        guard: &mut RowWriteGuard<'_, FutexBucketKind>,
        waiter_h: Handle<FutexWaiterKind>,
    ) {
        let mut list = *guard.read(&self.bucket_head);
        list.remove_container(
            guard,
            &self.waiter_owner,
            &self.waiters,
            &self.waiter_links,
            waiter_h,
        );
        *guard.write(&self.bucket_head) = list;
        if let Some(flag) = self.waiter_woken.get_guarded(&self.waiters, waiter_h) {
            flag.store(1, Ordering::Release);
        }
    }
}
