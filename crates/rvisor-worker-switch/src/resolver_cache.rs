//! Generic non-blocking, slab-backed LRU resolver with background worker threads,
//! staleness bounds (`refresh_after` / `max_stale`), negative/error caching, and
//! per-requester pending quotas.
//!
//! Shared by [`crate::location_resolver::ResolvingLocationDirectory`] and
//! [`crate::api_alias::ResolvingAliasDirectory`].

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_protocol::JobId;

use crate::switch::MonotonicClock;

/// Pre-allocation cap for the slab table and index maps.
const MAX_PREALLOC_ENTRIES: usize = 65_536;
/// Pre-allocation cap for pending queues and outstanding maps.
const MAX_PREALLOC_PENDING: usize = 1024;

/// Resolved millisecond-granularity configuration for [`AsyncLruResolver`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct ResolverCacheConfig {
    pub(crate) refresh_after_ms: u64,
    pub(crate) max_stale_ms: u64,
    pub(crate) negative_ttl_ms: u64,
    pub(crate) error_backoff_ms: u64,
    pub(crate) max_pending: usize,
    pub(crate) max_pending_per_requester: usize,
    pub(crate) max_entries: usize,
    pub(crate) workers: usize,
}

impl ResolverCacheConfig {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        refresh_after: Duration,
        max_stale: Duration,
        negative_ttl: Duration,
        error_backoff: Duration,
        max_pending: usize,
        max_pending_per_requester: usize,
        max_entries: usize,
        workers: usize,
    ) -> Self {
        let max_stale_ms = duration_to_ms(max_stale);
        let refresh_after_ms = duration_to_ms(refresh_after).min(max_stale_ms);
        Self {
            refresh_after_ms,
            max_stale_ms,
            negative_ttl_ms: duration_to_ms(negative_ttl),
            error_backoff_ms: duration_to_ms(error_backoff),
            max_pending,
            max_pending_per_requester: max_pending_per_requester.max(1).min(max_pending.max(1)),
            max_entries,
            workers: workers.max(1),
        }
    }
}

fn duration_to_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Point-in-time snapshot of [`AsyncLruResolver`] counters and occupancy.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ResolverCacheStats {
    pub(crate) hits: u64,
    pub(crate) stale_hits: u64,
    pub(crate) misses_enqueued: u64,
    pub(crate) misses_dropped_full: u64,
    pub(crate) misses_dropped_requester: u64,
    pub(crate) refreshes_skipped_requester: u64,
    pub(crate) negative_hits: u64,
    pub(crate) fetches_ok: u64,
    pub(crate) fetches_not_found: u64,
    pub(crate) fetches_failed: u64,
    pub(crate) stale_epochs_discarded: u64,
    pub(crate) evictions: u64,
    pub(crate) entries: usize,
    pub(crate) pending: usize,
    pub(crate) requesters_charged: usize,
}

/// Outcome of a non-blocking [`AsyncLruResolver::lookup`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum LookupAnswer<V> {
    Found(V),
    Pending,
    Absent,
}

/// Fetch outcome returned by the blocking upstream callback.
pub(crate) enum FetchOutcome<V> {
    Found(V),
    NotFound,
    Failed,
}

type FetchFn<K, V> = Arc<dyn Fn(&K) -> FetchOutcome<V> + Send + Sync>;
type CompareFn<V> = fn(&V, &V) -> Ordering;
type WakeHook<K> = Arc<dyn Fn(&K) + Send + Sync>;

#[derive(Copy, Clone, Debug)]
enum EntryState<V> {
    Positive {
        value: V,
        fetched_at_ms: u64,
        retry_after_ms: u64,
        seq: u64,
    },
    Negative {
        expires_at_ms: u64,
    },
    Error {
        expires_at_ms: u64,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ListKind {
    Marks,
    Positives,
}

impl<V> EntryState<V> {
    #[inline]
    fn list_kind(&self) -> ListKind {
        match self {
            Self::Positive { .. } => ListKind::Positives,
            Self::Negative { .. } | Self::Error { .. } => ListKind::Marks,
        }
    }
}

#[derive(Copy, Clone, Debug, Default)]
struct ListEnds {
    head: Option<usize>,
    tail: Option<usize>,
}

struct EntryNode<K, V> {
    key: K,
    state: EntryState<V>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Slab-backed table with a `HashMap<K, usize>` index and two intrusive doubly linked lists
/// (`marks` and `positives`), each ordered from oldest-stored (`head`) to most-recently-stored
/// (`tail`). Every point operation is O(1) amortised.
struct EntryTable<K, V> {
    index: HashMap<K, usize>,
    slots: Vec<Option<EntryNode<K, V>>>,
    free_list: Vec<usize>,
    marks: ListEnds,
    positives: ListEnds,
}

impl<K: Eq + Hash + Clone, V> EntryTable<K, V> {
    fn new(max_entries: usize) -> Self {
        let prealloc = max_entries.min(MAX_PREALLOC_ENTRIES);
        Self {
            index: HashMap::with_capacity(prealloc),
            slots: Vec::with_capacity(prealloc),
            free_list: Vec::new(),
            marks: ListEnds::default(),
            positives: ListEnds::default(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.index.len()
    }

    #[inline]
    fn list_mut(&mut self, kind: ListKind) -> &mut ListEnds {
        match kind {
            ListKind::Marks => &mut self.marks,
            ListKind::Positives => &mut self.positives,
        }
    }

    #[inline]
    fn get(&self, key: &K) -> Option<&EntryState<V>> {
        let &idx = self.index.get(key)?;
        self.slots[idx].as_ref().map(|node| &node.state)
    }

    #[inline]
    fn get_mut(&mut self, key: &K) -> Option<&mut EntryState<V>> {
        let &idx = self.index.get(key)?;
        self.slots[idx].as_mut().map(|node| &mut node.state)
    }

    fn unlink(&mut self, idx: usize, kind: ListKind) {
        let (prev, next) = {
            let node = self.slots[idx]
                .as_mut()
                .expect("unlink called on vacant slot");
            let prev = node.prev.take();
            let next = node.next.take();
            (prev, next)
        };

        match prev {
            Some(p) => {
                self.slots[p]
                    .as_mut()
                    .expect("prev node must be occupied")
                    .next = next;
            }
            None => {
                self.list_mut(kind).head = next;
            }
        }

        match next {
            Some(n) => {
                self.slots[n]
                    .as_mut()
                    .expect("next node must be occupied")
                    .prev = prev;
            }
            None => {
                self.list_mut(kind).tail = prev;
            }
        }
    }

    fn push_back(&mut self, idx: usize, kind: ListKind) {
        let old_tail = self.list_mut(kind).tail;
        {
            let node = self.slots[idx]
                .as_mut()
                .expect("push_back called on vacant slot");
            node.prev = old_tail;
            node.next = None;
        }

        match old_tail {
            Some(t) => {
                self.slots[t]
                    .as_mut()
                    .expect("tail node must be occupied")
                    .next = Some(idx);
            }
            None => {
                self.list_mut(kind).head = Some(idx);
            }
        }
        self.list_mut(kind).tail = Some(idx);
    }

    fn remove_slot(&mut self, idx: usize, kind: ListKind) {
        self.unlink(idx, kind);
        let node = self.slots[idx]
            .take()
            .expect("remove_slot called on vacant slot");
        self.index.remove(&node.key);
        self.free_list.push(idx);
    }

    fn evict_one(&mut self) -> bool {
        let Some((victim_idx, kind)) = self
            .marks
            .head
            .map(|idx| (idx, ListKind::Marks))
            .or_else(|| self.positives.head.map(|idx| (idx, ListKind::Positives)))
        else {
            return false;
        };
        self.remove_slot(victim_idx, kind);
        true
    }

    /// Store `state` for `key`, enforcing `max_entries`. Returns `(stored, evicted)`.
    fn store(&mut self, key: K, state: EntryState<V>, max_entries: usize) -> (bool, bool) {
        if max_entries == 0 {
            return (false, false);
        }

        let new_kind = state.list_kind();

        if let Some(&idx) = self.index.get(&key) {
            let old_kind = self.slots[idx]
                .as_ref()
                .expect("indexed slot must be occupied")
                .state
                .list_kind();
            self.unlink(idx, old_kind);
            if let Some(node) = self.slots[idx].as_mut() {
                node.state = state;
            }
            self.push_back(idx, new_kind);
            return (true, false);
        }

        let evicted = if self.index.len() >= max_entries {
            self.evict_one()
        } else {
            false
        };

        let node = EntryNode {
            key: key.clone(),
            state,
            prev: None,
            next: None,
        };
        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.slots[free_idx] = Some(node);
            free_idx
        } else {
            let new_idx = self.slots.len();
            self.slots.push(Some(node));
            new_idx
        };
        self.index.insert(key, idx);
        self.push_back(idx, new_kind);
        (true, evicted)
    }

    fn remove(&mut self, key: &K) -> bool {
        let Some(&idx) = self.index.get(key) else {
            return false;
        };
        let kind = self.slots[idx]
            .as_ref()
            .expect("indexed slot must be occupied")
            .state
            .list_kind();
        self.remove_slot(idx, kind);
        true
    }

    fn remove_positives_where(&mut self, pred: impl Fn(&V) -> bool) -> usize {
        let mut removed = 0usize;
        let mut cursor = self.positives.head;
        while let Some(idx) = cursor {
            let (next, matched) = {
                let node = self.slots[idx]
                    .as_ref()
                    .expect("positives list node must be occupied");
                let matched = matches!(
                    &node.state,
                    EntryState::Positive { value, .. } if pred(value)
                );
                (node.next, matched)
            };
            if matched {
                self.remove_slot(idx, ListKind::Positives);
                removed += 1;
            }
            cursor = next;
        }
        removed
    }
}

#[derive(Copy, Clone, Debug)]
enum OutstandingState {
    Queued {
        notify_on_settle: bool,
        charged_to: Option<JobId>,
    },
    InFlight {
        start_seq: u64,
        departure_gen: u64,
        invalidated: bool,
        notify_on_settle: bool,
        charged_to: Option<JobId>,
    },
}

struct Inner<K, V> {
    table: EntryTable<K, V>,
    next_seq: u64,
    departure_gen: u64,
    pending_queue: VecDeque<K>,
    outstanding: HashMap<K, OutstandingState>,
    charges: HashMap<JobId, usize>,
    stats: ResolverCacheStats,
    on_resolved: Option<WakeHook<K>>,
    stopped: bool,
}

impl<K: Eq + Hash + Clone, V> Inner<K, V> {
    fn new(max_pending: usize, max_entries: usize) -> Self {
        let prealloc_pending = max_pending.min(MAX_PREALLOC_PENDING);
        Self {
            table: EntryTable::new(max_entries),
            next_seq: 0,
            departure_gen: 0,
            pending_queue: VecDeque::with_capacity(prealloc_pending),
            outstanding: HashMap::with_capacity(prealloc_pending),
            charges: HashMap::with_capacity(prealloc_pending),
            stats: ResolverCacheStats::default(),
            on_resolved: None,
            stopped: false,
        }
    }

    #[inline]
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn try_enqueue(
        &mut self,
        key: K,
        cfg: &ResolverCacheConfig,
        missing: bool,
        requester: Option<JobId>,
    ) -> (bool, bool) {
        if self.stopped {
            return (false, false);
        }
        if let Some(existing) = self.outstanding.get_mut(&key) {
            if missing {
                match existing {
                    OutstandingState::Queued {
                        notify_on_settle, ..
                    }
                    | OutstandingState::InFlight {
                        notify_on_settle, ..
                    } => {
                        *notify_on_settle = true;
                    }
                }
            }
            return (true, false);
        }
        let charged_to = requester;
        if let Some(r) = charged_to
            && self.charges.get(&r).copied().unwrap_or(0) >= cfg.max_pending_per_requester
        {
            if missing {
                self.stats.misses_dropped_requester += 1;
            } else {
                self.stats.refreshes_skipped_requester += 1;
            }
            return (false, false);
        }
        if self.outstanding.len() >= cfg.max_pending {
            self.stats.misses_dropped_full += 1;
            return (false, false);
        }
        if let Some(r) = charged_to {
            *self.charges.entry(r).or_insert(0) += 1;
        }
        self.outstanding.insert(
            key.clone(),
            OutstandingState::Queued {
                notify_on_settle: missing,
                charged_to,
            },
        );
        self.pending_queue.push_back(key);
        self.stats.misses_enqueued += 1;
        (true, true)
    }

    fn release_charge(&mut self, state: Option<OutstandingState>) {
        let (Some(OutstandingState::Queued { charged_to, .. })
        | Some(OutstandingState::InFlight { charged_to, .. })) = state
        else {
            return;
        };
        let Some(requester) = charged_to else {
            return;
        };
        if let Some(n) = self.charges.get_mut(&requester) {
            *n -= 1;
            if *n == 0 {
                self.charges.remove(&requester);
            }
        }
    }

    fn store_entry(&mut self, key: K, state: EntryState<V>, max_entries: usize) -> bool {
        let (stored, evicted) = self.table.store(key, state, max_entries);
        if evicted {
            self.stats.evictions += 1;
        }
        stored
    }
}

struct Shared<K, V> {
    config: ResolverCacheConfig,
    fetcher: FetchFn<K, V>,
    compare_incoming: CompareFn<V>,
    clock: Arc<dyn MonotonicClock>,
    inner: Mutex<Inner<K, V>>,
    cvar: Condvar,
}

impl<K: Eq + Hash + Clone + Send + Sync + 'static, V: Copy + Send + Sync + 'static> Shared<K, V> {
    fn lock(&self) -> MutexGuard<'_, Inner<K, V>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn worker_loop(self: Arc<Self>) {
        loop {
            let key = {
                let mut inner = self.lock();
                while !inner.stopped && inner.pending_queue.is_empty() {
                    inner = self.cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                if inner.stopped {
                    return;
                }
                let Some(key) = inner.pending_queue.pop_front() else {
                    continue;
                };
                let (queued_notify, charged_to) = match inner.outstanding.get(&key) {
                    Some(OutstandingState::Queued {
                        notify_on_settle,
                        charged_to,
                    }) => (*notify_on_settle, *charged_to),
                    _ => (true, None),
                };
                let no_positive_entry =
                    !matches!(inner.table.get(&key), Some(EntryState::Positive { .. }));
                let start_seq = inner.next_seq;
                let departure_gen = inner.departure_gen;
                inner.outstanding.insert(
                    key.clone(),
                    OutstandingState::InFlight {
                        start_seq,
                        departure_gen,
                        invalidated: false,
                        notify_on_settle: queued_notify || no_positive_entry,
                        charged_to,
                    },
                );
                key
            };

            let result = catch_unwind(AssertUnwindSafe(|| (self.fetcher)(&key)))
                .unwrap_or(FetchOutcome::Failed);
            let now = self.clock.now_ms();

            let wake_hook = {
                let mut inner = self.lock();
                let outstanding = inner.outstanding.remove(&key);
                inner.release_charge(outstanding);
                if inner.stopped {
                    return;
                }
                let (start_seq, was_invalidated, notify_on_settle) = match outstanding {
                    Some(OutstandingState::InFlight {
                        start_seq,
                        departure_gen,
                        invalidated,
                        notify_on_settle,
                        ..
                    }) => (
                        start_seq,
                        invalidated || departure_gen != inner.departure_gen,
                        notify_on_settle,
                    ),
                    _ => (0, false, false),
                };

                let cfg = self.config;
                let mut became_unservable_positive = false;

                if was_invalidated {
                    match result {
                        FetchOutcome::Found(_) => inner.stats.fetches_ok += 1,
                        FetchOutcome::NotFound => inner.stats.fetches_not_found += 1,
                        FetchOutcome::Failed => inner.stats.fetches_failed += 1,
                    }
                } else {
                    match result {
                        FetchOutcome::Found(fetched) => {
                            inner.stats.fetches_ok += 1;
                            let mut reject = false;
                            if let Some(EntryState::Positive {
                                value: existing,
                                fetched_at_ms,
                                retry_after_ms,
                                seq: existing_seq,
                            }) = inner.table.get_mut(&key)
                            {
                                match (self.compare_incoming)(existing, &fetched) {
                                    Ordering::Less => {
                                        // Incoming value is older than existing (e.g. lower epoch).
                                        if *existing_seq <= start_seq {
                                            *retry_after_ms =
                                                now.saturating_add(cfg.error_backoff_ms);
                                        }
                                        inner.stats.stale_epochs_discarded += 1;
                                        reject = true;
                                    }
                                    Ordering::Equal if *existing_seq > start_seq => {
                                        // Existing entry was stored after this fetch started.
                                        reject = true;
                                    }
                                    _ => {
                                        if now.saturating_sub(*fetched_at_ms) >= cfg.max_stale_ms {
                                            became_unservable_positive = true;
                                        }
                                    }
                                }
                            } else {
                                became_unservable_positive = true;
                            }

                            if !reject {
                                let seq = inner.alloc_seq();
                                let stored = inner.store_entry(
                                    key.clone(),
                                    EntryState::Positive {
                                        value: fetched,
                                        fetched_at_ms: now,
                                        retry_after_ms: 0,
                                        seq,
                                    },
                                    cfg.max_entries,
                                );
                                if !stored {
                                    became_unservable_positive = false;
                                }
                            }
                        }
                        FetchOutcome::NotFound => {
                            inner.stats.fetches_not_found += 1;
                            let newer_positive = matches!(
                                inner.table.get(&key),
                                Some(EntryState::Positive { seq, .. }) if *seq > start_seq
                            );
                            if !newer_positive {
                                inner.store_entry(
                                    key.clone(),
                                    EntryState::Negative {
                                        expires_at_ms: now.saturating_add(cfg.negative_ttl_ms),
                                    },
                                    cfg.max_entries,
                                );
                            }
                        }
                        FetchOutcome::Failed => {
                            inner.stats.fetches_failed += 1;
                            if let Some(EntryState::Positive {
                                retry_after_ms,
                                seq,
                                ..
                            }) = inner.table.get_mut(&key)
                            {
                                if *seq <= start_seq {
                                    *retry_after_ms = now.saturating_add(cfg.error_backoff_ms);
                                }
                            } else {
                                inner.store_entry(
                                    key.clone(),
                                    EntryState::Error {
                                        expires_at_ms: now.saturating_add(cfg.error_backoff_ms),
                                    },
                                    cfg.max_entries,
                                );
                            }
                        }
                    }
                }

                if notify_on_settle || became_unservable_positive {
                    inner.on_resolved.clone()
                } else {
                    None
                }
            };

            if let Some(hook) = wake_hook {
                let _ = catch_unwind(AssertUnwindSafe(|| hook(&key)));
            }
        }
    }
}

/// Generic non-blocking LRU resolver with background worker threads.
///
/// `compare_incoming(existing, incoming)` returns `Ordering::Less` if `incoming` is older than
/// `existing` (e.g., lower `PlacementEpoch`), `Ordering::Equal` if equal/unversioned, or
/// `Ordering::Greater` if strictly newer.
pub(crate) struct AsyncLruResolver<
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Copy + Send + Sync + 'static,
> {
    shared: Arc<Shared<K, V>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl<K: Eq + Hash + Clone + Send + Sync + 'static, V: Copy + Send + Sync + 'static>
    AsyncLruResolver<K, V>
{
    pub(crate) fn new(
        thread_prefix: &'static str,
        config: ResolverCacheConfig,
        clock: Arc<dyn MonotonicClock>,
        fetcher: FetchFn<K, V>,
        compare_incoming: CompareFn<V>,
    ) -> Self {
        let shared = Arc::new(Shared {
            config,
            fetcher,
            compare_incoming,
            clock,
            inner: Mutex::new(Inner::new(config.max_pending, config.max_entries)),
            cvar: Condvar::new(),
        });

        let mut threads = Vec::with_capacity(config.workers);
        for idx in 0..config.workers {
            let shared_clone = Arc::clone(&shared);
            match thread::Builder::new()
                .name(format!("{thread_prefix}-{idx}"))
                .spawn(move || shared_clone.worker_loop())
            {
                Ok(handle) => threads.push(handle),
                Err(_) => {
                    // Degrade cleanly without panicking under OS thread exhaustion.
                    break;
                }
            }
        }
        if threads.is_empty() {
            // No background workers could be spawned; refuse enqueueing so misses never stall.
            shared.lock().stopped = true;
        }

        Self {
            shared,
            threads: Mutex::new(threads),
        }
    }

    pub(crate) fn lookup(
        &self,
        key: K,
        requester: Option<JobId>,
        accept_value: impl FnOnce(&V) -> bool,
    ) -> LookupAnswer<V> {
        let now = self.shared.clock.now_ms();
        let cfg = self.shared.config;

        let (answer, notify) = {
            let mut inner = self.shared.lock();
            match inner.table.get(&key).copied() {
                Some(EntryState::Positive {
                    value,
                    fetched_at_ms,
                    retry_after_ms,
                    ..
                }) => {
                    let age = now.saturating_sub(fetched_at_ms);
                    if age < cfg.refresh_after_ms {
                        if accept_value(&value) {
                            inner.stats.hits += 1;
                            (LookupAnswer::Found(value), false)
                        } else {
                            inner.stats.negative_hits += 1;
                            (LookupAnswer::Absent, false)
                        }
                    } else if age < cfg.max_stale_ms {
                        if accept_value(&value) {
                            inner.stats.stale_hits += 1;
                            let notify = if now >= retry_after_ms {
                                inner.try_enqueue(key, &cfg, false, requester).1
                            } else {
                                false
                            };
                            (LookupAnswer::Found(value), notify)
                        } else {
                            inner.stats.negative_hits += 1;
                            (LookupAnswer::Absent, false)
                        }
                    } else if now < retry_after_ms {
                        inner.stats.negative_hits += 1;
                        (LookupAnswer::Absent, false)
                    } else {
                        let (pending, notify) = inner.try_enqueue(key, &cfg, true, requester);
                        let ans = if pending {
                            LookupAnswer::Pending
                        } else {
                            LookupAnswer::Absent
                        };
                        (ans, notify)
                    }
                }
                Some(EntryState::Negative { expires_at_ms })
                | Some(EntryState::Error { expires_at_ms })
                    if now < expires_at_ms =>
                {
                    inner.stats.negative_hits += 1;
                    (LookupAnswer::Absent, false)
                }
                Some(EntryState::Negative { .. }) | Some(EntryState::Error { .. }) | None => {
                    let (pending, notify) = inner.try_enqueue(key, &cfg, true, requester);
                    let ans = if pending {
                        LookupAnswer::Pending
                    } else {
                        LookupAnswer::Absent
                    };
                    (ans, notify)
                }
            }
        };

        if notify {
            self.shared.cvar.notify_one();
        }
        answer
    }

    pub(crate) fn insert(&self, key: K, value: V) -> bool {
        let now = self.shared.clock.now_ms();
        let cfg = self.shared.config;
        let mut inner = self.shared.lock();
        if let Some(EntryState::Positive {
            value: existing, ..
        }) = inner.table.get(&key)
            && (self.shared.compare_incoming)(existing, &value) == Ordering::Less
        {
            inner.stats.stale_epochs_discarded += 1;
            return false;
        }
        let seq = inner.alloc_seq();
        inner.store_entry(
            key,
            EntryState::Positive {
                value,
                fetched_at_ms: now,
                retry_after_ms: 0,
                seq,
            },
            cfg.max_entries,
        )
    }

    pub(crate) fn invalidate(&self, key: &K) -> bool {
        let mut inner = self.shared.lock();
        let removed = inner.table.remove(key);
        if let Some(OutstandingState::InFlight { invalidated, .. }) = inner.outstanding.get_mut(key)
        {
            *invalidated = true;
        }
        removed
    }

    pub(crate) fn invalidate_positives_where(&self, pred: impl Fn(&V) -> bool) -> usize {
        let mut inner = self.shared.lock();
        inner.departure_gen = inner.departure_gen.wrapping_add(1);
        inner.table.remove_positives_where(pred)
    }

    pub(crate) fn set_on_resolved(&self, hook: WakeHook<K>) {
        let old_hook = {
            let mut inner = self.shared.lock();
            if inner.stopped {
                Some(hook)
            } else {
                inner.on_resolved.replace(hook)
            }
        };
        drop(old_hook);
    }

    pub(crate) fn stats(&self) -> ResolverCacheStats {
        let inner = self.shared.lock();
        let mut snap = inner.stats;
        snap.entries = inner.table.len();
        snap.pending = inner.outstanding.len();
        snap.requesters_charged = inner.charges.len();
        snap
    }

    pub(crate) fn stop(&self) {
        let old_hook = {
            let mut inner = self.shared.lock();
            inner.stopped = true;
            while let Some(key) = inner.pending_queue.pop_front() {
                if matches!(
                    inner.outstanding.get(&key),
                    Some(OutstandingState::Queued { .. })
                ) {
                    let dropped = inner.outstanding.remove(&key);
                    inner.release_charge(dropped);
                }
            }
            inner.on_resolved.take()
        };
        self.shared.cvar.notify_all();

        let current_id = thread::current().id();
        {
            let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
            for handle in threads.drain(..) {
                if handle.thread().id() != current_id {
                    let _ = handle.join();
                }
            }
        }
        drop(old_hook);
    }

    #[cfg(test)]
    pub(crate) fn worker_count(&self) -> usize {
        self.threads.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    #[cfg(test)]
    pub(crate) fn config(&self) -> ResolverCacheConfig {
        self.shared.config
    }
}

impl<K: Eq + Hash + Clone + Send + Sync + 'static, V: Copy + Send + Sync + 'static> Drop
    for AsyncLruResolver<K, V>
{
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn entry_table_slab_and_list_invariants() {
        fn assert_invariants<K: Eq + Hash + Clone + std::fmt::Debug, V>(
            table: &EntryTable<K, V>,
            max_entries: usize,
        ) {
            assert!(table.index.len() <= max_entries);
            assert!(table.slots.len() <= max_entries);
            assert_eq!(table.index.len() + table.free_list.len(), table.slots.len());

            let mut free_seen = HashSet::new();
            for &idx in &table.free_list {
                assert!(idx < table.slots.len());
                assert!(table.slots[idx].is_none());
                assert!(free_seen.insert(idx), "duplicate free_list index {idx}");
            }

            for (id, &idx) in &table.index {
                let node = table.slots[idx].as_ref().expect("indexed slot occupied");
                assert_eq!(&node.key, id);
                assert!(!free_seen.contains(&idx));
            }

            let mut visited = HashSet::new();
            for (kind, ends) in [
                (ListKind::Marks, table.marks),
                (ListKind::Positives, table.positives),
            ] {
                assert_eq!(ends.head.is_some(), ends.tail.is_some());
                let mut prev = None;
                let mut cur = ends.head;
                while let Some(idx) = cur {
                    assert!(visited.insert(idx), "cycle or duplicate node {idx}");
                    let node = table.slots[idx].as_ref().expect("linked slot occupied");
                    assert_eq!(node.state.list_kind(), kind);
                    assert_eq!(node.prev, prev);
                    assert_eq!(table.index.get(&node.key), Some(&idx));
                    prev = Some(idx);
                    cur = node.next;
                }
                assert_eq!(prev, ends.tail);
            }
            assert_eq!(visited.len(), table.index.len());
        }

        let pos = |seq: u64, worker_id: u64| EntryState::Positive {
            value: worker_id,
            fetched_at_ms: 1_000,
            retry_after_ms: 0,
            seq,
        };
        let neg: EntryState<u64> = EntryState::Negative {
            expires_at_ms: 2_000,
        };
        let err: EntryState<u64> = EntryState::Error {
            expires_at_ms: 1_500,
        };

        let cap = 4;
        let mut table = EntryTable::new(cap);
        assert_invariants(&table, cap);

        assert_eq!(
            table.store(JobId::new(1, 1), pos(1, 10), cap),
            (true, false)
        );
        assert_eq!(table.store(JobId::new(1, 2), neg, cap), (true, false));
        assert_eq!(
            table.store(JobId::new(1, 3), pos(3, 20), cap),
            (true, false)
        );
        assert_eq!(table.store(JobId::new(1, 4), err, cap), (true, false));
        assert_invariants(&table, cap);

        for s in 10..30 {
            assert_eq!(
                table.store(JobId::new(1, 1), pos(s, 10), cap),
                (true, false)
            );
            assert_invariants(&table, cap);
        }
        assert_eq!(table.slots.len(), 4);

        assert_eq!(table.store(JobId::new(1, 5), pos(5, 10), cap), (true, true));
        assert!(table.get(&JobId::new(1, 2)).is_none());
        assert_invariants(&table, cap);

        assert_eq!(
            table.store(JobId::new(1, 4), pos(4, 20), cap),
            (true, false)
        );
        assert!(table.marks.head.is_none());
        assert_invariants(&table, cap);

        assert_eq!(table.store(JobId::new(1, 3), neg, cap), (true, false));
        assert_invariants(&table, cap);

        assert_eq!(table.remove_positives_where(|&w| w == 10), 2);
        assert_eq!(table.len(), 2);
        assert!(table.get(&JobId::new(1, 4)).is_some());
        assert!(table.get(&JobId::new(1, 3)).is_some());
        assert_invariants(&table, cap);

        assert!(table.remove(&JobId::new(1, 4)));
        assert!(table.remove(&JobId::new(1, 3)));
        assert!(!table.remove(&JobId::new(1, 3)));
        assert_eq!(table.len(), 0);
        assert_invariants(&table, cap);
    }
}
