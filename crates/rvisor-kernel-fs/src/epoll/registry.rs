//! Core `EpollInstance`, [`EpollRegistry`], deferred wakeup draining, `FileOps`,
//! `FileReleaseHook`, and snapshot/restore support.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{FileDescription, Task, ThreadGroup, WaitEntry, WaitQueue};
use rvisor_kernel_table::{DeferredList, GlobalLock, Handle, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{DeferredAction, EpollWakeDrainer, TaskTables};

use crate::abi::{PollEvents, Stat};
use crate::file::FileReleaseHook;
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps};
use crate::vfs::Vfs;

use super::graph::EpollGraph;
use super::{
    EPOLL_CLOEXEC, EPOLLERR, EPOLLHUP, EpollEvent, ListenerCleanup, MAX_DEFERRED_HOPS,
    MAX_EPOLL_NESTING_DEPTH, pin_for_poll,
};

pub(super) struct EpollInterest {
    pub(super) fd: u32,
    pub(super) file: Handle<FileDescription>,
    pub(super) target_epoll_id: Option<u64>,
    pub(super) events: u32,
    pub(super) data: u64,
    pub(super) disabled: bool,
    pub(super) in_ready: bool,
    pub(super) notify_gen: u64,
    pub(super) wq_entries: Vec<(Handle<WaitQueue>, Handle<WaitEntry>)>,
    pub(super) listener: Option<ListenerCleanup>,
}

pub(super) struct EpollInner {
    pub(super) by_key: HashMap<u64, EpollInterest>,
    pub(super) by_fd_file: HashMap<(u32, Handle<FileDescription>), u64>,
    pub(super) ready_queue: VecDeque<u64>,
}

pub(super) struct EpollInstance {
    pub(super) id: u64,
    pub(super) lock: GlobalLock,
    pub(super) inner: Mutex<EpollInner>,
    pub(super) wq: Handle<WaitQueue>,
    pub(super) last_sandbox_epoch: AtomicU64,
}

impl EpollInstance {
    fn new(id: u64, wq: Handle<WaitQueue>, initial_epoch: u64) -> Self {
        Self {
            id,
            lock: GlobalLock::new(LockLevel::EpollReady),
            inner: Mutex::new(EpollInner {
                by_key: HashMap::new(),
                by_fd_file: HashMap::new(),
                ready_queue: VecDeque::new(),
            }),
            wq,
            last_sandbox_epoch: AtomicU64::new(initial_epoch),
        }
    }
}

type FileWatchMap = HashMap<Handle<FileDescription>, Vec<(u64, u64)>>;

/// Sandbox-wide `epoll` registry implementing [`FileOps`] for [`FileKind::EPOLL`] and
/// [`FileReleaseHook`] for automatic cleanup of closed monitored file descriptions.
pub struct EpollRegistry {
    next_epoll_id: AtomicU64,
    pub(super) next_interest_key: AtomicU64,
    instances: RwLock<HashMap<u64, Arc<EpollInstance>>>,
    /// Reverse index: monitored `Handle<FileDescription>` -> list of `(epoll_id, key)`
    /// for automatic removal when the monitored `FileDescription` is finally released.
    pub(super) file_watches: Mutex<FileWatchMap>,
    pub(super) graph: Mutex<EpollGraph>,
    pub(super) tasks: Arc<TaskTables>,
}

impl EpollRegistry {
    pub fn new(tasks: Arc<TaskTables>) -> Arc<Self> {
        Arc::new(Self {
            next_epoll_id: AtomicU64::new(1),
            next_interest_key: AtomicU64::new(1),
            instances: RwLock::new(HashMap::new()),
            file_watches: Mutex::new(HashMap::new()),
            graph: Mutex::new(EpollGraph::default()),
            tasks,
        })
    }

    /// Validate `epoll_create1` flags (`0` or `EPOLL_CLOEXEC`).
    #[inline]
    pub fn validate_create_flags(flags: u32) -> Result<(), Errno> {
        if (flags & !EPOLL_CLOEXEC) != 0 {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Create a fresh epoll instance and return its `epoll_id` (stored in `FileDescMeta::backend_id`).
    pub fn create(&self, thread: &RegisteredThread) -> Result<u64, Errno> {
        let wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(host_to_errno)?;
        let epoch = self.tasks.wait_table().sandbox_epoch();
        let id = self.next_epoll_id.fetch_add(1, Ordering::Relaxed);
        let inst = Arc::new(EpollInstance::new(id, wq, epoch));
        self.instances.write().unwrap().insert(id, inst);
        Ok(id)
    }

    #[inline]
    pub(super) fn get(&self, id: u64) -> Option<Arc<EpollInstance>> {
        self.instances.read().unwrap().get(&id).cloned()
    }

    /// Number of currently live epoll instances (for diagnostics / leak tests).
    #[inline]
    pub fn active_instance_count(&self) -> usize {
        self.instances.read().unwrap().len()
    }

    /// Number of registered interest entries on `epoll_id` (for diagnostics / tests).
    pub fn interest_count(&self, epoll_id: u64) -> usize {
        let Some(ep) = self.get(epoll_id) else {
            return 0;
        };
        let _guard = ep.lock.read();
        ep.inner.lock().unwrap().by_key.len()
    }

    /// Drain all deferred `EpollWake` actions from `deferred` strictly outside all locks
    /// (`held_lock_count() == 0`), propagating nested epoll-in-epoll wakeups cleanly.
    pub fn drain_deferred(&self, thread: &RegisteredThread, deferred: &mut DeferredList) -> usize {
        assert_eq!(
            held_lock_count(),
            0,
            "EpollRegistry::drain_deferred must be called with zero kernel locks held (holding {})",
            held_lock_count()
        );
        let mut total = 0usize;
        let mut hops = 0usize;
        while !deferred.is_empty() && hops < MAX_DEFERRED_HOPS {
            let mut next_deferred = DeferredList::new();
            total += self
                .tasks
                .wait_table()
                .drain_deferred(deferred, thread, |action| {
                    if let DeferredAction::EpollWake {
                        target,
                        key,
                        events,
                        ..
                    } = action
                    {
                        self.notify_interest(
                            target,
                            key,
                            PollEvents(events),
                            thread,
                            &mut next_deferred,
                        );
                    }
                });
            *deferred = next_deferred;
            hops += 1;
        }
        // Drain any residual items beyond hop limit to avoid leaking pool entries.
        if !deferred.is_empty() {
            let _ = self
                .tasks
                .wait_table()
                .drain_deferred(deferred, thread, |_| {});
        }
        total
    }

    /// Mark interest `(epoll_id, key)` ready under `LockLevel::EpollReady (130)` and
    /// notify this epoll's own `WaitQueue (150)` (deferring any parent epoll wakeups
    /// onto `next_deferred`).
    pub fn notify_interest(
        &self,
        epoll_id: u64,
        key: u64,
        events: PollEvents,
        thread: &RegisteredThread,
        next_deferred: &mut DeferredList,
    ) {
        let Some(ep) = self.get(epoll_id) else {
            return;
        };
        let _guard = ep.lock.write();
        let mut inner = ep.inner.lock().unwrap();
        let Some(item) = inner.by_key.get_mut(&key) else {
            return;
        };
        if item.disabled {
            return;
        }
        let events = events.with_norm_aliases();
        let mask = item.events | EPOLLERR | EPOLLHUP;
        if events.bits() != 0 && (events.bits() & mask) == 0 {
            return;
        }
        item.notify_gen = item.notify_gen.wrapping_add(1);
        if !item.in_ready {
            item.in_ready = true;
            inner.ready_queue.push_back(key);
        }
        let _ = self.tasks.wait_table().notify(
            ep.wq,
            (PollEvents::IN | PollEvents::RDNORM).bits(),
            thread,
            next_deferred,
        );
    }

    /// Poll a pinned `FileDescription` safely outside `EpollReady`, returning the
    /// backend's raw [`FileOps::poll_readiness`] mask without synthesizing `RDNORM`/`WRNORM`
    /// aliases (used by `Vfs::poll_readiness`).
    pub(crate) fn poll_file_readiness_raw(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        let mut child_epoll_id = None;
        let mut basic_mask = PollEvents::EMPTY;
        let ok = vfs.with_pinned_file_ops(thread, file, |ops, ctx| {
            if let Some(ep_id) = ops.epoll_instance_id(ctx) {
                child_epoll_id = Some(ep_id);
            } else if ctx.kind == FileKind::SIGNALFD {
                basic_mask = vfs
                    .signalfd_store()
                    .poll_readiness_for(ctx.backend_id, caller);
            } else {
                basic_mask = ops.poll_readiness(ctx);
            }
            Ok(())
        });
        if ok.is_err() {
            return PollEvents::NVAL;
        }
        let Some(ep_id) = child_epoll_id else {
            return basic_mask;
        };
        if depth > MAX_EPOLL_NESTING_DEPTH {
            return PollEvents::EMPTY;
        }
        self.poll_nested_epoll_readiness(vfs, thread, ep_id, depth, caller)
    }

    /// Poll a pinned `FileDescription` safely outside `EpollReady`, handling nested
    /// epoll instances accurately up to [`MAX_EPOLL_NESTING_DEPTH`] and normalizing
    /// `POLLIN -> POLLRDNORM` / `POLLOUT -> POLLWRNORM` at `poll`/`select`/`epoll`
    /// delivery boundaries.
    pub(crate) fn poll_file_readiness(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        self.poll_file_readiness_raw(vfs, thread, file, depth, caller)
            .with_norm_aliases()
    }

    fn poll_nested_epoll_readiness(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        ep_id: u64,
        depth: usize,
        caller: Option<(Handle<Task>, Handle<ThreadGroup>)>,
    ) -> PollEvents {
        let Some(ep) = self.get(ep_id) else {
            return PollEvents::NVAL;
        };
        // Check clone rescan on nested epoll too!
        let cur_epoch = self.tasks.wait_table().sandbox_epoch();
        if ep.last_sandbox_epoch.load(Ordering::Acquire) != cur_epoch {
            self.rescan_all_interests(vfs, &ep, cur_epoch, thread, depth + 1, caller);
        }

        // Snapshot candidate ready entries under `EpollReady (130)` then drop lock!
        let candidates: Vec<(u64, Handle<FileDescription>, u32, u64)> = {
            let _guard = ep.lock.read();
            let inner = ep.inner.lock().unwrap();
            inner
                .ready_queue
                .iter()
                .filter_map(|&k| {
                    let it = inner.by_key.get(&k)?;
                    if it.disabled {
                        return None;
                    }
                    Some((k, it.file, it.events, it.notify_gen))
                })
                .collect()
        };

        if candidates.is_empty() {
            return PollEvents::EMPTY;
        }

        // Verify outside ALL locks whether any candidate is actually ready right now.
        let mut stale_keys: Vec<(u64, u64)> = Vec::new();
        for (key, fh, mask, snapped_gen) in candidates {
            if !pin_for_poll(vfs, thread, fh) {
                stale_keys.push((key, snapped_gen));
                continue;
            }
            let rev = self.poll_file_readiness(vfs, thread, fh, depth + 1, caller);
            vfs.unpin_file_poll(thread, fh);
            if (rev.bits() & (mask | EPOLLERR | EPOLLHUP)) != 0 {
                return PollEvents::IN | PollEvents::RDNORM;
            }
            stale_keys.push((key, snapped_gen));
        }

        // Prune candidates that were verified unready (unless concurrently re-notified).
        {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            let mut to_remove = HashSet::new();
            for (key, snapped_gen) in stale_keys {
                if let Some(it) = inner.by_key.get_mut(&key)
                    && it.notify_gen == snapped_gen
                    && it.in_ready
                {
                    it.in_ready = false;
                    to_remove.insert(key);
                }
            }
            if !to_remove.is_empty() {
                inner.ready_queue.retain(|k| !to_remove.contains(k));
            }
        }

        PollEvents::EMPTY
    }

    pub(super) fn remove_file_watch(&self, file: Handle<FileDescription>, epoll_id: u64, key: u64) {
        let mut watches = self.file_watches.lock().unwrap();
        if let Some(list) = watches.get_mut(&file) {
            list.retain(|&(e, k)| !(e == epoll_id && k == key));
            if list.is_empty() {
                watches.remove(&file);
            }
        }
    }

    pub(crate) fn release_instance(&self, epoll_id: u64, thread: &RegisteredThread) {
        let Some(ep) = self.instances.write().unwrap().remove(&epoll_id) else {
            return;
        };

        let drained: Vec<(u64, EpollInterest)> = {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            inner.by_fd_file.clear();
            inner.ready_queue.clear();
            inner.by_key.drain().collect()
        };

        self.graph.lock().unwrap().remove_node(epoll_id);

        for (key, item) in drained {
            self.remove_file_watch(item.file, epoll_id, key);
            for (q, e) in item.wq_entries {
                let _ = self.tasks.wait_table().detach(q, e, thread);
            }
            if let Some(l) = item.listener {
                l.unregister(thread);
            }
        }

        self.tasks.wait_table().destroy_queue(ep.wq, thread);
    }

    /// Snapshot all registered interest entries for `epoll_id` in deterministic order.
    pub(crate) fn snapshot_interests(&self, epoll_id: u64) -> Option<Vec<EpollInterestSnapshot>> {
        let ep = self.get(epoll_id)?;
        let _guard = ep.lock.read();
        let inner = ep.inner.lock().unwrap();
        let mut out: Vec<EpollInterestSnapshot> = inner
            .by_key
            .values()
            .map(|it| EpollInterestSnapshot {
                fd: it.fd,
                file: it.file,
                events: it.events,
                data: it.data,
                disabled: it.disabled,
            })
            .collect();
        out.sort_by_key(|e| (e.fd, e.file.index, e.file.generation));
        Some(out)
    }

    /// Restore a single interest entry onto `epoll_id` watching `target_file` at `fd`.
    /// Must be called with `held_lock_count() == 0`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore_interest(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        epoll_id: u64,
        fd: u32,
        target_file: Handle<FileDescription>,
        ev: EpollEvent,
        disabled: bool,
    ) -> Result<(), Errno> {
        let ep = self.get(epoll_id).ok_or(Errno::EBADF)?;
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
        self.ctl_add(vfs, thread, &ep, fd, target_file, target_ep_id, ev, None)?;
        if disabled {
            let _guard = ep.lock.write();
            let mut inner = ep.inner.lock().unwrap();
            if let Some(&key) = inner.by_fd_file.get(&(fd, target_file)) {
                if let Some(it) = inner.by_key.get_mut(&key) {
                    it.disabled = true;
                    it.in_ready = false;
                }
                inner.ready_queue.retain(|&k| k != key);
            }
        }
        Ok(())
    }
}

/// Internal snapshot view of a registered `epoll` interest entry.
pub(crate) struct EpollInterestSnapshot {
    pub fd: u32,
    pub file: Handle<FileDescription>,
    pub events: u32,
    pub data: u64,
    pub disabled: bool,
}

impl EpollWakeDrainer for EpollRegistry {
    fn drain_deferred(&self, thread: &RegisteredThread, deferred: &mut DeferredList) {
        EpollRegistry::drain_deferred(self, thread, deferred);
    }
}

impl FileReleaseHook for EpollRegistry {
    fn on_file_release(&self, thread: &RegisteredThread, file: Handle<FileDescription>) {
        let watches = self.file_watches.lock().unwrap().remove(&file);
        let Some(watches) = watches else {
            return;
        };
        for (epoll_id, key) in watches {
            let Some(ep) = self.get(epoll_id) else {
                continue;
            };
            let removed = {
                let _guard = ep.lock.write();
                let mut inner = ep.inner.lock().unwrap();
                if let Some(item) = inner.by_key.remove(&key) {
                    inner.by_fd_file.remove(&(item.fd, item.file));
                    inner.ready_queue.retain(|&rk| rk != key);
                    Some(item)
                } else {
                    None
                }
            };
            if let Some(item) = removed {
                if let Some(child_ep) = item.target_epoll_id {
                    self.graph.lock().unwrap().remove_edge(epoll_id, child_ep);
                }
                for (q, e) in item.wq_entries {
                    let _ = self.tasks.wait_table().detach(q, e, thread);
                }
                if let Some(l) = item.listener {
                    l.unregister(thread);
                }
            }
        }
    }
}

impl FileOps for EpollRegistry {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        let Some(ep) = self.get(ctx.backend_id) else {
            return PollEvents::NVAL;
        };
        let cur_epoch = self.tasks.wait_table().sandbox_epoch();
        let _guard = ep.lock.read();
        let inner = ep.inner.lock().unwrap();
        let has_enabled_ready = inner
            .ready_queue
            .iter()
            .any(|k| inner.by_key.get(k).is_some_and(|it| !it.disabled));
        if has_enabled_ready {
            return PollEvents::IN | PollEvents::RDNORM;
        }
        if ep.last_sandbox_epoch.load(Ordering::Acquire) != cur_epoch
            && inner.by_key.values().any(|it| !it.disabled)
        {
            return PollEvents::IN | PollEvents::RDNORM;
        }
        PollEvents::EMPTY
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.release_instance(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(Stat {
            dev: 0,
            ino: ctx.backend_id,
            mode: 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            size: 0,
            blksize: 4096,
            blocks: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        })
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match self.get(ctx.backend_id) {
            Some(ep) => vec![ep.wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }

    fn epoll_instance_id(&self, ctx: &FileOpContext<'_>) -> Option<u64> {
        Some(ctx.backend_id)
    }
}
