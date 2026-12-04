use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{ListLinks, PrivateOwner, RegisteredThread, held_lock_count};

use crate::clock::Deadline;
use crate::restart::{RESTART_FLAG_ACTIVE, RestartKind};
use crate::tables::TaskTables;
use crate::wait::{WaitKind, WaitResult};

use super::types::FutexWaiterState;
use super::{
    FUTEX_BITSET_MATCH_ANY, FutexError, FutexKey, FutexMemError, FutexTable, GuestFutexMemory,
};

impl FutexTable {
    /// `FUTEX_WAIT`: wait on `key` while `*uaddr == expected_val`, matching any
    /// wake bitset ([`FUTEX_BITSET_MATCH_ANY`]).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wait(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        key: FutexKey,
        expected_val: u32,
        deadline: Option<Deadline>,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        self.futex_wait_bitset_at(
            tasks,
            owner,
            key,
            key.addr(),
            expected_val,
            FUTEX_BITSET_MATCH_ANY,
            deadline,
            mem,
            thread,
        )
    }

    /// `FUTEX_WAIT_BITSET`: wait on `key` (reading guest word at `key.addr()`)
    /// while `*uaddr == expected_val`, waking only for wakes whose bitset
    /// intersects `bitset`.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wait_bitset(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        key: FutexKey,
        expected_val: u32,
        bitset: u32,
        deadline: Option<Deadline>,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        self.futex_wait_bitset_at(
            tasks,
            owner,
            key,
            key.addr(),
            expected_val,
            bitset,
            deadline,
            mem,
            thread,
        )
    }

    /// `FUTEX_WAIT_BITSET` with an explicit guest `uaddr` (needed when `key` is
    /// [`FutexKey::Shared`] whose virtual `uaddr` differs from `offset`).
    ///
    /// # Non-Faulting Guarantee
    /// Checks `*uaddr == expected_val` strictly under `LockLevel::FutexBucket`.
    /// If `mem.load_u32_nonfaulting(uaddr)` returns [`FutexMemError::WouldFault`],
    /// drops `LockLevel::FutexBucket` **first** (`held_lock_count() == 0`) and
    /// returns `Err(FutexError::WouldFault(uaddr))`.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wait_bitset_at(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        key: FutexKey,
        uaddr: u64,
        expected_val: u32,
        bitset: u32,
        deadline: Option<Deadline>,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        if bitset == 0 || (key.addr() & 3) != 0 || (uaddr & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let task = owner.handle();
        let bucket_idx = self.bucket_index(key);

        // Pre-allocate waiter draft outside ALL locks.
        let mut draft = self
            .waiters
            .alloc_draft(thread)
            .map_err(|_| FutexError::Errno(Errno::ENOMEM))?;
        self.waiter_state
            .init(&mut draft, FutexWaiterState::from_key(key, bitset, task));
        self.waiter_links.init(&mut draft, ListLinks::unlinked());
        self.waiter_woken
            .init(&draft, |w| w.store(0, Ordering::Relaxed));

        // Atomic check + enqueue under LockLevel::FutexBucket (140).
        let waiter_handle = {
            let mut guard = self.lock_bucket(bucket_idx);
            let actual = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    // MUST drop FutexBucket lock before returning WouldFault!
                    drop(guard);
                    drop(draft);
                    debug_assert_eq!(held_lock_count(), 0);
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

            if actual != expected_val {
                drop(guard);
                drop(draft);
                return Err(FutexError::Errno(Errno::EAGAIN));
            }

            let (_, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
            if has_pi {
                drop(guard);
                drop(draft);
                return Err(FutexError::Errno(Errno::EINVAL));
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
            h
        };
        // `LockLevel::FutexBucket` is now dropped before blocking!

        if !mem.still_current() {
            let (was_woken, _) = self.unqueue_waiter(waiter_handle, thread);
            return if was_woken {
                Ok(())
            } else {
                Err(FutexError::WouldFault(uaddr))
            };
        }

        // Persist armed absolute deadline in RestartRecord BEFORE blocking.
        if let Some(dl) = deadline {
            let rec = tasks.restart_record_mut(owner);
            rec.set_deadline(dl);
        }

        // Wait via WaitKind::Interruptible until woken, timed out, or interrupted.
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

        // Always unqueue (handling concurrent wake or requeue!) and free waiter row.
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
                // Preserve possibly-requeued futex key for transparent restart while
                // keeping the guest virtual `uaddr` intact for `FutexKey::Shared`.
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
                rec.args[3] = bitset as u64;
                rec.pinned_aux = k.id();
                Err(FutexError::InterruptedForStop)
            }
        }
    }

    /// `FUTEX_WAKE`: wake up to `max_wake` waiters parked on `key`.
    pub fn futex_wake(
        &self,
        tasks: &TaskTables,
        key: FutexKey,
        max_wake: u32,
    ) -> Result<u32, FutexError> {
        self.futex_wake_bitset(tasks, key, max_wake, FUTEX_BITSET_MATCH_ANY)
    }

    /// `FUTEX_WAKE_BITSET`: wake up to `max_wake` waiters parked on `key` whose
    /// wait bitset intersects `bitset`, returning the count of woken waiters.
    pub fn futex_wake_bitset(
        &self,
        tasks: &TaskTables,
        key: FutexKey,
        max_wake: u32,
        bitset: u32,
    ) -> Result<u32, FutexError> {
        if bitset == 0 || (key.addr() & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }
        if max_wake == 0 {
            return Ok(0);
        }

        let bucket_idx = self.bucket_index(key);
        let mut to_wake = Vec::new();
        let woken = {
            let mut guard = self.lock_bucket(bucket_idx);
            let (_, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
            if has_pi {
                return Err(FutexError::Errno(Errno::EINVAL));
            }
            self.wake_in_locked_bucket(&mut guard, key, max_wake, bitset, &mut to_wake)
        };

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        Ok(woken)
    }
}
