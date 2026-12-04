//! `epoll_wait(2)` event harvesting, LT/ET/ONESHOT delivery, and clone-epoch rescan.

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileDescription, Task, ThreadGroup};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{Deadline, WaitKind, WaitResult, WakeKind};

use crate::abi::PollEvents;
use crate::fd_table::FdTable;
use crate::pipe::TaskWaitGuard;
use crate::vfs::Vfs;

use super::registry::{EpollInstance, EpollRegistry};
use super::{
    EPOLLERR, EPOLLET, EPOLLHUP, EPOLLONESHOT, EpollEvent, EpollWaitOutcome, pin_for_poll,
};

impl EpollRegistry {
    /// Wait for ready events on `epfd`, supporting level-triggered, edge-triggered (`EPOLLET`),
    /// `EPOLLONESHOT`, unconditional `EPOLLERR | EPOLLHUP`, `WaitKind::Interruptible` signal/stop
    /// wakeups, and M3 clone `sandbox_epoch` full rescan (Hazard A:F9.3).
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_wait(
        &self,
        vfs: &Vfs,
        fd_table: &FdTable,
        epfd: u32,
        out: &mut [EpollEvent],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<EpollWaitOutcome, Errno> {
        if out.is_empty() {
            return Err(Errno::EINVAL);
        }

        let ep_pinned = fd_table.get_and_pin(thread, vfs.file_table(), epfd)?;
        let ep = {
            let mut found = None;
            let lookup_res = vfs.with_pinned_file_ops(thread, ep_pinned.handle(), |ops, ctx| {
                found = ops.epoll_instance_id(ctx);
                Ok(())
            });
            match lookup_res.and_then(|()| found.ok_or(Errno::EINVAL)) {
                Ok(id) => match self.get(id) {
                    Some(inst) => inst,
                    None => {
                        vfs.unpin_file(thread, ep_pinned);
                        return Err(Errno::EBADF);
                    }
                },
                Err(e) => {
                    vfs.unpin_file(thread, ep_pinned);
                    return Err(e);
                }
            }
        };

        let res = self.epoll_wait_instance(vfs, &ep, out, deadline, owner, thread);
        vfs.unpin_file(thread, ep_pinned);
        res
    }

    fn epoll_wait_instance(
        &self,
        vfs: &Vfs,
        ep: &Arc<EpollInstance>,
        out: &mut [EpollEvent],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<EpollWaitOutcome, Errno> {
        let task = owner.handle();
        let caller = self
            .tasks
            .task_meta(thread, task)
            .map(|m| (task, m.thread_group));
        let mut attached_guard: Option<TaskWaitGuard<'_>> = None;
        let mut timed_out = false;

        let outcome = loop {
            // Step A: M3 clone `sandbox_epoch` rescan (Hazard A:F9.3).
            let cur_epoch = self.tasks.wait_table().sandbox_epoch();
            if ep.last_sandbox_epoch.load(Ordering::Acquire) != cur_epoch {
                self.rescan_all_interests(vfs, ep, cur_epoch, thread, 0, caller);
            }

            // Step B: Drain ready candidates under `EpollReady (130)`, poll OUTSIDE locks, commit!
            let (delivered, more_ready) = self.harvest_ready_events(vfs, ep, out, thread, caller);
            if delivered > 0 {
                break EpollWaitOutcome::Ready(delivered);
            }
            if more_ready {
                continue;
            }

            if timed_out || deadline.is_some_and(|dl| self.tasks.clock_rebase().is_expired(dl)) {
                break EpollWaitOutcome::TimedOut;
            }

            // Step C: Attach to `ep.wq` once and sleep in `WaitKind::Interruptible`.
            if attached_guard.is_none() {
                let entry = self
                    .tasks
                    .wait_table()
                    .attach(ep.wq, WakeKind::Task { task }, 0, 0, thread)
                    .map_err(HostError::to_errno)?;
                attached_guard = Some(TaskWaitGuard::new(&self.tasks, ep.wq, entry));
            }

            let ticket = self.tasks.prepare_wait(task);
            let should_retry = {
                let _guard = ep.lock.read();
                let inner = ep.inner.lock().unwrap();
                !inner.ready_queue.is_empty()
                    || self.tasks.wait_table().sandbox_epoch()
                        != ep.last_sandbox_epoch.load(Ordering::Acquire)
            };
            if should_retry {
                continue;
            }

            match self.tasks.wait_with_ticket(
                owner,
                thread,
                ticket,
                WaitKind::Interruptible,
                deadline,
            ) {
                WaitResult::Woken => continue,
                WaitResult::TimedOut => {
                    timed_out = true;
                    continue;
                }
                WaitResult::InterruptedBySignal => break EpollWaitOutcome::InterruptedBySignal,
                WaitResult::InterruptedByStop => break EpollWaitOutcome::InterruptedByStop,
            }
        };

        if let Some(g) = attached_guard {
            g.detach(thread);
        }
        Ok(outcome)
    }

    pub(super) fn rescan_all_interests(
        &self,
        vfs: &Vfs,
        ep: &Arc<EpollInstance>,
        observed_epoch: u64,
        thread: &RegisteredThread,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) {
        let items: Vec<(u64, Handle<FileDescription>, u32)> = {
            let _guard = ep.lock.read();
            let inner = ep.inner.lock().unwrap();
            inner
                .by_key
                .iter()
                .filter_map(|(&k, it)| {
                    if it.disabled {
                        None
                    } else {
                        Some((k, it.file, it.events))
                    }
                })
                .collect()
        };

        let mut ready_keys = Vec::new();
        for (key, fh, events) in items {
            if !pin_for_poll(vfs, thread, fh) {
                continue;
            }
            let rev = self.poll_file_readiness(vfs, thread, fh, depth, caller);
            vfs.unpin_file_poll(thread, fh);
            if (rev.bits() & (events | EPOLLERR | EPOLLHUP)) != 0 {
                ready_keys.push(key);
            }
        }

        let _guard = ep.lock.write();
        let mut inner = ep.inner.lock().unwrap();
        for key in ready_keys {
            if let Some(it) = inner.by_key.get_mut(&key)
                && !it.disabled
            {
                it.notify_gen = it.notify_gen.wrapping_add(1);
                if !it.in_ready {
                    it.in_ready = true;
                    inner.ready_queue.push_back(key);
                }
            }
        }
        ep.last_sandbox_epoch
            .fetch_max(observed_epoch, Ordering::AcqRel);
    }

    fn harvest_ready_events(
        &self,
        vfs: &Vfs,
        ep: &Arc<EpollInstance>,
        out: &mut [EpollEvent],
        thread: &RegisteredThread,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> (usize, bool) {
        // Phase 1 (under `EpollReady = 130`): pop a batch of candidate keys. Never more than
        // `out` holds: polling can consume readiness (NVIDIA dataless events), and Linux's
        // `ep_send_events` likewise only polls items it can return.
        let batch_cap = out.len();
        let candidates: Vec<(u64, Handle<FileDescription>, u64)> = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let mut batch = Vec::with_capacity(inner.ready_queue.len().min(batch_cap));
            while batch.len() < batch_cap {
                let Some(key) = inner.ready_queue.pop_front() else {
                    break;
                };
                if let Some(item) = inner.by_key.get_mut(&key) {
                    item.in_ready = false;
                    if !item.disabled {
                        batch.push((key, item.file, item.notify_gen));
                    }
                }
            }
            batch
        };

        if candidates.is_empty() {
            return (0, false);
        }

        // Phase 2 (ZERO locks held): poll current readiness on every candidate!
        let mut polled: Vec<(u64, u64, Option<PollEvents>)> = Vec::with_capacity(candidates.len());
        for (key, fh, snapped_gen) in candidates {
            if !pin_for_poll(vfs, thread, fh) {
                polled.push((key, snapped_gen, None));
                continue;
            }
            let rev = self.poll_file_readiness(vfs, thread, fh, 0, caller);
            vfs.unpin_file_poll(thread, fh);
            polled.push((key, snapped_gen, Some(rev)));
        }

        // Phase 3 (under `EpollReady = 130`): deliver events and apply LT / ET / ONESHOT rules.
        //
        // Undelivered overflow items (and concurrent re-notifications) are re-queued BEFORE
        // delivered level-triggered items so repeated calls with a small `out` buffer
        // round-robin fairly across all ready descriptors without starving any FD.
        // Whenever items remain queued on `ready_queue` after re-insertion, notify `ep.wq`
        // (130 -> 150) and drain deferred wakeups at `held_lock_count() == 0` so concurrent
        // `epoll_wait` sleepers and parent nested epoll instances never hang.
        let mut delivered = 0usize;
        let mut deferred = DeferredList::new();
        let more_ready = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let mut overflow_keys: Vec<u64> = Vec::new();
            let mut delivered_requeue: Vec<u64> = Vec::new();

            for (key, snapped_gen, rev_opt) in polled {
                let Some(item) = inner.by_key.get_mut(&key) else {
                    continue;
                };
                if item.disabled {
                    continue;
                }
                let effective_mask = item.events | EPOLLERR | EPOLLHUP;
                let matched = rev_opt.map_or(0, |r| r.bits() & effective_mask);

                if matched != 0 && delivered < out.len() {
                    out[delivered] = EpollEvent {
                        events: matched,
                        data: item.data,
                    };
                    delivered += 1;

                    if (item.events & EPOLLONESHOT) != 0 {
                        item.disabled = true;
                    } else if ((item.events & EPOLLET) == 0 || item.notify_gen != snapped_gen)
                        && !item.in_ready
                    {
                        item.in_ready = true;
                        delivered_requeue.push(key);
                    }
                } else if matched != 0 && delivered >= out.len() {
                    // Caller's output buffer filled: preserve remaining ready item ahead of
                    // already-delivered LT items!
                    if !item.in_ready {
                        item.in_ready = true;
                        overflow_keys.push(key);
                    }
                } else if item.notify_gen != snapped_gen && !item.in_ready {
                    // Concurrent wakeup arrived during Phase 2: re-check on next pass!
                    item.in_ready = true;
                    overflow_keys.push(key);
                }
            }

            let requeued_any = !overflow_keys.is_empty() || !delivered_requeue.is_empty();
            // Push undelivered overflow keys to the front in reverse order (preserving FIFO
            // ahead of both untouched ready items and newly re-appended LT items).
            for key in overflow_keys.into_iter().rev() {
                inner.ready_queue.push_front(key);
            }
            // Append delivered LT / re-notified ET keys at the back for fair round-robin.
            for key in delivered_requeue {
                inner.ready_queue.push_back(key);
            }

            let has_more = !inner.ready_queue.is_empty();
            if has_more && (delivered > 0 || requeued_any) {
                let _ = self.tasks.wait_table().notify(
                    ep.wq,
                    (PollEvents::IN | PollEvents::RDNORM).bits(),
                    thread,
                    &mut deferred,
                );
            }
            has_more
        };

        if !deferred.is_empty() {
            self.drain_deferred(thread, &mut deferred);
        }

        (delivered, more_ready)
    }
}
