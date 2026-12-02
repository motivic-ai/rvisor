//! Columnar intrusive wait table (`WaitQueue` / `WaitEntry`) and table-backed
//! deferred wakes (Guard Form 2, `LockLevel::WaitQueue`).
//!
//! # Locking and Deferral Rules
//! - Each [`WaitQueue`] row is locked at [`LockLevel::WaitQueue`] (the innermost
//!   leaf lock level, using a cache-line-padded lock column).
//! - [`WaitEntry`] links live in a [`ContainerGuardedColumn`] paired with an
//!   [`OwnerColumn<WaitEntry, WaitQueue>`] (Guard Form 2).
//! - Wake kinds form a closed set (zero heap closures):
//!   - [`WakeKind::Task`]: woken directly inline under `LockLevel::WaitQueue`.
//!   - [`WakeKind::Epoll`] and [`WakeKind::Async`]: NEVER invoked under
//!     `LockLevel::WaitQueue` or any subsystem lock; chained onto the caller's
//!     table-backed [`DeferredList`] and executed ONLY when drained with
//!     `held_lock_count() == 0`.
//! - Every queue and entry records a `sandbox_epoch: u64` (Issue #13) so cloned
//!   sandboxes can distinguish pre-clone vs post-clone wakes cleanly.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rvisor_kernel_core::kind::{SignalHandlers, Task, WaitEntry, WaitQueue};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    CachePadded, ContainerGuardedColumn, DeferredList, DeferredPool, FrozenColumn, GuardedColumn,
    Handle, ListHead, ListLinks, LockColumn, OwnerColumn, RegisteredThread, Table, TableConfig,
    TableSet, define_plain,
};

use crate::wait::TaskWaiterTable;

/// Exclusive task wakeup flag (`EPOLLEXCLUSIVE` / single-waiter wake).
pub const WAIT_FLAG_EXCLUSIVE: u32 = 1 << 0;
/// One-shot registration hint (`EPOLLONESHOT`).
pub const WAIT_FLAG_ONE_SHOT: u32 = 1 << 1;

const WAKE_KIND_TASK: u32 = 1;
const WAKE_KIND_EPOLL: u32 = 2;
const WAKE_KIND_ASYNC: u32 = 3;

const DEFERRED_EPOLL_WAKE: u32 = 1;
const DEFERRED_ASYNC_WAKE: u32 = 2;
const DEFERRED_RELEASE_SIGHAND: u32 = 3;
const DEFERRED_RELEASE_OBJECT: u32 = 4;

/// Closed set of wake kinds attachable to a [`WaitQueue`] (zero heap closures).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WakeKind {
    /// Wake a guest task directly inline under `LockLevel::WaitQueue`.
    Task { task: Handle<Task> },
    /// Notify an epoll instance (always deferred onto caller's `DeferredList`).
    Epoll { target: u64, key: u64 },
    /// Deliver an `O_ASYNC` / `SIGIO` notification (always deferred onto caller's `DeferredList`).
    Async { target: u64, key: u64 },
}

define_plain! {
    /// Per-[`WaitQueue`] guarded state (40 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct WaitQueueState {
        pub entries: ListHead<WaitEntry>,
        pub sandbox_epoch: u64,
        pub notify_seq: u64,
    }
}

const _: () = {
    assert!(core::mem::size_of::<WaitQueueState>() == 40);
};

define_plain! {
    /// Immutable registration specification for one [`WaitEntry`] (48 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct WaitEntrySpec {
        /// Task handle when `kind == WAKE_KIND_TASK`; `Handle::INVALID` otherwise.
        pub task: Handle<Task>,
        /// Target object/instance identifier for `Epoll` or `Async`.
        pub target: u64,
        /// Per-registration key/cookie for `Epoll` or `Async`.
        pub key: u64,
        /// Sandbox epoch at the time this entry was attached.
        pub sandbox_epoch: u64,
        /// Encoded wake kind (`WAKE_KIND_TASK`, `WAKE_KIND_EPOLL`, `WAKE_KIND_ASYNC`).
        pub kind: u32,
        /// Bitmask of subscribed events (`0` = match all events).
        pub interest_mask: u32,
        /// Registration flags (`WAIT_FLAG_*`).
        pub flags: u32,
        pub _pad: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<WaitEntrySpec>() == 48);
};

define_plain! {
    /// Table-backed deferred work payload stored in `DeferredPool<DeferredItem>`
    /// (48 bytes, zero padding).
    ///
    /// Carries deferred `Epoll`/`Async` wakes AND deferred zero-refcount
    /// releases so snapshots automatically preserve undrained deferred work.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct DeferredItem {
        pub entry: Handle<WaitEntry>,
        pub queue: Handle<WaitQueue>,
        pub target: u64,
        pub key: u64,
        pub sandbox_epoch: u64,
        pub kind: u32,
        pub events_or_aux: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<DeferredItem>() == 48);
};

/// Decoded deferred work action executed with zero kernel locks held.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DeferredAction {
    /// Deferred epoll readiness notification.
    EpollWake {
        entry: Handle<WaitEntry>,
        queue: Handle<WaitQueue>,
        target: u64,
        key: u64,
        sandbox_epoch: u64,
        events: u32,
    },
    /// Deferred `O_ASYNC` / `SIGIO` notification.
    AsyncWake {
        entry: Handle<WaitEntry>,
        queue: Handle<WaitQueue>,
        target: u64,
        key: u64,
        sandbox_epoch: u64,
        events: u32,
    },
    /// Deferred release of a `SignalHandlers` row whose refcount reached zero.
    ReleaseSignalHandlers(Handle<SignalHandlers>),
    /// Deferred release of a higher-tier counted kernel object (`kind_id` + raw handle).
    ReleaseObject { kind_id: u16, raw_handle: u64 },
}

impl DeferredItem {
    #[inline]
    pub const fn epoll_wake(
        entry: Handle<WaitEntry>,
        queue: Handle<WaitQueue>,
        target: u64,
        key: u64,
        sandbox_epoch: u64,
        events: u32,
    ) -> Self {
        Self {
            entry,
            queue,
            target,
            key,
            sandbox_epoch,
            kind: DEFERRED_EPOLL_WAKE,
            events_or_aux: events,
        }
    }

    #[inline]
    pub const fn async_wake(
        entry: Handle<WaitEntry>,
        queue: Handle<WaitQueue>,
        target: u64,
        key: u64,
        sandbox_epoch: u64,
        events: u32,
    ) -> Self {
        Self {
            entry,
            queue,
            target,
            key,
            sandbox_epoch,
            kind: DEFERRED_ASYNC_WAKE,
            events_or_aux: events,
        }
    }

    #[inline]
    pub const fn release_signal_handlers(handle: Handle<SignalHandlers>) -> Self {
        Self {
            entry: Handle::INVALID,
            queue: Handle::INVALID,
            target: handle.to_u64(),
            key: 0,
            sandbox_epoch: 0,
            kind: DEFERRED_RELEASE_SIGHAND,
            events_or_aux: 0,
        }
    }

    #[inline]
    pub const fn release_object(kind_id: u16, raw_handle: u64) -> Self {
        Self {
            entry: Handle::INVALID,
            queue: Handle::INVALID,
            target: raw_handle,
            key: 0,
            sandbox_epoch: 0,
            kind: DEFERRED_RELEASE_OBJECT,
            events_or_aux: kind_id as u32,
        }
    }

    /// Decode this plain deferred item into a typed [`DeferredAction`].
    #[inline]
    pub const fn decode(self) -> DeferredAction {
        match self.kind {
            DEFERRED_EPOLL_WAKE => DeferredAction::EpollWake {
                entry: self.entry,
                queue: self.queue,
                target: self.target,
                key: self.key,
                sandbox_epoch: self.sandbox_epoch,
                events: self.events_or_aux,
            },
            DEFERRED_ASYNC_WAKE => DeferredAction::AsyncWake {
                entry: self.entry,
                queue: self.queue,
                target: self.target,
                key: self.key,
                sandbox_epoch: self.sandbox_epoch,
                events: self.events_or_aux,
            },
            DEFERRED_RELEASE_SIGHAND => {
                DeferredAction::ReleaseSignalHandlers(Handle::from_u64(self.target))
            }
            _ => DeferredAction::ReleaseObject {
                kind_id: self.events_or_aux as u16,
                raw_handle: self.target,
            },
        }
    }
}

/// Summary returned by [`WaitTable::notify`] and [`WaitTable::notify_one`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NotifyResult {
    /// Number of [`WakeKind::Task`] entries woken inline under `LockLevel::WaitQueue`.
    pub task_wakes: usize,
    /// Number of [`WakeKind::Epoll`] and [`WakeKind::Async`] entries pushed onto
    /// the caller's [`DeferredList`].
    pub deferred_wakes: usize,
}

/// Columnar wait-queue and wait-entry table set.
pub struct WaitTable {
    queues: Table<WaitQueue>,
    queue_lock: LockColumn<WaitQueue>,
    queue_state: GuardedColumn<WaitQueue, WaitQueueState>,
    entries: Table<WaitEntry>,
    entry_owner: OwnerColumn<WaitEntry, WaitQueue>,
    entry_links: ContainerGuardedColumn<WaitQueue, WaitEntry, ListLinks<WaitEntry>>,
    entry_spec: FrozenColumn<WaitEntry, WaitEntrySpec>,
    deferred_pool: Arc<DeferredPool<DeferredItem>>,
    waiters: Arc<TaskWaiterTable>,
    sandbox_epoch: CachePadded<AtomicU64>,
}

impl WaitTable {
    /// Create a new [`WaitTable`] within `table_set`, sharing `waiters` and
    /// `deferred_pool` with [`TaskTables`](crate::TaskTables).
    pub fn new(
        table_set: &TableSet,
        waiters: Arc<TaskWaiterTable>,
        deferred_pool: Arc<DeferredPool<DeferredItem>>,
        config: TableConfig,
    ) -> Result<Self, HostError> {
        let queues = table_set.create_table::<WaitQueue>(config);
        let queue_lock = queues.add_padded_lock_column(LockLevel::WaitQueue)?;
        let queue_state = queues.add_guarded_column::<WaitQueueState>(queue_lock.domain())?;

        let entries = table_set.create_table::<WaitEntry>(config);
        let entry_owner = entries.add_owner_column(&queue_lock)?;
        let entry_links =
            entries.add_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(&queue_lock)?;
        let entry_spec = entries.add_frozen_column::<WaitEntrySpec>()?;

        Ok(Self {
            queues,
            queue_lock,
            queue_state,
            entries,
            entry_owner,
            entry_links,
            entry_spec,
            deferred_pool,
            waiters,
            sandbox_epoch: CachePadded::new(AtomicU64::new(1)),
        })
    }

    /// Underlying [`Table<WaitQueue>`].
    #[inline]
    pub fn queues_table(&self) -> &Table<WaitQueue> {
        &self.queues
    }

    /// Underlying [`Table<WaitEntry>`].
    #[inline]
    pub fn entries_table(&self) -> &Table<WaitEntry> {
        &self.entries
    }

    /// Shared table-backed deferred work pool.
    #[inline]
    pub fn deferred_pool(&self) -> &Arc<DeferredPool<DeferredItem>> {
        &self.deferred_pool
    }

    /// Current sandbox clone epoch (starts at `1`; incremented on sandbox clone).
    #[inline]
    pub fn sandbox_epoch(&self) -> u64 {
        self.sandbox_epoch.load(Ordering::Acquire)
    }

    /// Increment and return the new sandbox clone epoch (called on clone restore).
    #[inline]
    pub fn bump_sandbox_epoch(&self) -> u64 {
        self.sandbox_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Atomically advance `sandbox_epoch` in O(1) to strictly exceed both the
    /// current epoch and `min_epoch` (`max(cur, min_epoch) + 1`).
    ///
    /// Returns `None` if either `cur` or `min_epoch` is `u64::MAX`.
    pub fn advance_sandbox_epoch_past(&self, min_epoch: u64) -> Option<u64> {
        let mut cur = self.sandbox_epoch.load(Ordering::Acquire);
        loop {
            let next = cur.max(min_epoch).checked_add(1)?;
            match self.sandbox_epoch.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(next),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Monotonically raise `sandbox_epoch` to at least `epoch` (used on Resume
    /// restore so subsequent snapshots preserve the restored sandbox's epoch).
    #[inline]
    pub fn sync_sandbox_epoch(&self, epoch: u64) -> u64 {
        let prev = self.sandbox_epoch.fetch_max(epoch, Ordering::AcqRel);
        prev.max(epoch)
    }

    /// Allocate and publish a fresh [`WaitQueue`] stamped with the current
    /// `sandbox_epoch`.
    pub fn create_queue(&self, thread: &RegisteredThread) -> Result<Handle<WaitQueue>, HostError> {
        let epoch = self.sandbox_epoch();
        let mut draft = self.queues.alloc_draft(thread)?;
        self.queue_state.init(
            &mut draft,
            WaitQueueState {
                entries: ListHead::empty(),
                sandbox_epoch: epoch,
                notify_seq: 0,
            },
        );
        Ok(draft.publish())
    }

    /// Detach and free every remaining [`WaitEntry`] on `queue`, then free `queue`.
    pub fn destroy_queue(&self, queue: Handle<WaitQueue>, thread: &RegisteredThread) -> bool {
        let mut removed = Vec::new();
        {
            let Some(mut guard) = self.queue_lock.write(&self.queues, queue) else {
                return false;
            };
            let mut list = guard.read(&self.queue_state).entries;
            while let Some(entry) = list.pop_front_container(
                &mut guard,
                &self.entry_owner,
                &self.entries,
                &self.entry_links,
            ) {
                removed.push(entry);
            }
            guard.write(&self.queue_state).entries = list;
        }
        for entry in removed {
            let _ = self.entries.free(thread, entry);
        }
        self.queues.free(thread, queue)
    }

    /// Attach a [`WaitEntry`] of closed kind `kind` to `queue`.
    ///
    /// `interest_mask == 0` matches all notified event masks.
    pub fn attach(
        &self,
        queue: Handle<WaitQueue>,
        kind: WakeKind,
        interest_mask: u32,
        flags: u32,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitEntry>, HostError> {
        let epoch = self.sandbox_epoch();
        let spec = match kind {
            WakeKind::Task { task } => WaitEntrySpec {
                task,
                target: 0,
                key: 0,
                sandbox_epoch: epoch,
                kind: WAKE_KIND_TASK,
                interest_mask,
                flags,
                _pad: 0,
            },
            WakeKind::Epoll { target, key } => WaitEntrySpec {
                task: Handle::INVALID,
                target,
                key,
                sandbox_epoch: epoch,
                kind: WAKE_KIND_EPOLL,
                interest_mask,
                flags,
                _pad: 0,
            },
            WakeKind::Async { target, key } => WaitEntrySpec {
                task: Handle::INVALID,
                target,
                key,
                sandbox_epoch: epoch,
                kind: WAKE_KIND_ASYNC,
                interest_mask,
                flags,
                _pad: 0,
            },
        };

        let mut draft = self.entries.alloc_draft(thread)?;
        self.entry_spec.init(&mut draft, spec);
        self.entry_links.init(&mut draft, ListLinks::unlinked());
        let entry = draft.publish();

        let Some(mut guard) = self.queue_lock.write(&self.queues, queue) else {
            let _ = self.entries.free(thread, entry);
            return Err(HostError::NotFound);
        };
        let mut list = guard.read(&self.queue_state).entries;
        list.push_back_container(
            &mut guard,
            &self.entry_owner,
            &self.entries,
            &self.entry_links,
            entry,
        );
        guard.write(&self.queue_state).entries = list;
        Ok(entry)
    }

    /// Detach `entry` from `queue` and free the entry row.
    ///
    /// Returns `false` if `queue` is stale or `entry` is no longer owned by `queue`.
    pub fn detach(
        &self,
        queue: Handle<WaitQueue>,
        entry: Handle<WaitEntry>,
        thread: &RegisteredThread,
    ) -> bool {
        let detached = {
            let Some(mut guard) = self.queue_lock.write(&self.queues, queue) else {
                return false;
            };
            if self.entry_owner.owner_of(&self.entries, entry) != Some(queue) {
                return false;
            }
            let mut list = guard.read(&self.queue_state).entries;
            list.remove_container(
                &mut guard,
                &self.entry_owner,
                &self.entries,
                &self.entry_links,
                entry,
            );
            guard.write(&self.queue_state).entries = list;
            true
        };
        if detached {
            let _ = self.entries.free(thread, entry);
        }
        detached
    }

    /// Notify all matching entries on `queue`.
    ///
    /// Safe to invoke while holding **any** subsystem lock below
    /// [`LockLevel::WaitQueue`] (e.g., `PipeOrSocket`, `FutexBucket`,
    /// `ThreadGroupSignal`):
    /// - [`WakeKind::Task`] entries are woken directly inline under
    ///   `LockLevel::WaitQueue`.
    /// - [`WakeKind::Epoll`] and [`WakeKind::Async`] entries are NEVER invoked
    ///   inline; they are appended onto `deferred` and run only when drained
    ///   with zero kernel locks held.
    pub fn notify(
        &self,
        queue: Handle<WaitQueue>,
        events: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<NotifyResult, HostError> {
        self.notify_inner(
            queue,
            events,
            usize::MAX,
            false,
            None,
            thread,
            deferred,
            |_| {},
        )
    }

    /// Wake the [`WakeKind::Task`] entries of `queue` that attached without an interest mask
    /// and that `wake` accepts, and no entry of another kind. `wake` runs under the queue's
    /// lock and must take none.
    pub fn notify_tasks(
        &self,
        queue: Handle<WaitQueue>,
        thread: &RegisteredThread,
        wake: &dyn Fn(Handle<Task>) -> bool,
    ) -> usize {
        let mut unused = DeferredList::new();
        self.notify_inner(
            queue,
            0,
            usize::MAX,
            false,
            Some(wake),
            thread,
            &mut unused,
            |_| {},
        )
        .map_or(0, |r| r.task_wakes)
    }

    /// Notify at most `max_task_wakes` matching [`WakeKind::Task`] entries
    /// inline while still deferring matching `Epoll`/`Async` entries.
    pub fn notify_n(
        &self,
        queue: Handle<WaitQueue>,
        events: u32,
        max_task_wakes: usize,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<NotifyResult, HostError> {
        self.notify_inner(
            queue,
            events,
            max_task_wakes,
            false,
            None,
            thread,
            deferred,
            |_| {},
        )
    }

    /// Notify `queue` for a post-clone eager reset (Issue #13), updating
    /// `queue.sandbox_epoch` to the current sandbox epoch and waking **all**
    /// attached entries regardless of `interest_mask`.
    pub fn notify_clone_reset(
        &self,
        queue: Handle<WaitQueue>,
        events: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<NotifyResult, HostError> {
        self.notify_inner(
            queue,
            events,
            usize::MAX,
            true,
            None,
            thread,
            deferred,
            |_| {},
        )
    }

    /// Notify **every** live [`WaitQueue`] in this table for a post-clone epoch
    /// reset (Package S5b), updating each queue's `sandbox_epoch` and waking
    /// all attached task/epoll/async entries.
    pub fn notify_all_queues_clone_reset(
        &self,
        events: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<NotifyResult, HostError> {
        let mut live_queues = Vec::new();
        self.queues.for_each_live(|q| live_queues.push(q));
        let mut total = NotifyResult::default();
        for q in live_queues {
            let r = self.notify_clone_reset(q, events, thread, deferred)?;
            total.task_wakes += r.task_wakes;
            total.deferred_wakes += r.deferred_wakes;
        }
        Ok(total)
    }

    /// Variant of [`Self::notify`] that invokes `on_inline_task_wake(task)` for
    /// each task woken inline under `LockLevel::WaitQueue` (useful for
    /// instrumentation and tests; `on_inline_task_wake` must not acquire any
    /// `LockLevel` lock).
    pub fn notify_with_inline_observer(
        &self,
        queue: Handle<WaitQueue>,
        events: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
        on_inline_task_wake: impl FnMut(Handle<Task>),
    ) -> Result<NotifyResult, HostError> {
        self.notify_inner(
            queue,
            events,
            usize::MAX,
            false,
            None,
            thread,
            deferred,
            on_inline_task_wake,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn notify_inner(
        &self,
        queue: Handle<WaitQueue>,
        events: u32,
        max_task_wakes: usize,
        force_clone_reset: bool,
        only_tasks: Option<&dyn Fn(Handle<Task>) -> bool>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
        mut on_inline_task_wake: impl FnMut(Handle<Task>),
    ) -> Result<NotifyResult, HostError> {
        let Some(mut guard) = self.queue_lock.write(&self.queues, queue) else {
            return Ok(NotifyResult::default());
        };

        let current_epoch = self.sandbox_epoch();
        let head = {
            let st = guard.write(&self.queue_state);
            st.notify_seq = st.notify_seq.wrapping_add(1);
            if force_clone_reset {
                st.sandbox_epoch = current_epoch;
            }
            st.entries.head
        };

        let mut result = NotifyResult::default();
        let mut woke_exclusive_task = false;
        let pin = thread.pin();
        let mut cur = head;

        while cur.is_valid() {
            let next = self
                .entry_links
                .try_read_from_write(&guard, &self.entry_owner, &self.entries, cur)
                .expect("wait entry owner invariant broken")
                .next;

            if let Some(spec) = self.entry_spec.get(&pin, &self.entries, cur) {
                let matched = force_clone_reset
                    || spec.interest_mask == 0
                    || (events & spec.interest_mask) != 0;
                if matched
                    && only_tasks.is_none_or(|wake| spec.kind == WAKE_KIND_TASK && wake(spec.task))
                {
                    let matched_events = if force_clone_reset || spec.interest_mask == 0 {
                        events
                    } else {
                        events & spec.interest_mask
                    };

                    match spec.kind {
                        WAKE_KIND_TASK => {
                            let is_exclusive = (spec.flags & WAIT_FLAG_EXCLUSIVE) != 0;
                            if result.task_wakes < max_task_wakes
                                && (force_clone_reset || !is_exclusive || !woke_exclusive_task)
                            {
                                let _ = self.waiters.wake_event(spec.task);
                                on_inline_task_wake(spec.task);
                                result.task_wakes += 1;
                                if is_exclusive {
                                    woke_exclusive_task = true;
                                }
                            }
                        }
                        WAKE_KIND_EPOLL => {
                            let item = DeferredItem::epoll_wake(
                                cur,
                                queue,
                                spec.target,
                                spec.key,
                                current_epoch,
                                matched_events,
                            );
                            deferred.push(&self.deferred_pool, thread, item)?;
                            result.deferred_wakes += 1;
                        }
                        WAKE_KIND_ASYNC => {
                            let item = DeferredItem::async_wake(
                                cur,
                                queue,
                                spec.target,
                                spec.key,
                                current_epoch,
                                matched_events,
                            );
                            deferred.push(&self.deferred_pool, thread, item)?;
                            result.deferred_wakes += 1;
                        }
                        _ => {}
                    }
                }
            }

            cur = next;
        }

        Ok(result)
    }

    /// Drain all queued deferred items in FIFO order.
    ///
    /// # Panics
    /// Panics if the calling thread holds **any** kernel lock guard
    /// (`held_lock_count() != 0`).
    pub fn drain_deferred(
        &self,
        deferred: &mut DeferredList,
        thread: &RegisteredThread,
        mut on_action: impl FnMut(DeferredAction),
    ) -> usize {
        deferred.drain(&self.deferred_pool, thread, |item| {
            on_action(item.decode());
        })
    }

    /// Inspect the recorded [`WaitQueue`] owner of `entry` (Guard Form 2).
    #[inline]
    pub fn owner_of(&self, entry: Handle<WaitEntry>) -> Option<Handle<WaitQueue>> {
        self.entry_owner.owner_of(&self.entries, entry)
    }

    /// Inspect the immutable [`WaitEntrySpec`] of `entry` under an [`OnlinePin`].
    #[inline]
    pub fn entry_spec(
        &self,
        thread: &RegisteredThread,
        entry: Handle<WaitEntry>,
    ) -> Option<WaitEntrySpec> {
        let pin = thread.pin();
        self.entry_spec.get(&pin, &self.entries, entry).copied()
    }

    /// Return the current number of entries attached to `queue`.
    pub fn queue_len(&self, queue: Handle<WaitQueue>) -> Option<u32> {
        let guard = self.queue_lock.read(&self.queues, queue)?;
        Some(guard.read(&self.queue_state).entries.len())
    }

    /// Return the recorded `sandbox_epoch` of `queue`.
    pub fn queue_sandbox_epoch(&self, queue: Handle<WaitQueue>) -> Option<u64> {
        let guard = self.queue_lock.read(&self.queues, queue)?;
        Some(guard.read(&self.queue_state).sandbox_epoch)
    }

    /// Flush magazines and limbo lists for snapshot safe points.
    pub fn flush_for_snapshot(&self, thread: &mut RegisteredThread) {
        self.entries.flush_for_snapshot(thread);
        self.queues.flush_for_snapshot(thread);
        self.deferred_pool.table().flush_for_snapshot(thread);
    }
}
