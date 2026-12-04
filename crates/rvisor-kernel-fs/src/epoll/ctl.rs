//! `epoll_ctl(2)` interest registration, modification, and deletion.

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FileDescription, Task, ThreadGroup, WaitEntry, WaitQueue};
use rvisor_kernel_table::{DeferredList, Handle, RegisteredThread};
use rvisor_kernel_task::WakeKind;

use crate::abi::PollEvents;
use crate::fd_table::FdTable;
use crate::name::host_to_errno;
use crate::ops::FileKind;
use crate::vfs::Vfs;

use super::registry::{EpollInstance, EpollInterest, EpollRegistry};
use super::{
    EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLERR, EPOLLET, EPOLLEXCLUSIVE, EPOLLHUP,
    EPOLLIN, EPOLLOUT, EPOLLWAKEUP, EpollEvent, EpollWakeBridge, ListenerCleanup,
};

impl EpollRegistry {
    /// Perform an `epoll_ctl(epfd, op, fd, event)` operation (`EPOLL_CTL_ADD`,
    /// `EPOLL_CTL_MOD`, `EPOLL_CTL_DEL`).
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_ctl(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
    ) -> Result<(), Errno> {
        self.epoll_ctl_with_caller(vfs, thread, fd_table, epfd, op, fd, event, None)
    }

    /// Perform an `epoll_ctl(epfd, op, fd, event)` operation with an optional calling
    /// `(task, thread_group)` context for task-relative descriptors (`signalfd`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn epoll_ctl_with_caller(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> Result<(), Errno> {
        let ep_pinned = fd_table.get_and_pin(thread, vfs.file_table(), epfd)?;
        let res = (|| {
            let target_pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
            let target_res = (|| {
                let target_file = target_pinned.handle();
                // Linux `do_epoll_ctl()` checks target epoll support (`EPERM`) BEFORE
                // checking whether `epfd` is actually an epoll instance (`EINVAL`) or
                // whether `op` is valid (`EINVAL`).
                let mut supports = false;
                let mut target_ep_id = None;
                vfs.with_pinned_file_ops(thread, target_file, |ops, ctx| {
                    supports = ops.supports_epoll(ctx);
                    target_ep_id = ops.epoll_instance_id(ctx);
                    Ok(())
                })?;
                if !supports {
                    return Err(Errno::EPERM);
                }

                let ep_id = {
                    let mut found = None;
                    vfs.with_pinned_file_ops(thread, ep_pinned.handle(), |ops, ctx| {
                        found = ops.epoll_instance_id(ctx);
                        Ok(())
                    })?;
                    found.ok_or(Errno::EINVAL)?
                };
                let ep = self.get(ep_id).ok_or(Errno::EBADF)?;

                if target_file == ep_pinned.handle() || target_ep_id == Some(ep_id) {
                    return Err(Errno::EINVAL);
                }

                // Linux `EPOLLEXCLUSIVE_OK_BITS`: only these bits may be combined
                // with `EPOLLEXCLUSIVE` in `EPOLL_CTL_ADD`.
                const EPOLLEXCLUSIVE_OK_BITS: u32 = EPOLLIN
                    | EPOLLOUT
                    | EPOLLERR
                    | EPOLLHUP
                    | EPOLLWAKEUP
                    | EPOLLET
                    | EPOLLEXCLUSIVE;

                match op {
                    EPOLL_CTL_ADD => {
                        let ev = event.ok_or(Errno::EINVAL)?;
                        if (ev.events & EPOLLEXCLUSIVE) != 0
                            && ((ev.events & !EPOLLEXCLUSIVE_OK_BITS) != 0
                                || target_ep_id.is_some())
                        {
                            return Err(Errno::EINVAL);
                        }
                        self.ctl_add(vfs, thread, &ep, fd, target_file, target_ep_id, ev, caller)
                    }
                    EPOLL_CTL_MOD => {
                        let ev = event.ok_or(Errno::EINVAL)?;
                        if (ev.events & EPOLLEXCLUSIVE) != 0 {
                            return Err(Errno::EINVAL);
                        }
                        self.ctl_mod(vfs, thread, &ep, fd, target_file, ev, caller)
                    }
                    EPOLL_CTL_DEL => self.ctl_del(thread, &ep, fd, target_file),
                    _ => Err(Errno::EINVAL),
                }
            })();
            vfs.unpin_file(thread, target_pinned);
            target_res
        })();
        vfs.unpin_file(thread, ep_pinned);
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn ctl_add(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        ep: &Arc<EpollInstance>,
        fd: u32,
        target_file: Handle<FileDescription>,
        target_epoll_id: Option<u64>,
        ev: EpollEvent,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> Result<(), Errno> {
        // 1. Validate cycle / nesting depth BEFORE mutating epoll state.
        if let Some(child_ep) = target_epoll_id {
            self.graph.lock().unwrap().try_add_edge(ep.id, child_ep)?;
        }

        // 2. Reserve interest entry under `EpollReady (130)`.
        let key = self.next_interest_key.fetch_add(1, Ordering::Relaxed);
        let inserted = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let std::collections::hash_map::Entry::Vacant(e) =
                inner.by_fd_file.entry((fd, target_file))
            {
                e.insert(key);
                inner.by_key.insert(
                    key,
                    EpollInterest {
                        fd,
                        file: target_file,
                        target_epoll_id,
                        events: ev.events,
                        data: ev.data,
                        disabled: false,
                        in_ready: false,
                        notify_gen: 0,
                        wq_entries: Vec::new(),
                        listener: None,
                    },
                );
                true
            } else {
                false
            }
        };
        if !inserted {
            if let Some(child_ep) = target_epoll_id {
                self.graph.lock().unwrap().remove_edge(ep.id, child_ep);
            }
            return Err(Errno::EEXIST);
        }

        // Register reverse watch for auto-removal on `FileDescription` release.
        self.file_watches
            .lock()
            .unwrap()
            .entry(target_file)
            .or_default()
            .push((ep.id, key));

        // 3. Attach to target's wait queues (or `ReadinessListener`) strictly OUTSIDE `EpollReady`!
        let mut wqs = Vec::new();
        let mut wq_err = None;
        let _ = vfs.with_pinned_file_ops(thread, target_file, |ops, ctx| {
            if ctx.kind == FileKind::SIGNALFD {
                match vfs
                    .signalfd_store()
                    .wait_queue_for(ctx.backend_id, caller, thread)
                {
                    Ok(Some(wq)) => wqs.push(wq),
                    Ok(None) => {}
                    Err(e) => wq_err = Some(e),
                }
            } else {
                wqs = ops.wait_queues(ctx);
            }
            Ok(())
        });
        if let Some(e) = wq_err {
            self.rollback_interest(ep, fd, target_file, key, target_epoll_id);
            return Err(e);
        }

        let mut attached_wq: Vec<(Handle<WaitQueue>, Handle<WaitEntry>)> = Vec::new();
        let mut attached_listener: Option<ListenerCleanup> = None;

        if !wqs.is_empty() {
            for q in wqs {
                match self.tasks.wait_table().attach(
                    q,
                    WakeKind::Epoll { target: ep.id, key },
                    0,
                    0,
                    thread,
                ) {
                    Ok(we) => attached_wq.push((q, we)),
                    Err(e) => {
                        for (oq, oe) in attached_wq {
                            let _ = self.tasks.wait_table().detach(oq, oe, thread);
                        }
                        self.rollback_interest(ep, fd, target_file, key, target_epoll_id);
                        return Err(host_to_errno(e));
                    }
                }
            }
        } else {
            let mut reg_err = None;
            let _ = vfs.with_pinned_file_ops(thread, target_file, |ops, ctx| {
                let bridge = Arc::new(EpollWakeBridge {
                    registry: Arc::downgrade(self),
                    epoll_id: ep.id,
                    key,
                });
                match ops.register_waiter(ctx, bridge) {
                    Ok(token) => {
                        if let Some(ops_arc) = vfs.ops_registry().get(ctx.kind) {
                            attached_listener = Some(ListenerCleanup {
                                ops: ops_arc,
                                file: target_file,
                                kind: ctx.kind,
                                backend_id: ctx.backend_id,
                                backend_aux: ctx.backend_aux,
                                token,
                            });
                        }
                    }
                    Err(e) => reg_err = Some(e),
                }
                Ok(())
            });
            if let Some(e) = reg_err {
                self.rollback_interest(ep, fd, target_file, key, target_epoll_id);
                return Err(e);
            }
        }

        // 4. Check initial readiness strictly OUTSIDE `EpollReady (130)`!
        let initial = self.poll_file_readiness(vfs, thread, target_file, 0, caller);

        // 5. Commit attachments and initial readiness under `EpollReady (130)`.
        let mut deferred = DeferredList::new();
        let mut orphan_wq = Vec::new();
        let mut orphan_listener = None;
        let mut orphaned = false;
        {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let Some(item) = inner.by_key.get_mut(&key) {
                item.wq_entries = attached_wq;
                item.listener = attached_listener;
                let mask = item.events | EPOLLERR | EPOLLHUP;
                if !item.disabled && (initial.bits() & mask) != 0 {
                    item.notify_gen = item.notify_gen.wrapping_add(1);
                    if !item.in_ready {
                        item.in_ready = true;
                        inner.ready_queue.push_back(key);
                    }
                    let _ = self.tasks.wait_table().notify(
                        ep.wq,
                        (PollEvents::IN | PollEvents::RDNORM).bits(),
                        thread,
                        &mut deferred,
                    );
                }
            } else {
                // Concurrently deleted before we committed attachments.
                orphaned = true;
                orphan_wq = attached_wq;
                orphan_listener = attached_listener;
            }
        }

        if orphaned {
            self.remove_file_watch(target_file, ep.id, key);
        }
        for (q, e) in orphan_wq {
            let _ = self.tasks.wait_table().detach(q, e, thread);
        }
        if let Some(l) = orphan_listener {
            l.unregister(thread);
        }
        if !deferred.is_empty() {
            self.drain_deferred(thread, &mut deferred);
        }
        Ok(())
    }

    fn rollback_interest(
        &self,
        ep: &EpollInstance,
        fd: u32,
        file: Handle<FileDescription>,
        key: u64,
        target_epoll_id: Option<u64>,
    ) {
        let removed_key = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if inner.by_fd_file.get(&(fd, file)) == Some(&key) {
                inner.by_fd_file.remove(&(fd, file));
            }
            inner.ready_queue.retain(|&k| k != key);
            inner.by_key.remove(&key).is_some()
        };
        self.remove_file_watch(file, ep.id, key);
        if removed_key && let Some(child_ep) = target_epoll_id {
            self.graph.lock().unwrap().remove_edge(ep.id, child_ep);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ctl_mod(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        ep: &Arc<EpollInstance>,
        fd: u32,
        target_file: Handle<FileDescription>,
        ev: EpollEvent,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> Result<(), Errno> {
        let key = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let Some(&k) = inner.by_fd_file.get(&(fd, target_file)) else {
                return Err(Errno::ENOENT);
            };
            if let Some(item) = inner.by_key.get_mut(&k) {
                if (item.events & EPOLLEXCLUSIVE) != 0 {
                    return Err(Errno::EINVAL);
                }
                item.events = ev.events;
                item.data = ev.data;
                item.disabled = false; // Re-arms `EPOLLONESHOT`!
            }
            k
        };

        // Re-check readiness OUTSIDE `EpollReady (130)`.
        let cur = self.poll_file_readiness(vfs, thread, target_file, 0, caller);

        let mut deferred = DeferredList::new();
        {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let Some(item) = inner.by_key.get_mut(&key) {
                let mask = item.events | EPOLLERR | EPOLLHUP;
                if !item.disabled && (cur.bits() & mask) != 0 {
                    item.notify_gen = item.notify_gen.wrapping_add(1);
                    if !item.in_ready {
                        item.in_ready = true;
                        inner.ready_queue.push_back(key);
                    }
                    let _ = self.tasks.wait_table().notify(
                        ep.wq,
                        (PollEvents::IN | PollEvents::RDNORM).bits(),
                        thread,
                        &mut deferred,
                    );
                }
            }
        }
        if !deferred.is_empty() {
            self.drain_deferred(thread, &mut deferred);
        }
        Ok(())
    }

    fn ctl_del(
        &self,
        thread: &RegisteredThread,
        ep: &Arc<EpollInstance>,
        fd: u32,
        target_file: Handle<FileDescription>,
    ) -> Result<(), Errno> {
        let (key, removed) = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let Some(k) = inner.by_fd_file.remove(&(fd, target_file)) else {
                return Err(Errno::ENOENT);
            };
            let item = inner.by_key.remove(&k);
            inner.ready_queue.retain(|&rk| rk != k);
            (k, item)
        };

        self.remove_file_watch(target_file, ep.id, key);
        if let Some(item) = removed {
            if let Some(child_ep) = item.target_epoll_id {
                self.graph.lock().unwrap().remove_edge(ep.id, child_ep);
            }
            for (q, e) in item.wq_entries {
                let _ = self.tasks.wait_table().detach(q, e, thread);
            }
            if let Some(l) = item.listener {
                l.unregister(thread);
            }
        }
        Ok(())
    }
}
