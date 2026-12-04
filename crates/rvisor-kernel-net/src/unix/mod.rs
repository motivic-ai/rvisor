//! Package T3: Unix Domain Sockets (`AF_UNIX`) with Generational Table Storage
//! and In-Flight FD Cycle Collector.
//!
//! Architecture & safety invariants:
//! - Zero `Arc<Mutex<_>>` cycles between peer endpoints or queues: peers reference
//!   one another strictly via generational [`EndpointId`] handles (`(index, generation)`).
//! - Strict global lock hierarchy:
//!   `gc_lock` < `abstract_ns / path_ns` < `Slot[i]` (strictly ascending `i`, deduped when `a == b`) < `free_list`.
//! - Zero callbacks or foreign FD drops under any lock: every wake event and foreign FD
//!   release is accumulated into [`DeferredActions`] for execution outside all locks.
//! - Hazard O:D11.4: explicit `blocker_pins` keep sockets pinned only by tasks blocked in
//!   `recvmsg` (with `fd_refs == 0`) alive across garbage collection.

pub mod gc;
pub mod snapshot;
pub mod types;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    DeferredActions, EndpointId, MsgFlags, PeerCredentials, Readiness, SCM_MAX_FD, SandboxEpoch,
    ShutdownHow, net_errno,
};
use crate::sockopt;
use crate::unix::types::{
    RecvControlLimit, RecvOutput, SendControl, UNIX_MAX_BACKLOG, UNIX_MAX_DGRAM_QLEN, UnixAddr,
    UnixConnState, UnixEndpoint, UnixMessage, UnixPathHook, UnixProcEntry, UnixRefCounts,
    UnixSockType,
};

pub use gc::{GcStats, UnixGcCounters};
pub use snapshot::{
    UnixConnStateSnapshot, UnixEndpointSnapshot, UnixMessageSnapshot, UnixSlotSnapshot,
    UnixTableSnapshot,
};

/// Maximum coalesced chunk size for consecutive plain `SOCK_STREAM` writes.
const STREAM_COALESCE_MAX: usize = 64 * 1024;

/// Internal table slot guarded by its own per-row mutex.
///
/// Generation parity: odd = live, even = free (matching `rvisor-kernel-table`).
pub(crate) struct Slot {
    pub generation: u32,
    pub retired: bool,
    pub endpoint: Option<UnixEndpoint>,
}

impl Slot {
    fn new_free() -> Self {
        Self {
            generation: 0,
            retired: false,
            endpoint: None,
        }
    }

    /// Advance generation from even (free) to odd (live).
    fn advance_generation_to_live(&mut self) -> u32 {
        debug_assert!(self.generation.is_multiple_of(2));
        self.generation = self.generation.wrapping_add(1);
        debug_assert!(!self.generation.is_multiple_of(2));
        self.generation
    }

    /// Advance generation from odd (live) to even (free). Returns `true` if slot must be retired.
    pub(crate) fn advance_generation_to_free(&mut self) -> bool {
        debug_assert!(!self.generation.is_multiple_of(2));
        if self.generation == u32::MAX {
            self.retired = true;
            return true;
        }
        self.generation += 1;
        debug_assert!(self.generation.is_multiple_of(2));
        if self.generation == u32::MAX - 1 {
            self.retired = true;
            return true;
        }
        false
    }

    fn live_mut(&mut self, id: EndpointId) -> Result<&mut UnixEndpoint, Errno> {
        if self.generation != id.generation {
            return Err(Errno::EBADF);
        }
        self.endpoint.as_mut().ok_or(Errno::EBADF)
    }

    fn live_ref(&self, id: EndpointId) -> Result<&UnixEndpoint, Errno> {
        if self.generation != id.generation {
            return Err(Errno::EBADF);
        }
        self.endpoint.as_ref().ok_or(Errno::EBADF)
    }
}

/// Extracted state from a torn-down endpoint, processed outside its slot lock.
pub(crate) struct ExtractedTeardown {
    pub id: EndpointId,
    pub local_addr: UnixAddr,
    pub peer: Option<EndpointId>,
    pub had_unread_data: bool,
    pub recv_queue: VecDeque<UnixMessage>,
    pub accept_queue: VecDeque<EndpointId>,
}

/// Ordered guard over 1 or 2 slots (`a == b` acquires only one lock — zero self-connect deadlock!).
enum PairLock<'a> {
    Same(MutexGuard<'a, Slot>),
    Distinct {
        low: MutexGuard<'a, Slot>,
        high: MutexGuard<'a, Slot>,
        a_is_low: bool,
    },
}

impl<'a> PairLock<'a> {
    fn get_both(&mut self) -> (&mut Slot, Option<&mut Slot>) {
        match self {
            Self::Same(g) => (g, None),
            Self::Distinct {
                low,
                high,
                a_is_low,
            } => {
                if *a_is_low {
                    (low, Some(high))
                } else {
                    (high, Some(low))
                }
            }
        }
    }
}

/// RAII blocker-pin guard keeping a Unix socket alive while a task is blocked in a syscall
/// (e.g. `recvmsg`, Hazard O:D11.4).
pub struct UnixBlockerGuard<'a> {
    table: &'a UnixTable,
    endpoint: EndpointId,
    active: bool,
}

impl<'a> UnixBlockerGuard<'a> {
    pub fn endpoint(&self) -> EndpointId {
        self.endpoint
    }

    /// Release the blocker pin explicitly, collecting any deferred teardown actions.
    pub fn release(mut self, deferred: &mut DeferredActions) -> Result<(), Errno> {
        self.active = false;
        self.table.unpin_blocker(self.endpoint, deferred)
    }
}

impl Drop for UnixBlockerGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut deferred = DeferredActions::new();
            let _ = self.table.unpin_blocker(self.endpoint, &mut deferred);
        }
    }
}

/// Returns `true` if a `send`/`sendmsg` error should deliver `SIGPIPE` to the calling thread.
pub const fn should_raise_sigpipe(err: Errno, flags: MsgFlags) -> bool {
    err.0 == Errno::EPIPE.0 && !flags.contains(MsgFlags::NOSIGNAL)
}

/// Bound filesystem pathname entry: `(endpoint_id, optional_vfs_inode)`.
pub(crate) type PathBinding = (EndpointId, Option<u64>);

/// Per-network-namespace table of Unix domain socket endpoints.
pub struct UnixTable {
    pub(crate) sandbox_epoch: SandboxEpoch,
    pub(crate) gc_lock: RwLock<()>,
    pub(crate) slots: RwLock<Vec<Arc<Mutex<Slot>>>>,
    pub(crate) free_list: Mutex<Vec<u32>>,
    pub(crate) abstract_ns: Mutex<BTreeMap<Vec<u8>, EndpointId>>,
    pub(crate) path_ns: Mutex<BTreeMap<Vec<u8>, PathBinding>>,
    pub(crate) path_hook: Option<Arc<dyn UnixPathHook>>,
    /// Next 20-bit candidate for Linux `unix_autobind` (`\0xxxxx`, 5 lowercase hex digits).
    pub(crate) autobind_next: AtomicU32,
    /// Cumulative number of full GC collection scans executed.
    pub(crate) gc_runs: AtomicU64,
    /// Cumulative number of unreachable endpoints reclaimed by GC.
    pub(crate) gc_collected: AtomicU64,
    /// Drains that stopped starting follow-up collections at their bound.
    pub(crate) gc_drain_limit_hits: AtomicU64,
    /// Monotonic generation bumped whenever an `SCM_RIGHTS` edge is queued,
    /// popped by non-peek `recvmsg`, or dropped via `release_inflight_file_descs`.
    pub(crate) gc_graph_gen: AtomicU64,
}

impl Default for UnixTable {
    fn default() -> Self {
        Self::new()
    }
}

impl UnixTable {
    /// Create an empty Unix domain socket table.
    pub fn new() -> Self {
        Self {
            sandbox_epoch: SandboxEpoch::INITIAL,
            gc_lock: RwLock::new(()),
            slots: RwLock::new(Vec::new()),
            free_list: Mutex::new(Vec::new()),
            abstract_ns: Mutex::new(BTreeMap::new()),
            path_ns: Mutex::new(BTreeMap::new()),
            path_hook: None,
            autobind_next: AtomicU32::new(1),
            gc_runs: AtomicU64::new(0),
            gc_collected: AtomicU64::new(0),
            gc_drain_limit_hits: AtomicU64::new(0),
            gc_graph_gen: AtomicU64::new(0),
        }
    }

    /// Create a Unix domain socket table backed by an external VFS path hook for
    /// `UnixAddr::Pathname` bindings.
    pub fn with_path_hook(path_hook: Arc<dyn UnixPathHook>) -> Self {
        let mut table = Self::new();
        table.path_hook = Some(path_hook);
        table
    }

    pub fn sandbox_epoch(&self) -> SandboxEpoch {
        self.sandbox_epoch
    }

    /// Returns `true` if `id` refers to a currently live endpoint.
    pub fn is_live(&self, id: EndpointId) -> bool {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let Ok(slot_arc) = self.slot_arc(id.index) else {
            return false;
        };
        let guard = slot_arc.lock().expect("slot lock poisoned");
        guard.generation == id.generation && guard.endpoint.is_some()
    }

    /// Inspect an endpoint's reference counts (`fd_refs`, `inflight_refs`, `blocker_pins`).
    pub fn ref_counts(&self, id: EndpointId) -> Result<UnixRefCounts, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let slot_arc = self.slot_arc(id.index)?;
        let guard = slot_arc.lock().expect("slot lock poisoned");
        Ok(guard.live_ref(id)?.refs)
    }

    /// Count currently live endpoints in the table.
    pub fn live_count(&self) -> usize {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let slot_arcs = self.slots.read().expect("slots poisoned").clone();
        let mut count = 0;
        for s in slot_arcs {
            if s.lock().expect("slot poisoned").endpoint.is_some() {
                count += 1;
            }
        }
        count
    }

    /// Cumulative cycle-collector counters (collections run and endpoints collected).
    pub fn gc_counters(&self) -> UnixGcCounters {
        UnixGcCounters {
            collections_run: self.gc_runs.load(Ordering::Relaxed),
            endpoints_collected: self.gc_collected.load(Ordering::Relaxed),
            drain_pass_limit_hits: self.gc_drain_limit_hits.load(Ordering::Relaxed),
        }
    }

    /// Count one drain that reached its bound on follow-up collections.
    pub(crate) fn note_gc_drain_limit_hit(&self) {
        self.gc_drain_limit_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Record the backing `FileDescription` `(index, generation)` on a live endpoint.
    ///
    /// Called by the VFS seam when installing a newly created Unix socket and by
    /// restore paths after creating the `FileDescription` for a restored endpoint so
    /// the VFS `SCM_RIGHTS` cycle collector tracks it.
    pub fn set_file_desc(&self, id: EndpointId, file_desc: (u32, u32)) {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        if let Ok(arc) = self.slot_arc(id.index) {
            let mut guard = arc.lock().expect("slot lock poisoned");
            if let Ok(ep) = guard.live_mut(id) {
                ep.file_desc = Some(file_desc);
            }
        }
    }

    /// Increment the GC edge-graph generation.
    #[inline]
    pub(crate) fn bump_gc_graph_gen(&self) {
        self.gc_graph_gen.fetch_add(1, Ordering::AcqRel);
    }

    /// Cheap check for whether candidate endpoint `id` should trigger a VFS cycle
    /// collection:
    /// 1. `id` must hold at least one outgoing `SCM_RIGHTS` edge — either in its own
    ///    `recv_queue`, or in the `recv_queue` of an unaccepted connection waiting in
    ///    its `accept_queue` (a listener with only empty/data-only embryos returns `false`).
    /// 2. `id`'s `gc_rescue_stamp` must not equal `(latest_collection_id, current_graph_gen)`.
    ///
    /// Locks held: `gc_lock.read()`, and at most one `Slot` lock at a time (`Slot[id]` is
    /// dropped before inspecting any embryo slot), strictly preserving `gc_lock < Slot[i]`.
    pub(crate) fn should_collect_candidate(&self, id: EndpointId) -> bool {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let Ok(arc) = self.slot_arc(id.index) else {
            return false;
        };
        let (mut has_edges, stamp, accept_children) = {
            let guard = arc.lock().expect("slot lock poisoned");
            let Ok(ep) = guard.live_ref(id) else {
                return false;
            };
            let has_recv_rights = ep.recv_queue.iter().any(|m| !m.rights.is_empty());
            let children = if !has_recv_rights
                && let UnixConnState::Listening { accept_queue, .. } = &ep.state
                && !accept_queue.is_empty()
            {
                accept_queue.iter().copied().collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (has_recv_rights, ep.gc_rescue_stamp, children)
        };
        if !has_edges {
            for child_id in accept_children {
                let Ok(child_arc) = self.slot_arc(child_id.index) else {
                    continue;
                };
                let c_guard = child_arc.lock().expect("slot lock poisoned");
                if c_guard.generation == child_id.generation
                    && let Some(child_ep) = &c_guard.endpoint
                    && child_ep.recv_queue.iter().any(|m| !m.rights.is_empty())
                {
                    has_edges = true;
                    break;
                }
            }
        }
        if !has_edges {
            return false;
        }
        let latest_id = self.gc_runs.load(Ordering::Acquire);
        let current_gen = self.gc_graph_gen.load(Ordering::Acquire);
        stamp != Some((latest_id, current_gen))
    }

    fn slot_arc(&self, index: u32) -> Result<Arc<Mutex<Slot>>, Errno> {
        let slots = self.slots.read().expect("slots lock poisoned");
        slots.get(index as usize).cloned().ok_or(Errno::EBADF)
    }

    /// Allocate a free slot index (never holding any endpoint lock).
    fn alloc_slot_index(&self) -> Result<(u32, Arc<Mutex<Slot>>), Errno> {
        {
            let mut free = self.free_list.lock().expect("free_list poisoned");
            if let Some(idx) = free.pop() {
                drop(free);
                let arc = self.slot_arc(idx)?;
                return Ok((idx, arc));
            }
        }

        let mut slots = self.slots.write().expect("slots write poisoned");
        let idx = u32::try_from(slots.len()).map_err(|_| Errno::ENOMEM)?;
        let arc = Arc::new(Mutex::new(Slot::new_free()));
        slots.push(Arc::clone(&arc));
        Ok((idx, arc))
    }

    fn return_unused_slot_index(&self, idx: u32) {
        self.free_list.lock().expect("free_list poisoned").push(idx);
    }

    /// Lock two slots in strictly ascending `index` order, deduplicating if `a == b`.
    fn lock_pair<'a>(
        a_idx: u32,
        a_arc: &'a Mutex<Slot>,
        b_idx: u32,
        b_arc: &'a Mutex<Slot>,
    ) -> PairLock<'a> {
        if a_idx == b_idx {
            PairLock::Same(a_arc.lock().expect("slot lock poisoned"))
        } else if a_idx < b_idx {
            let low = a_arc.lock().expect("slot lock poisoned");
            let high = b_arc.lock().expect("slot lock poisoned");
            PairLock::Distinct {
                low,
                high,
                a_is_low: true,
            }
        } else {
            let low = b_arc.lock().expect("slot lock poisoned");
            let high = a_arc.lock().expect("slot lock poisoned");
            PairLock::Distinct {
                low,
                high,
                a_is_low: false,
            }
        }
    }

    /// Create an unbound Unix domain socket (`socket(AF_UNIX, sock_type, 0)`).
    pub fn socket(
        &self,
        sock_type: UnixSockType,
        creator_creds: PeerCredentials,
    ) -> Result<EndpointId, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let (idx, arc) = self.alloc_slot_index()?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let generation = guard.advance_generation_to_live();
        guard.endpoint = Some(UnixEndpoint::new(sock_type, creator_creds, 1));
        Ok(EndpointId::new(idx, generation))
    }

    /// Create a connected pair of unbound Unix sockets (`socketpair(AF_UNIX, sock_type, 0)`).
    pub fn socketpair(
        &self,
        sock_type: UnixSockType,
        creds: PeerCredentials,
    ) -> Result<(EndpointId, EndpointId), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let (idx_a, arc_a) = self.alloc_slot_index()?;
        let (idx_b, arc_b) = match self.alloc_slot_index() {
            Ok(pair) => pair,
            Err(e) => {
                self.return_unused_slot_index(idx_a);
                return Err(e);
            }
        };

        let mut pair = Self::lock_pair(idx_a, &arc_a, idx_b, &arc_b);
        let (slot_a, slot_b) = pair.get_both();
        let slot_b = slot_b.expect("socketpair allocates two distinct indices");

        let gen_a = slot_a.advance_generation_to_live();
        let gen_b = slot_b.advance_generation_to_live();
        let id_a = EndpointId::new(idx_a, gen_a);
        let id_b = EndpointId::new(idx_b, gen_b);

        let mut ep_a = UnixEndpoint::new(sock_type, creds, 1);
        ep_a.state = UnixConnState::Connected { peer: id_b };
        ep_a.peer_creds = Some(creds);

        let mut ep_b = UnixEndpoint::new(sock_type, creds, 1);
        ep_b.state = UnixConnState::Connected { peer: id_a };
        ep_b.peer_creds = Some(creds);

        slot_a.endpoint = Some(ep_a);
        slot_b.endpoint = Some(ep_b);

        Ok((id_a, id_b))
    }

    /// Duplicate an open file description reference (`fd_refs += 1`).
    pub fn dup_fd(&self, id: EndpointId) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        ep.refs.fd_refs = ep
            .refs
            .fd_refs
            .checked_add(1)
            .ok_or(net_errno::ETOOMANYREFS)?;
        Ok(())
    }

    /// Pin an endpoint for a task entering a blocking syscall (e.g. `recvmsg`, Hazard O:D11.4).
    ///
    /// Survives snapshot/restore when stored in a task row, and prevents GC collection
    /// even if all FD-table references (`fd_refs`) are closed while blocked.
    pub fn pin_blocker(&self, id: EndpointId) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        ep.refs.blocker_pins = ep
            .refs
            .blocker_pins
            .checked_add(1)
            .ok_or(net_errno::ETOOMANYREFS)?;
        Ok(())
    }

    /// Acquire a scoped RAII [`UnixBlockerGuard`] for a blocking operation.
    pub fn pin_blocker_guard(&self, id: EndpointId) -> Result<UnixBlockerGuard<'_>, Errno> {
        self.pin_blocker(id)?;
        Ok(UnixBlockerGuard {
            table: self,
            endpoint: id,
            active: true,
        })
    }

    /// Release a blocker pin (`blocker_pins -= 1`), triggering teardown if all refs reach zero.
    pub fn unpin_blocker(
        &self,
        id: EndpointId,
        deferred: &mut DeferredActions,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let teardown = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(id)?;
            if ep.refs.blocker_pins == 0 {
                return Err(Errno::EINVAL);
            }
            ep.refs.blocker_pins -= 1;
            if ep.refs.total() == 0 {
                Some(self.extract_dead_slot_locked(id, &mut guard))
            } else {
                None
            }
        };
        if let Some((item, recycled)) = teardown {
            if let Some(idx) = recycled {
                self.free_list.lock().expect("free_list poisoned").push(idx);
            }
            self.finish_teardown_cascade(item, deferred);
        }
        Ok(())
    }

    /// Close one FD-table reference (`fd_refs -= 1`).
    ///
    /// Returns `Ok(true)` if the endpoint reached zero total references and was destroyed,
    /// or `Ok(false)` if it remains alive via another FD, an in-flight `SCM_RIGHTS` reference,
    /// or an active `blocker_pins` pin.
    pub fn close(&self, id: EndpointId, deferred: &mut DeferredActions) -> Result<bool, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let teardown = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(id)?;
            if ep.refs.fd_refs == 0 {
                return Err(Errno::EBADF);
            }
            ep.refs.fd_refs -= 1;
            if ep.refs.total() == 0 {
                Some(self.extract_dead_slot_locked(id, &mut guard))
            } else {
                None
            }
        };
        if let Some((item, recycled)) = teardown {
            if let Some(idx) = recycled {
                self.free_list.lock().expect("free_list poisoned").push(idx);
            }
            self.finish_teardown_cascade(item, deferred);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn extract_dead_slot_locked(
        &self,
        id: EndpointId,
        guard: &mut Slot,
    ) -> (ExtractedTeardown, Option<u32>) {
        let ep = guard.endpoint.take().expect("endpoint was live");
        let retired = guard.advance_generation_to_free();
        let recycled = if retired { None } else { Some(id.index) };
        let had_unread_data = ep.sock_type.is_connection_oriented() && ep.recv_bytes > 0;
        let peer = if ep.sock_type.is_connection_oriented() {
            ep.connected_peer()
        } else {
            None
        };
        let accept_queue = match ep.state {
            UnixConnState::Listening { accept_queue, .. } => accept_queue,
            _ => VecDeque::new(),
        };
        (
            ExtractedTeardown {
                id,
                local_addr: ep.local_addr,
                peer,
                had_unread_data,
                recv_queue: ep.recv_queue,
                accept_queue,
            },
            recycled,
        )
    }

    /// Iteratively tear down an endpoint and any cascading zero-ref in-flight Unix endpoints
    /// (O(1) stack depth, never holding more than one slot lock at a time, deferring all wakes
    /// and foreign FD releases into `deferred`).
    fn finish_teardown_cascade(&self, initial: ExtractedTeardown, deferred: &mut DeferredActions) {
        let mut worklist = vec![initial];

        while let Some(item) = worklist.pop() {
            let closed_addr = item.local_addr;
            match &closed_addr {
                UnixAddr::Abstract(name) => {
                    let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                    if ns.get(name) == Some(&item.id) {
                        ns.remove(name);
                    }
                }
                UnixAddr::Pathname(path) => {
                    if let Some(hook) = &self.path_hook {
                        hook.unbind_path(path, item.id);
                    } else {
                        let mut ns = self.path_ns.lock().expect("path_ns poisoned");
                        if ns.get(path).map(|(id, _)| *id) == Some(item.id) {
                            ns.remove(path);
                        }
                    }
                }
                UnixAddr::Unbound => {}
            }

            if let Some(peer_id) = item.peer
                && let Ok(p_arc) = self.slot_arc(peer_id.index)
            {
                let mut p_guard = p_arc.lock().expect("peer slot lock poisoned");
                if p_guard.generation == peer_id.generation
                    && let Some(peer_ep) = &mut p_guard.endpoint
                    && peer_ep.connected_peer() == Some(item.id)
                {
                    if !closed_addr.is_unbound() {
                        for msg in &mut peer_ep.recv_queue {
                            if msg.sender_addr.is_unbound() {
                                msg.sender_addr = closed_addr.clone();
                            }
                        }
                    }
                    peer_ep.peer_closed = true;
                    peer_ep.peer_shut_wr = true;
                    let mut wake = Readiness::IN | Readiness::HUP | Readiness::RDHUP;
                    if item.had_unread_data {
                        peer_ep.peer_reset = true;
                        peer_ep.options.last_error = net_errno::ECONNRESET.0;
                        wake |= Readiness::ERR;
                    }
                    deferred.push_wake(peer_id.wait_token(), wake);
                }
            }

            for child_id in item.accept_queue {
                if let Some(mut next) = self.dec_inflight_and_maybe_extract(child_id) {
                    // Linux `unix_release_sock`: closing a listener with unaccepted
                    // connections resets each pending client with `ECONNRESET`.
                    next.had_unread_data = true;
                    worklist.push(next);
                }
            }

            for msg in item.recv_queue {
                for fd in msg.rights {
                    if let Some(right_ep) = fd.unix_endpoint {
                        if let Some(next) = self.dec_inflight_and_maybe_extract(right_ep) {
                            worklist.push(next);
                        }
                    } else {
                        deferred.push_release_fd(fd);
                    }
                }
            }
        }
    }

    fn dec_inflight_and_maybe_extract(&self, id: EndpointId) -> Option<ExtractedTeardown> {
        let arc = self.slot_arc(id.index).ok()?;
        let extracted = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            if guard.generation != id.generation {
                return None;
            }
            let ep = guard.endpoint.as_mut()?;
            ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
            if ep.refs.total() == 0 {
                Some(self.extract_dead_slot_locked(id, &mut guard))
            } else {
                None
            }
        };
        if let Some((item, recycled)) = extracted {
            if let Some(idx) = recycled {
                self.free_list.lock().expect("free_list poisoned").push(idx);
            }
            Some(item)
        } else {
            None
        }
    }

    /// Bind an unbound Unix socket to an abstract name or filesystem pathname.
    pub fn bind(&self, id: EndpointId, addr: UnixAddr) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;

        match addr {
            UnixAddr::Unbound => {
                // Linux `unix_autobind`: `bind(fd, &sa_family_only, sizeof(sa_family_t))`
                // assigns a free 5-lowercase-hex-digit abstract namespace name (`\0xxxxx`).
                // Strict lock order: abstract_ns -> Slot(id).
                let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                let mut guard = arc.lock().expect("slot lock poisoned");
                let ep = guard.live_mut(id)?;
                if !ep.local_addr.is_unbound() {
                    return Ok(());
                }
                const AUTOBIND_SPACE: u32 = 0x10_0000; // 5 hex digits (0x00000..=0xfffff)
                let start = self.autobind_next.fetch_add(1, Ordering::Relaxed) & 0x000f_ffff;
                for offset in 0..AUTOBIND_SPACE {
                    let candidate = start.wrapping_add(offset) & 0x000f_ffff;
                    let name = format!("{candidate:05x}").into_bytes();
                    if let std::collections::btree_map::Entry::Vacant(slot) = ns.entry(name) {
                        self.autobind_next
                            .store(candidate.wrapping_add(1) & 0x000f_ffff, Ordering::Relaxed);
                        ep.local_addr = UnixAddr::Abstract(slot.key().clone());
                        slot.insert(id);
                        return Ok(());
                    }
                }
                Err(Errno::ENOSPC)
            }
            UnixAddr::Abstract(name) => {
                if name.is_empty() || name.len() > types::UNIX_PATH_MAX - 1 {
                    return Err(Errno::EINVAL);
                }
                // Strict lock order: abstract_ns -> Slot(id).
                let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                if ns.contains_key(&name) {
                    return Err(net_errno::EADDRINUSE);
                }
                let mut guard = arc.lock().expect("slot lock poisoned");
                let ep = guard.live_mut(id)?;
                if !ep.local_addr.is_unbound() {
                    return Err(Errno::EINVAL);
                }
                ep.local_addr = UnixAddr::Abstract(name.clone());
                ns.insert(name, id);
                Ok(())
            }
            UnixAddr::Pathname(path) => {
                if path.is_empty() || path.len() >= types::UNIX_PATH_MAX || path.contains(&0) {
                    return Err(Errno::EINVAL);
                }
                if let Some(hook) = &self.path_hook {
                    {
                        let guard = arc.lock().expect("slot lock poisoned");
                        let ep = guard.live_ref(id)?;
                        if !ep.local_addr.is_unbound() {
                            return Err(Errno::EINVAL);
                        }
                    }
                    // Invoke VFS hook with NO slot lock held.
                    hook.bind_path(&path, id)?;
                    let mut guard = arc.lock().expect("slot lock poisoned");
                    let res = match guard.live_mut(id) {
                        Ok(ep) if ep.local_addr.is_unbound() => {
                            ep.local_addr = UnixAddr::Pathname(path.clone());
                            Ok(())
                        }
                        Ok(_) => Err(Errno::EINVAL),
                        Err(e) => Err(e),
                    };
                    drop(guard);
                    if res.is_err() {
                        hook.unbind_path(&path, id);
                    }
                    res
                } else {
                    // Strict lock order: path_ns -> Slot(id).
                    let mut ns = self.path_ns.lock().expect("path_ns poisoned");
                    if ns.contains_key(&path) {
                        return Err(net_errno::EADDRINUSE);
                    }
                    let mut guard = arc.lock().expect("slot lock poisoned");
                    let ep = guard.live_mut(id)?;
                    if !ep.local_addr.is_unbound() {
                        return Err(Errno::EINVAL);
                    }
                    ep.local_addr = UnixAddr::Pathname(path.clone());
                    ns.insert(path, (id, None));
                    Ok(())
                }
            }
        }
    }

    /// Pre-validate a pathname `bind(2)` before creating any VFS `S_IFSOCK` node.
    ///
    /// Verifies that `path` is non-empty, `< UNIX_PATH_MAX`, contains no embedded NULs,
    /// and that `id` is a live, currently unbound endpoint (`EINVAL` otherwise).
    pub fn validate_pathname_bind(&self, id: EndpointId, path: &[u8]) -> Result<(), Errno> {
        if path.is_empty() || path.len() >= types::UNIX_PATH_MAX || path.contains(&0) {
            return Err(Errno::EINVAL);
        }
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_ref(id)?;
        if !ep.local_addr.is_unbound() {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Bind an unbound Unix socket to a filesystem pathname whose VFS socket inode
    /// was just freshly created via `mknod(S_IFSOCK)`. Replaces any stale `path_ns`
    /// entry whose previous VFS node was unlinked while its socket remained open.
    pub fn bind_pathname_vfs(
        &self,
        id: EndpointId,
        path: Vec<u8>,
        vfs_ino: Option<u64>,
    ) -> Result<(), Errno> {
        if path.is_empty() || path.len() >= types::UNIX_PATH_MAX || path.contains(&0) {
            return Err(Errno::EINVAL);
        }
        if self.path_hook.is_some() {
            return self.bind(id, UnixAddr::Pathname(path));
        }
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut ns = self.path_ns.lock().expect("path_ns poisoned");
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        if !ep.local_addr.is_unbound() {
            return Err(Errno::EINVAL);
        }
        ep.local_addr = UnixAddr::Pathname(path.clone());
        ns.insert(path, (id, vfs_ino));
        Ok(())
    }

    /// Verify that a VFS-resolved socket inode `vfs_ino` matches the currently bound
    /// `path_ns` entry for `path`. Returns `Err(ECONNREFUSED)` if no socket is bound
    /// at `path` or if the bound entry recorded a different VFS inode number.
    pub fn verify_pathname_vfs_ino(&self, path: &[u8], vfs_ino: u64) -> Result<(), Errno> {
        if self.path_hook.is_some() {
            return Ok(());
        }
        let ns = self.path_ns.lock().expect("path_ns poisoned");
        match ns.get(path) {
            Some(&(_, Some(bound_ino))) if bound_ino != vfs_ino => Err(net_errno::ECONNREFUSED),
            Some(_) => Ok(()),
            None => Err(net_errno::ECONNREFUSED),
        }
    }

    /// Returns `true` if `id` is a live `SOCK_DGRAM` endpoint.
    pub fn is_dgram(&self, id: EndpointId) -> bool {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let Ok(arc) = self.slot_arc(id.index) else {
            return false;
        };
        let guard = arc.lock().expect("slot lock poisoned");
        guard
            .live_ref(id)
            .is_ok_and(|ep| ep.sock_type == UnixSockType::Dgram)
    }

    /// Put a bound `SOCK_STREAM` or `SOCK_SEQPACKET` socket into listening state.
    pub fn listen(
        &self,
        id: EndpointId,
        backlog: i32,
        listen_creds: PeerCredentials,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;

        if !ep.sock_type.is_connection_oriented() {
            return Err(net_errno::EOPNOTSUPP);
        }
        if ep.local_addr.is_unbound() {
            return Err(Errno::EINVAL);
        }

        let cap = if backlog <= 0 {
            1
        } else {
            (backlog as usize).min(UNIX_MAX_BACKLOG)
        };

        match &mut ep.state {
            UnixConnState::Unconnected => {
                ep.state = UnixConnState::Listening {
                    backlog: cap,
                    accept_queue: VecDeque::new(),
                };
                ep.listen_creds = Some(listen_creds);
                Ok(())
            }
            UnixConnState::Listening { backlog: b, .. } => {
                *b = cap;
                ep.listen_creds = Some(listen_creds);
                Ok(())
            }
            UnixConnState::Connected { .. } => Err(Errno::EINVAL),
        }
    }

    fn resolve_addr(&self, addr: &UnixAddr) -> Result<EndpointId, Errno> {
        match addr {
            UnixAddr::Unbound => Err(Errno::EINVAL),
            UnixAddr::Abstract(name) => {
                let ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                ns.get(name).copied().ok_or(net_errno::ECONNREFUSED)
            }
            UnixAddr::Pathname(path) => {
                if let Some(hook) = &self.path_hook {
                    hook.lookup_path(path)
                } else {
                    let ns = self.path_ns.lock().expect("path_ns poisoned");
                    ns.get(path).map(|(id, _)| *id).ok_or(Errno::ENOENT)
                }
            }
        }
    }

    /// Connect a Unix socket to a bound address (or disconnect a `SOCK_DGRAM` socket with `UnixAddr::Unbound`).
    pub fn connect(
        &self,
        client_id: EndpointId,
        target_addr: &UnixAddr,
        caller_creds: PeerCredentials,
        deferred: &mut DeferredActions,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let client_arc = self.slot_arc(client_id.index)?;

        let client_type = {
            let guard = client_arc.lock().expect("slot lock poisoned");
            guard.live_ref(client_id)?.sock_type
        };

        if client_type == UnixSockType::Dgram && target_addr.is_unbound() {
            let mut guard = client_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(client_id)?;
            ep.state = UnixConnState::Unconnected;
            ep.peer_creds = None;
            return Ok(());
        }

        // Resolve target outside all endpoint locks.
        let server_id = self.resolve_addr(target_addr)?;
        let server_arc = self.slot_arc(server_id.index)?;

        let is_abstract = matches!(target_addr, UnixAddr::Abstract(_));
        let wrong_type_err = if is_abstract {
            // Linux `unix_find_socket_byname` matches abstract sockets by (name, sk_type),
            // so a type mismatch appears as not-found (`ECONNREFUSED`).
            net_errno::ECONNREFUSED
        } else {
            net_errno::EPROTOTYPE
        };

        if client_type == UnixSockType::Dgram {
            // Lock (client, server) in strictly ascending index order; self-connect locks ONCE!
            let mut pair =
                Self::lock_pair(client_id.index, &client_arc, server_id.index, &server_arc);
            match pair.get_both() {
                (same_slot, None) => {
                    let ep = same_slot.live_mut(client_id)?;
                    if ep.sock_type != UnixSockType::Dgram {
                        return Err(wrong_type_err);
                    }
                    ep.state = UnixConnState::Connected { peer: client_id };
                    ep.peer_creds = Some(ep.creator_creds);
                }
                (client_slot, Some(server_slot)) => {
                    let server_ep = server_slot
                        .live_ref(server_id)
                        .map_err(|_| net_errno::ECONNREFUSED)?;
                    if server_ep.sock_type != UnixSockType::Dgram {
                        return Err(wrong_type_err);
                    }
                    let server_creds = server_ep.creator_creds;
                    let client_ep = client_slot.live_mut(client_id)?;
                    client_ep.state = UnixConnState::Connected { peer: server_id };
                    client_ep.peer_creds = Some(server_creds);
                }
            }
            deferred.push_wake(client_id.wait_token(), Readiness::OUT);
            return Ok(());
        }

        // Connection-oriented (SOCK_STREAM / SOCK_SEQPACKET):
        // Pre-allocate the accepted server-side peer slot BEFORE locking (client, server).
        let (acc_idx, acc_arc) = self.alloc_slot_index()?;

        let mut order: Vec<(u32, Arc<Mutex<Slot>>)> = vec![
            (client_id.index, Arc::clone(&client_arc)),
            (server_id.index, Arc::clone(&server_arc)),
            (acc_idx, Arc::clone(&acc_arc)),
        ];
        order.sort_by_key(|(idx, _)| *idx);
        order.dedup_by_key(|(idx, _)| *idx);

        let mut guards: Vec<(u32, MutexGuard<'_, Slot>)> = order
            .iter()
            .map(|(idx, arc)| (*idx, arc.lock().expect("slot lock poisoned")))
            .collect();

        if client_id.index == server_id.index {
            drop(guards);
            self.return_unused_slot_index(acc_idx);
            return Err(Errno::EINVAL);
        }

        let validation: Result<(UnixSockType, UnixAddr, Option<PeerCredentials>, bool), Errno> =
            (|| {
                let client_slot = &guards
                    .iter()
                    .find(|(idx, _)| *idx == client_id.index)
                    .unwrap()
                    .1;
                let client_ep = client_slot.live_ref(client_id)?;
                match client_ep.state {
                    UnixConnState::Unconnected => {}
                    UnixConnState::Connected { .. } => return Err(net_errno::EISCONN),
                    UnixConnState::Listening { .. } => return Err(Errno::EINVAL),
                }

                let server_slot = &guards
                    .iter()
                    .find(|(idx, _)| *idx == server_id.index)
                    .unwrap()
                    .1;
                let server_ep = server_slot
                    .live_ref(server_id)
                    .map_err(|_| net_errno::ECONNREFUSED)?;
                if server_ep.sock_type != client_ep.sock_type {
                    return Err(wrong_type_err);
                }
                match &server_ep.state {
                    UnixConnState::Listening {
                        backlog,
                        accept_queue,
                    } => {
                        if accept_queue.len() >= *backlog {
                            return Err(Errno::EAGAIN);
                        }
                    }
                    _ => return Err(net_errno::ECONNREFUSED),
                }
                Ok((
                    server_ep.sock_type,
                    server_ep.local_addr.clone(),
                    server_ep.listen_creds.or(Some(server_ep.creator_creds)),
                    server_ep.options.passcred,
                ))
            })();

        let (sock_type, server_addr, server_creds, inherit_passcred) = match validation {
            Ok(info) => info,
            Err(e) => {
                drop(guards);
                self.return_unused_slot_index(acc_idx);
                return Err(e);
            }
        };

        let accepted_id = {
            let acc_slot = &mut guards
                .iter_mut()
                .find(|(idx, _)| *idx == acc_idx)
                .unwrap()
                .1;
            let acc_gen = acc_slot.advance_generation_to_live();
            let id = EndpointId::new(acc_idx, acc_gen);
            let mut ep = UnixEndpoint::new(sock_type, server_creds.unwrap_or(caller_creds), 0);
            ep.refs.inflight_refs = 1;
            ep.local_addr = server_addr;
            ep.state = UnixConnState::Connected { peer: client_id };
            ep.peer_creds = Some(caller_creds);
            ep.options.passcred = inherit_passcred;
            acc_slot.endpoint = Some(ep);
            id
        };

        {
            let client_slot = &mut guards
                .iter_mut()
                .find(|(idx, _)| *idx == client_id.index)
                .unwrap()
                .1;
            let client_ep = client_slot.live_mut(client_id).expect("validated live");
            client_ep.state = UnixConnState::Connected { peer: accepted_id };
            client_ep.peer_creds = server_creds;
        }

        {
            let server_slot = &mut guards
                .iter_mut()
                .find(|(idx, _)| *idx == server_id.index)
                .unwrap()
                .1;
            let server_ep = server_slot.live_mut(server_id).expect("validated live");
            if let UnixConnState::Listening { accept_queue, .. } = &mut server_ep.state {
                accept_queue.push_back(accepted_id);
            }
        }

        drop(guards);

        deferred.push_wake(server_id.wait_token(), Readiness::IN);
        deferred.push_wake(client_id.wait_token(), Readiness::OUT);
        Ok(())
    }

    /// Accept the next pending connection from a listening Unix socket.
    pub fn accept(
        &self,
        listener_id: EndpointId,
        deferred: &mut DeferredActions,
    ) -> Result<(EndpointId, UnixAddr), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let listener_arc = self.slot_arc(listener_id.index)?;

        let accepted_id = {
            let mut guard = listener_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(listener_id)?;
            if !ep.sock_type.is_connection_oriented() {
                return Err(net_errno::EOPNOTSUPP);
            }
            match &mut ep.state {
                UnixConnState::Listening { accept_queue, .. } => {
                    accept_queue.pop_front().ok_or(Errno::EAGAIN)?
                }
                _ => return Err(Errno::EINVAL),
            }
        };

        let acc_arc = self.slot_arc(accepted_id.index)?;
        let peer_id = {
            let mut guard = acc_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(accepted_id)?;
            ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
            ep.refs.fd_refs = ep
                .refs
                .fd_refs
                .checked_add(1)
                .ok_or(net_errno::ETOOMANYREFS)?;
            ep.connected_peer()
        };

        let peer_addr = if let Some(pid) = peer_id {
            if let Ok(p_arc) = self.slot_arc(pid.index) {
                let g = p_arc.lock().expect("slot lock poisoned");
                g.live_ref(pid)
                    .map(|p| p.local_addr.clone())
                    .unwrap_or(UnixAddr::Unbound)
            } else {
                UnixAddr::Unbound
            }
        } else {
            UnixAddr::Unbound
        };

        deferred.push_wake(listener_id.wait_token(), Readiness::OUT);
        Ok((accepted_id, peer_addr))
    }

    /// Convenience wrapper over [`Self::sendmsg`] with no destination address and no control data.
    pub fn send(
        &self,
        sender_id: EndpointId,
        data: &[u8],
        flags: MsgFlags,
        caller_creds: PeerCredentials,
        deferred: &mut DeferredActions,
    ) -> Result<usize, Errno> {
        self.sendmsg(
            sender_id,
            data,
            None,
            SendControl::default(),
            flags,
            caller_creds,
            deferred,
        )
    }

    /// Send data and optional ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) on a Unix socket.
    ///
    /// When `Err(Errno::EPIPE)` is returned, callers should check [`should_raise_sigpipe`]
    /// (`!flags.contains(MsgFlags::NOSIGNAL)`) to determine whether to deliver `SIGPIPE`.
    #[allow(clippy::too_many_arguments)]
    pub fn sendmsg(
        &self,
        sender_id: EndpointId,
        data: &[u8],
        dest_addr: Option<&UnixAddr>,
        control: SendControl,
        _flags: MsgFlags,
        caller_creds: PeerCredentials,
        deferred: &mut DeferredActions,
    ) -> Result<usize, Errno> {
        if control.rights.len() > SCM_MAX_FD {
            return Err(Errno::EINVAL);
        }

        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let sender_arc = self.slot_arc(sender_id.index)?;

        // Phase 1: Inspect sender and determine target endpoint without nesting namespace & slot locks.
        let (sender_type, maybe_peer, sender_addr) = {
            let guard = sender_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(sender_id)?;
            if ep.shut_wr {
                return Err(Errno::EPIPE);
            }
            match ep.sock_type {
                UnixSockType::Stream => {
                    if dest_addr.is_some() {
                        return match ep.state {
                            UnixConnState::Connected { .. } => Err(net_errno::EISCONN),
                            _ => Err(net_errno::EOPNOTSUPP),
                        };
                    }
                    let peer = match ep.state {
                        UnixConnState::Connected { peer } => peer,
                        _ => return Err(net_errno::ENOTCONN),
                    };
                    (ep.sock_type, Some(peer), ep.local_addr.clone())
                }
                UnixSockType::SeqPacket => {
                    // Linux `unix_seqpacket_sendmsg` requires `TCP_ESTABLISHED` (`ENOTCONN`
                    // regardless of whether `dest_addr` was provided) and ignores any
                    // destination address once connected.
                    let peer = match ep.state {
                        UnixConnState::Connected { peer } => peer,
                        _ => return Err(net_errno::ENOTCONN),
                    };
                    (ep.sock_type, Some(peer), ep.local_addr.clone())
                }
                UnixSockType::Dgram => {
                    let peer = match ep.state {
                        UnixConnState::Connected { peer } => Some(peer),
                        _ => None,
                    };
                    (ep.sock_type, peer, ep.local_addr.clone())
                }
            }
        };

        let target_id = if sender_type == UnixSockType::Dgram
            && let Some(addr) = dest_addr
        {
            self.resolve_addr(addr)?
        } else {
            maybe_peer.ok_or(net_errno::EDESTADDRREQ)?
        };
        let target_arc = self.slot_arc(target_id.index).map_err(|_| {
            if sender_type.is_connection_oriented() {
                Errno::EPIPE
            } else {
                net_errno::ECONNREFUSED
            }
        })?;

        // Linux `unix_stream_sendmsg`: a 0-length send on `SOCK_STREAM` never allocates
        // an skb, so any attached `SCM_RIGHTS` FDs are discarded after validating peer state.
        let discard_zero_stream = sender_type == UnixSockType::Stream && data.is_empty();
        let had_rights = !control.rights.is_empty();
        let wrong_type_err = if matches!(dest_addr, Some(UnixAddr::Abstract(_))) {
            net_errno::ECONNREFUSED
        } else {
            net_errno::EPROTOTYPE
        };

        // Phase 2: Pre-increment `inflight_refs` for any Unix sockets inside `SCM_RIGHTS`
        // (one slot at a time so we never nest arbitrary rights locks with sender/target).
        let mut incremented_rights: Vec<EndpointId> = Vec::new();
        if !discard_zero_stream {
            for fd in &control.rights {
                if let Some(r_ep) = fd.unix_endpoint {
                    let res = (|| -> Result<(), Errno> {
                        let r_arc = self.slot_arc(r_ep.index)?;
                        let mut r_guard = r_arc.lock().expect("right slot lock poisoned");
                        let ep = r_guard.live_mut(r_ep)?;
                        ep.refs.inflight_refs = ep
                            .refs
                            .inflight_refs
                            .checked_add(1)
                            .ok_or(net_errno::ETOOMANYREFS)?;
                        Ok(())
                    })();
                    if let Err(e) = res {
                        self.rollback_inflight_increments(&incremented_rights, deferred);
                        return Err(e);
                    }
                    incremented_rights.push(r_ep);
                }
            }
        }

        // Phase 3: Lock (sender, target) in strictly ascending index order (self-send locks ONCE).
        let mut discarded_rights: Vec<crate::abi::FdHandle> = Vec::new();
        let send_result: Result<usize, Errno> = {
            let mut pair =
                Self::lock_pair(sender_id.index, &sender_arc, target_id.index, &target_arc);
            match pair.get_both() {
                (same_slot, None) => {
                    let ep = same_slot.live_mut(sender_id)?;
                    if ep.shut_wr || ep.shut_rd {
                        Err(Errno::EPIPE)
                    } else if ep.sock_type != sender_type {
                        Err(wrong_type_err)
                    } else if discard_zero_stream {
                        discarded_rights = control.rights;
                        Ok(0)
                    } else {
                        let sender_passcred = ep.options.passcred;
                        let sender_sndbuf = ep.options.sndbuf as usize;
                        let sender_sndbuf_locked = ep.options.sndbuf_locked;
                        let effective_creds = if caller_creds.pid == 0 && ep.creator_creds.pid != 0
                        {
                            ep.creator_creds
                        } else {
                            caller_creds
                        };
                        enqueue_into_target(
                            ep,
                            sender_type,
                            sender_sndbuf,
                            sender_sndbuf_locked,
                            sender_passcred,
                            sender_addr,
                            data,
                            control,
                            effective_creds,
                        )
                    }
                }
                (sender_slot, Some(target_slot)) => {
                    let sender_info =
                        (|| -> Result<(usize, bool, bool, PeerCredentials), Errno> {
                            let s_ep = sender_slot.live_ref(sender_id)?;
                            if s_ep.shut_wr {
                                return Err(Errno::EPIPE);
                            }
                            if s_ep.sock_type.is_connection_oriented() && s_ep.peer_closed {
                                return Err(Errno::EPIPE);
                            }
                            let effective_creds =
                                if caller_creds.pid == 0 && s_ep.creator_creds.pid != 0 {
                                    s_ep.creator_creds
                                } else {
                                    caller_creds
                                };
                            Ok((
                                s_ep.options.sndbuf as usize,
                                s_ep.options.sndbuf_locked,
                                s_ep.options.passcred,
                                effective_creds,
                            ))
                        })();

                    match sender_info {
                        Err(e) => Err(e),
                        Ok((
                            sender_sndbuf,
                            sender_sndbuf_locked,
                            sender_passcred,
                            effective_creds,
                        )) => {
                            let target_res = target_slot.live_mut(target_id).map_err(|_| {
                                if sender_type.is_connection_oriented() {
                                    Errno::EPIPE
                                } else {
                                    net_errno::ECONNREFUSED
                                }
                            });
                            match target_res {
                                Err(e) => Err(e),
                                Ok(t_ep) => {
                                    if t_ep.sock_type != sender_type {
                                        Err(wrong_type_err)
                                    } else if t_ep.shut_rd {
                                        Err(Errno::EPIPE)
                                    } else if discard_zero_stream {
                                        discarded_rights = control.rights;
                                        Ok(0)
                                    } else {
                                        enqueue_into_target(
                                            t_ep,
                                            sender_type,
                                            sender_sndbuf,
                                            sender_sndbuf_locked,
                                            sender_passcred,
                                            sender_addr,
                                            data,
                                            control,
                                            effective_creds,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        match send_result {
            Ok(n) => {
                if discard_zero_stream {
                    for fd in discarded_rights {
                        if fd.unix_endpoint.is_none() {
                            deferred.push_release_fd(fd);
                        }
                    }
                } else {
                    if had_rights {
                        self.bump_gc_graph_gen();
                    }
                    deferred.push_wake(target_id.wait_token(), Readiness::IN);
                }
                Ok(n)
            }
            Err(e) => {
                self.rollback_inflight_increments(&incremented_rights, deferred);
                Err(e)
            }
        }
    }

    fn rollback_inflight_increments(&self, ids: &[EndpointId], deferred: &mut DeferredActions) {
        for &id in ids {
            if let Some(item) = self.dec_inflight_and_maybe_extract(id) {
                self.finish_teardown_cascade(item, deferred);
            }
        }
    }

    /// Convenience wrapper over [`Self::recvmsg`] using default control limits.
    pub fn recv(
        &self,
        ep_id: EndpointId,
        out: &mut [u8],
        flags: MsgFlags,
        deferred: &mut DeferredActions,
    ) -> Result<RecvOutput, Errno> {
        self.recvmsg(ep_id, out, flags, RecvControlLimit::default(), deferred)
    }

    /// Receive data and ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) from a Unix socket.
    ///
    /// Supports `MSG_PEEK`, `MSG_TRUNC`, `MSG_DONTWAIT`, `MSG_EOR` (`SOCK_SEQPACKET`),
    /// and `MSG_CTRUNC` (truncating excess `SCM_RIGHTS` and releasing them outside locks).
    pub fn recvmsg(
        &self,
        ep_id: EndpointId,
        out: &mut [u8],
        flags: MsgFlags,
        limit: RecvControlLimit,
        deferred: &mut DeferredActions,
    ) -> Result<RecvOutput, Errno> {
        self.recvmsg_taking_rights(ep_id, out, flags, limit, deferred, |_, _| true)
    }

    /// Receive data and ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) from a Unix socket,
    /// calling `take_right(right, peek)` for each right about to be returned, while
    /// `gc_lock.read()` is still held.
    ///
    /// The callback takes the receiver's reference: for `MSG_PEEK` it pins the description,
    /// for a real receive it moves the in-flight reference to an external pin. Doing both
    /// under the lock means a collection never runs between the queue being read and the
    /// reference being taken, so it never sees a right that is in no queue and not yet held.
    ///
    /// For `MSG_PEEK` it runs with the receiver's `Slot` lock held, so no other receive can
    /// take the message and drop the right first: it must not block or take a kernel lock.
    /// For a real receive no `Slot` lock is held.
    ///
    /// A right for which the callback returns `false` is left out of `output.rights` and sets
    /// `MsgFlags::CTRUNC`; a received one is then released as a truncated right is.
    pub fn recvmsg_taking_rights<P>(
        &self,
        ep_id: EndpointId,
        out: &mut [u8],
        flags: MsgFlags,
        limit: RecvControlLimit,
        deferred: &mut DeferredActions,
        mut take_right: P,
    ) -> Result<RecvOutput, Errno>
    where
        P: FnMut(crate::abi::FdHandle, bool) -> bool,
    {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(ep_id.index)?;
        let peek = flags.contains(MsgFlags::PEEK);

        let mut transferred_unix: Vec<EndpointId> = Vec::new();
        let mut peeked_unix: Vec<EndpointId> = Vec::new();
        let mut dropped_unix: Vec<EndpointId> = Vec::new();
        let mut removed_rights = false;
        let mut wake_peer: Option<EndpointId> = None;
        let mut lookup_peer_addr: Option<EndpointId> = None;

        let mut output: RecvOutput = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(ep_id)?;

            if ep.is_listening() {
                return Err(Errno::EINVAL);
            }

            if ep.recv_queue.is_empty() {
                if ep.shut_rd {
                    return Ok(RecvOutput::default());
                }
                if ep.sock_type.is_connection_oriented() {
                    if ep.peer_reset {
                        if !peek {
                            ep.peer_reset = false;
                            if ep.options.last_error == net_errno::ECONNRESET.0 {
                                ep.options.last_error = 0;
                            }
                        }
                        return Err(net_errno::ECONNRESET);
                    }
                    if ep.peer_closed || ep.peer_shut_wr {
                        return Ok(RecvOutput::default());
                    }
                    if matches!(ep.state, UnixConnState::Unconnected) {
                        return Err(net_errno::ENOTCONN);
                    }
                }
                return Err(Errno::EAGAIN);
            }

            if ep.sock_type.preserves_boundaries() {
                let mut out_flags = MsgFlags::empty();
                let mut rights = Vec::new();
                let (orig_len, copy_len, src_addr, msg_creds) = if peek {
                    let front = ep.recv_queue.front().expect("checked non-empty");
                    let orig = front.unread_len();
                    let copy = out.len().min(orig);
                    out[..copy].copy_from_slice(&front.unread_slice()[..copy]);
                    if front.rights.len() > limit.max_rights {
                        out_flags |= MsgFlags::CTRUNC;
                    }
                    for &fd in front.rights.iter().take(limit.max_rights) {
                        if take_right(fd, true) {
                            rights.push(fd);
                        } else {
                            out_flags |= MsgFlags::CTRUNC;
                        }
                    }
                    (orig, copy, front.sender_addr.clone(), front.creds)
                } else {
                    let mut msg = ep.recv_queue.pop_front().expect("checked non-empty");
                    let orig = msg.unread_len();
                    let copy = out.len().min(orig);
                    out[..copy].copy_from_slice(&msg.unread_slice()[..copy]);
                    ep.recv_bytes -= orig;

                    if !msg.rights.is_empty() {
                        removed_rights = true;
                    }
                    if msg.rights.len() > limit.max_rights {
                        out_flags |= MsgFlags::CTRUNC;
                    }
                    for (i, fd) in msg.rights.drain(..).enumerate() {
                        if i < limit.max_rights {
                            rights.push(fd);
                        } else if let Some(u) = fd.unix_endpoint {
                            dropped_unix.push(u);
                        } else {
                            deferred.push_release_fd(fd);
                        }
                    }
                    let sa = core::mem::take(&mut msg.sender_addr);
                    let creds = msg.creds;
                    ep.recycle_buf(msg.data);
                    if ep.sock_type.is_connection_oriented() {
                        wake_peer = ep.connected_peer();
                    }
                    (orig, copy, sa, creds)
                };

                if copy_len < orig_len {
                    out_flags |= MsgFlags::TRUNC;
                } else if ep.sock_type == UnixSockType::SeqPacket {
                    out_flags |= MsgFlags::EOR;
                }

                let creds = if ep.options.passcred {
                    Some(msg_creds.unwrap_or_else(PeerCredentials::nobody))
                } else {
                    None
                };
                let bytes = if flags.contains(MsgFlags::TRUNC) {
                    orig_len
                } else {
                    copy_len
                };

                RecvOutput {
                    bytes,
                    flags: out_flags,
                    src_addr,
                    rights,
                    creds,
                }
            } else {
                // SOCK_STREAM: coalesce chunks without crossing SCM_RIGHTS or credential boundaries.
                let mut out_flags = MsgFlags::empty();
                let mut total_copied = 0usize;
                let mut rights = Vec::new();
                let mut first_creds: Option<PeerCredentials> = None;
                let mut src_addr = UnixAddr::Unbound;
                let mut saw_first = false;
                let passcred = ep.options.passcred;

                if peek {
                    for msg in &ep.recv_queue {
                        if saw_first
                            && (!msg.rights.is_empty() || (passcred && msg.creds != first_creds))
                        {
                            break;
                        }
                        let mut had_rights = false;
                        if !saw_first {
                            saw_first = true;
                            first_creds = msg.creds;
                            src_addr = msg.sender_addr.clone();
                            if !msg.rights.is_empty() {
                                had_rights = true;
                                if msg.rights.len() > limit.max_rights {
                                    out_flags |= MsgFlags::CTRUNC;
                                }
                                for &fd in msg.rights.iter().take(limit.max_rights) {
                                    if take_right(fd, true) {
                                        rights.push(fd);
                                    } else {
                                        out_flags |= MsgFlags::CTRUNC;
                                    }
                                }
                            }
                        }
                        let avail = msg.unread_len();
                        let take = (out.len() - total_copied).min(avail);
                        out[total_copied..total_copied + take]
                            .copy_from_slice(&msg.unread_slice()[..take]);
                        total_copied += take;
                        if had_rights || avail == 0 || total_copied == out.len() {
                            break;
                        }
                    }
                } else {
                    while let Some(front) = ep.recv_queue.front_mut() {
                        if saw_first
                            && (!front.rights.is_empty()
                                || (passcred && front.creds != first_creds))
                        {
                            break;
                        }
                        let mut had_rights = false;
                        if !saw_first {
                            saw_first = true;
                            first_creds = front.creds;
                            src_addr = front.sender_addr.clone();
                            if !front.rights.is_empty() {
                                had_rights = true;
                                removed_rights = true;
                                if front.rights.len() > limit.max_rights {
                                    out_flags |= MsgFlags::CTRUNC;
                                }
                                for (i, fd) in front.rights.drain(..).enumerate() {
                                    if i < limit.max_rights {
                                        rights.push(fd);
                                    } else if let Some(u) = fd.unix_endpoint {
                                        dropped_unix.push(u);
                                    } else {
                                        deferred.push_release_fd(fd);
                                    }
                                }
                            }
                        }

                        let avail = front.unread_len();
                        let take = (out.len() - total_copied).min(avail);
                        out[total_copied..total_copied + take]
                            .copy_from_slice(&front.unread_slice()[..take]);
                        front.offset += take;
                        total_copied += take;
                        ep.recv_bytes -= take;

                        let exhausted = front.unread_len() == 0;
                        if exhausted {
                            let popped = ep.recv_queue.pop_front().expect("front existed");
                            ep.recycle_buf(popped.data);
                        }
                        if had_rights || total_copied == out.len() {
                            break;
                        }
                    }

                    if total_copied > 0 || !rights.is_empty() {
                        wake_peer = ep.connected_peer();
                    }
                }

                if src_addr.is_unbound() && (total_copied > 0 || !rights.is_empty()) {
                    lookup_peer_addr = ep.connected_peer();
                }

                let creds = if passcred {
                    Some(first_creds.unwrap_or_else(PeerCredentials::nobody))
                } else {
                    None
                };

                RecvOutput {
                    bytes: total_copied,
                    flags: out_flags,
                    src_addr,
                    rights,
                    creds,
                }
            }
        };

        if peek {
            peeked_unix.extend(output.rights.iter().filter_map(|fd| fd.unix_endpoint));
        } else if !output.rights.is_empty() {
            // Take the receiver's reference to each received right under `gc_lock.read()`,
            // with no `Slot` lock held. The message is gone, so a refused right is dropped
            // as a truncated one is.
            let mut taken = Vec::with_capacity(output.rights.len());
            for fd in output.rights.drain(..) {
                if take_right(fd, false) {
                    if let Some(u) = fd.unix_endpoint {
                        transferred_unix.push(u);
                    }
                    taken.push(fd);
                } else {
                    output.flags |= MsgFlags::CTRUNC;
                    match fd.unix_endpoint {
                        Some(u) => dropped_unix.push(u),
                        None => deferred.push_release_fd(fd),
                    }
                }
            }
            output.rights = taken;
        }
        if !peek && removed_rights {
            // An edge left a queue: any rescue stamp that depended on it is stale. The
            // references were taken above, still under the lock, so no collection can have
            // stamped with this generation while a received right was in neither state.
            self.bump_gc_graph_gen();
        }

        if let Some(peer_id) = lookup_peer_addr
            && let Ok(p_arc) = self.slot_arc(peer_id.index)
        {
            let p_guard = p_arc.lock().expect("peer slot lock poisoned");
            if let Ok(peer_ep) = p_guard.live_ref(peer_id)
                && !peer_ep.local_addr.is_unbound()
            {
                output.src_addr = peer_ep.local_addr.clone();
            }
        }

        // Apply refcount transfers outside `ep`'s slot lock (still under `gc_lock.read()`).
        for u in transferred_unix {
            if let Ok(r_arc) = self.slot_arc(u.index) {
                let mut g = r_arc.lock().expect("right slot lock poisoned");
                if g.generation == u.generation
                    && let Some(ep) = &mut g.endpoint
                {
                    ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
                    ep.refs.fd_refs = ep.refs.fd_refs.saturating_add(1);
                }
            }
        }
        for u in peeked_unix {
            if let Ok(r_arc) = self.slot_arc(u.index) {
                let mut g = r_arc.lock().expect("right slot lock poisoned");
                if g.generation == u.generation
                    && let Some(ep) = &mut g.endpoint
                {
                    ep.refs.fd_refs = ep.refs.fd_refs.saturating_add(1);
                }
            }
        }
        for u in dropped_unix {
            if let Some(item) = self.dec_inflight_and_maybe_extract(u) {
                self.finish_teardown_cascade(item, deferred);
            }
        }

        if let Some(peer_id) = wake_peer {
            deferred.push_wake(peer_id.wait_token(), Readiness::OUT);
        }

        Ok(output)
    }

    /// Shut down read, write, or both directions on a Unix socket (`SHUT_RD` / `SHUT_WR` / `SHUT_RDWR`).
    pub fn shutdown(
        &self,
        id: EndpointId,
        how: ShutdownHow,
        deferred: &mut DeferredActions,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let ep_arc = self.slot_arc(id.index)?;

        let peer_opt = {
            let guard = ep_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(id)?;
            if ep.sock_type.is_connection_oriented() {
                ep.connected_peer()
            } else {
                None
            }
        };

        if let Some(peer_id) = peer_opt
            && let Ok(peer_arc) = self.slot_arc(peer_id.index)
        {
            let mut pair = Self::lock_pair(id.index, &ep_arc, peer_id.index, &peer_arc);
            match pair.get_both() {
                (same_slot, None) => {
                    let ep = same_slot.live_mut(id)?;
                    apply_local_shutdown(ep, id, how, deferred);
                }
                (ep_slot, Some(peer_slot)) => {
                    let ep = ep_slot.live_mut(id)?;
                    apply_local_shutdown(ep, id, how, deferred);
                    let local_both_shut = ep.shut_rd && ep.shut_wr;
                    if peer_slot.generation == peer_id.generation
                        && let Some(peer_ep) = &mut peer_slot.endpoint
                        && peer_ep.connected_peer() == Some(id)
                    {
                        let peer_conn = peer_ep.sock_type.is_connection_oriented();
                        let mut wake = Readiness::EMPTY;
                        if how.shuts_write() {
                            peer_ep.peer_shut_wr = true;
                            wake |= Readiness::IN | Readiness::RDHUP;
                            if peer_ep.shut_wr || (peer_conn && local_both_shut) {
                                wake |= Readiness::HUP;
                            }
                        }
                        if how.shuts_read() {
                            wake |= Readiness::OUT;
                            if peer_conn && local_both_shut {
                                wake |= Readiness::HUP;
                            }
                        }
                        if !wake.is_empty() {
                            deferred.push_wake(peer_id.wait_token(), wake);
                        }
                    }
                }
            }
            return Ok(());
        }

        let mut guard = ep_arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        apply_local_shutdown(ep, id, how, deferred);
        Ok(())
    }

    /// Return the local bound address of a Unix socket (`getsockname(2)`).
    pub fn getsockname(&self, id: EndpointId) -> Result<UnixAddr, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let guard = arc.lock().expect("slot lock poisoned");
        Ok(guard.live_ref(id)?.local_addr.clone())
    }

    /// Return the connected peer's bound address (`getpeername(2)`).
    pub fn getpeername(&self, id: EndpointId) -> Result<UnixAddr, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let peer_id = {
            let guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(id)?;
            ep.connected_peer().ok_or(net_errno::ENOTCONN)?
        };
        let peer_arc = self
            .slot_arc(peer_id.index)
            .map_err(|_| net_errno::ENOTCONN)?;
        let peer_guard = peer_arc.lock().expect("peer slot lock poisoned");
        let peer_ep = peer_guard
            .live_ref(peer_id)
            .map_err(|_| net_errno::ENOTCONN)?;
        Ok(peer_ep.local_addr.clone())
    }

    /// Dispatch `getsockopt(level, optname)` via the generated `src/sockopt/` table.
    pub fn getsockopt(
        &self,
        id: EndpointId,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        let had_reset_err = ep.options.last_error == net_errno::ECONNRESET.0;
        let res = sockopt::getsockopt(ep, level, optname, out);
        if had_reset_err && ep.options.last_error == 0 {
            ep.peer_reset = false;
        }
        res
    }

    /// Dispatch `setsockopt(level, optname)` via the generated `src/sockopt/` table.
    pub fn setsockopt(
        &self,
        id: EndpointId,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        sockopt::setsockopt(ep, level, optname, val)
    }

    /// Query current Linux `POLL*` readiness mask for a Unix socket.
    pub fn poll_readiness(&self, id: EndpointId) -> Result<Readiness, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;

        let peer_opt = {
            let guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(id)?;
            match &ep.state {
                UnixConnState::Listening { accept_queue, .. } => {
                    let mut mask = Readiness::EMPTY;
                    if !accept_queue.is_empty() {
                        mask |= Readiness::IN;
                    }
                    if ep.options.last_error != 0 {
                        mask |= Readiness::ERR;
                    }
                    return Ok(mask);
                }
                UnixConnState::Unconnected => {
                    let mut mask = Readiness::EMPTY;
                    if !ep.recv_queue.is_empty() {
                        mask |= Readiness::IN;
                    }
                    if ep.shut_rd {
                        mask |= Readiness::IN | Readiness::RDHUP;
                    }
                    if !ep.shut_wr {
                        mask |= Readiness::OUT;
                    }
                    if ep.sock_type.is_connection_oriented() || (ep.shut_rd && ep.shut_wr) {
                        mask |= Readiness::HUP;
                    }
                    if ep.options.last_error != 0 {
                        mask |= Readiness::ERR;
                    }
                    return Ok(mask);
                }
                UnixConnState::Connected { peer } => Some(*peer),
            }
        };

        let peer_id = peer_opt.expect("connected branch");
        let peer_arc = self.slot_arc(peer_id.index).ok();

        if let Some(p_arc) = peer_arc {
            let mut pair = Self::lock_pair(id.index, &arc, peer_id.index, &p_arc);
            match pair.get_both() {
                (same_slot, None) => {
                    let ep = same_slot.live_ref(id)?;
                    Ok(compute_connected_readiness(ep, Some(ep)))
                }
                (ep_slot, Some(peer_slot)) => {
                    let ep = ep_slot.live_ref(id)?;
                    let peer_ep = peer_slot.live_ref(peer_id).ok();
                    Ok(compute_connected_readiness(ep, peer_ep))
                }
            }
        } else {
            let guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(id)?;
            Ok(compute_connected_readiness(ep, None))
        }
    }

    /// Return unread bytes queued on a Unix socket (`FIONREAD`/`SIOCINQ`).
    ///
    /// Matches Linux `unix_stream_ioctl` / `unix_dgram_ioctl`:
    /// - Listening sockets return `EINVAL`.
    /// - `SOCK_STREAM` returns total queued bytes.
    /// - `SOCK_DGRAM` / `SOCK_SEQPACKET` returns the byte length of the next queued message.
    pub fn unread_bytes(&self, id: EndpointId) -> Result<usize, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_ref(id)?;
        if ep.is_listening() {
            return Err(Errno::EINVAL);
        }
        if ep.sock_type.preserves_boundaries() {
            Ok(ep.recv_queue.front().map_or(0, UnixMessage::unread_len))
        } else {
            Ok(ep.recv_bytes)
        }
    }

    /// Return queued unsent bytes for a Unix socket (`TIOCOUTQ`/`SIOCOUTQ`).
    ///
    /// For connected sockets whose peer is still live, returns the peer's queued
    /// receive bytes; otherwise returns `0`. Listening sockets return `EINVAL`.
    pub fn outq_bytes(&self, id: EndpointId) -> Result<usize, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let peer_id = {
            let guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(id)?;
            if ep.is_listening() {
                return Err(Errno::EINVAL);
            }
            ep.connected_peer()
        };
        let Some(peer_id) = peer_id else {
            return Ok(0);
        };
        let Ok(peer_arc) = self.slot_arc(peer_id.index) else {
            return Ok(0);
        };
        let peer_guard = peer_arc.lock().expect("peer slot lock poisoned");
        match peer_guard.live_ref(peer_id) {
            Ok(peer_ep) => Ok(peer_ep.recv_bytes),
            Err(_) => Ok(0),
        }
    }

    /// Collect `/proc/net/unix` snapshot entries for all currently live Unix sockets.
    pub fn collect_proc_entries(&self) -> Vec<UnixProcEntry> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let slot_arcs = self.slots.read().expect("slots poisoned").clone();
        let mut out = Vec::new();
        for (idx, slot_arc) in slot_arcs.iter().enumerate() {
            let guard = slot_arc.lock().expect("slot lock poisoned");
            let Some(ep) = &guard.endpoint else {
                continue;
            };
            let id = EndpointId::new(idx as u32, guard.generation);
            let (flags, state) = match &ep.state {
                UnixConnState::Listening { .. } => (0x0001_0000u32, 1u8),
                UnixConnState::Connected { .. } => (0u32, 3u8),
                UnixConnState::Unconnected => (0u32, 1u8),
            };
            let inode = match ep.file_desc {
                Some((f_idx, f_gen)) => rvisor_kernel_table::Handle::<
                    rvisor_kernel_core::kind::FileDescription,
                >::from_raw_parts(f_idx, f_gen)
                .to_u64()
                .max(1),
                None => ((guard.generation as u64) << 32) | ((idx as u64) + 5000),
            };
            out.push(UnixProcEntry {
                id,
                ref_count: ep.refs.total().max(1) + 1,
                protocol: 0,
                flags,
                sock_type: ep.sock_type.to_raw() as u16,
                state,
                inode,
                local_addr: ep.local_addr.clone(),
            });
        }
        out
    }

    /// Format `/proc/net/unix` for all live Unix sockets in this table.
    pub fn proc_net_unix(&self) -> String {
        crate::procfs::format_proc_net_unix(&self.collect_proc_entries())
    }
}

fn apply_local_shutdown(
    ep: &mut UnixEndpoint,
    id: EndpointId,
    how: ShutdownHow,
    deferred: &mut DeferredActions,
) {
    let mut wake = Readiness::EMPTY;
    if how.shuts_read() {
        ep.shut_rd = true;
        wake |= Readiness::IN | Readiness::RDHUP;
    }
    if how.shuts_write() {
        ep.shut_wr = true;
        wake |= Readiness::OUT;
    }
    if ep.shut_rd && ep.shut_wr {
        wake |= Readiness::HUP;
    }
    deferred.push_wake(id.wait_token(), wake);
}

fn compute_connected_readiness(ep: &UnixEndpoint, peer: Option<&UnixEndpoint>) -> Readiness {
    let mut mask = Readiness::EMPTY;
    if !ep.recv_queue.is_empty() {
        mask |= Readiness::IN;
    }
    if ep.shut_rd || ep.peer_shut_wr || ep.peer_closed {
        mask |= Readiness::IN | Readiness::RDHUP;
    }
    if ep.peer_reset || ep.options.last_error != 0 {
        mask |= Readiness::ERR | Readiness::IN;
    }
    let peer_both_shut = ep.peer_shut_wr && peer.is_some_and(|p| p.shut_rd);
    if (ep.shut_rd && ep.shut_wr)
        || (ep.sock_type.is_connection_oriented() && (ep.peer_closed || peer_both_shut))
        || (ep.shut_wr && ep.peer_shut_wr)
    {
        mask |= Readiness::HUP;
    }

    if !ep.shut_wr || ep.sock_type != UnixSockType::Stream {
        let writable = match peer {
            Some(p) => {
                if p.shut_rd {
                    true
                } else if ep.sock_type == UnixSockType::Stream {
                    let limit = if ep.options.sndbuf_locked {
                        ep.options.sndbuf as usize
                    } else {
                        p.recv_buf_limit()
                    };
                    p.recv_bytes < limit
                } else {
                    let limit = p.recv_buf_limit().max(ep.options.sndbuf as usize);
                    p.recv_queue.len() < UNIX_MAX_DGRAM_QLEN && p.recv_bytes < limit
                }
            }
            None => true, // Peer dead: Linux reports POLLOUT (+ POLLHUP/POLLERR) so write fails with EPIPE.
        };
        if writable {
            mask |= Readiness::OUT;
        }
    }
    mask
}

#[allow(clippy::too_many_arguments)]
fn enqueue_into_target(
    target: &mut UnixEndpoint,
    sock_type: UnixSockType,
    sender_sndbuf: usize,
    sender_sndbuf_locked: bool,
    sender_passcred: bool,
    sender_addr: UnixAddr,
    data: &[u8],
    control: SendControl,
    caller_creds: PeerCredentials,
) -> Result<usize, Errno> {
    let attach_creds = if sender_passcred || target.options.passcred || control.creds.is_some() {
        Some(control.creds.unwrap_or(caller_creds))
    } else {
        None
    };

    if sock_type == UnixSockType::Stream {
        if data.is_empty() && control.rights.is_empty() && control.creds.is_none() {
            return Ok(0);
        }
        // Linux `unix_stream_sendmsg` enforces the sender's `SO_SNDBUF` when set;
        // if the sender left `SO_SNDBUF` at default, fall back to the receiver's `SO_RCVBUF`.
        let limit = if sender_sndbuf_locked {
            sender_sndbuf
        } else {
            target.recv_buf_limit()
        };
        let avail = limit.saturating_sub(target.recv_bytes);
        if (!data.is_empty() && avail == 0)
            || (data.is_empty() && target.recv_queue.len() >= UNIX_MAX_DGRAM_QLEN)
        {
            return Err(Errno::EAGAIN);
        }
        let to_write = data.len().min(avail);

        // Fast path: coalesce consecutive plain stream chunks to minimize allocations.
        if control.rights.is_empty()
            && to_write > 0
            && let Some(back) = target.recv_queue.back_mut()
            && back.rights.is_empty()
            && back.creds == attach_creds
            && back.data.len() + to_write <= STREAM_COALESCE_MAX
        {
            if back.sender_addr.is_unbound() && !sender_addr.is_unbound() {
                back.sender_addr = sender_addr;
            }
            back.data.extend_from_slice(&data[..to_write]);
            target.recv_bytes += to_write;
            return Ok(to_write);
        }

        let mut buf = target.take_reusable_buf(to_write);
        buf.extend_from_slice(&data[..to_write]);
        target.recv_queue.push_back(UnixMessage {
            data: buf,
            offset: 0,
            rights: control.rights,
            creds: attach_creds,
            sender_addr,
        });
        target.recv_bytes += to_write;
        Ok(to_write)
    } else {
        // SOCK_DGRAM or SOCK_SEQPACKET: atomic message-boundary delivery.
        // Linux checks datagram size against the sender's `SO_SNDBUF` and allows
        // queueing up to `max(target.rcvbuf, sender.sndbuf)` so increasing `SO_SNDBUF`
        // on the sender unblocks writes and permits large datagrams.
        if data.len() > sender_sndbuf {
            return Err(net_errno::EMSGSIZE);
        }
        let limit = target.recv_buf_limit().max(sender_sndbuf);
        if matches!(sock_type, UnixSockType::Dgram | UnixSockType::SeqPacket)
            && target.recv_queue.len() >= UNIX_MAX_DGRAM_QLEN
        {
            return Err(Errno::EAGAIN);
        }
        if !target.recv_queue.is_empty() && target.recv_bytes.saturating_add(data.len()) > limit {
            return Err(Errno::EAGAIN);
        }
        let mut buf = target.take_reusable_buf(data.len());
        buf.extend_from_slice(data);
        target.recv_queue.push_back(UnixMessage {
            data: buf,
            offset: 0,
            rights: control.rights,
            creds: attach_creds,
            sender_addr,
        });
        target.recv_bytes += data.len();
        Ok(data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::FdHandle;

    #[test]
    fn a_peek_takes_its_right_under_the_receivers_slot_lock_and_a_refused_one_stays_queued() {
        let table = UnixTable::new();
        let mut deferred = DeferredActions::new();
        let creds = PeerCredentials::new(1, 0, 0);
        let limit = RecvControlLimit { max_rights: 1 };
        let right = FdHandle::foreign(7, 3);

        for sock_type in [UnixSockType::Dgram, UnixSockType::Stream] {
            let (a, b) = table.socketpair(sock_type, creds).unwrap();
            let control = SendControl {
                rights: vec![right],
                creds: None,
            };
            table
                .sendmsg(
                    a,
                    b"pk",
                    None,
                    control,
                    MsgFlags::EMPTY,
                    creds,
                    &mut deferred,
                )
                .unwrap();
            let slot = table.slot_arc(b.index).unwrap();
            let mut buf = [0u8; 4];

            let refused = table
                .recvmsg_taking_rights(b, &mut buf, MsgFlags::PEEK, limit, &mut deferred, |_, _| {
                    false
                })
                .unwrap();
            assert!(refused.rights.is_empty(), "{sock_type:?}");
            assert!(refused.flags.contains(MsgFlags::CTRUNC), "{sock_type:?}");
            assert!(deferred.released_fds.is_empty(), "{sock_type:?}");

            for (flags, slot_locked) in [(MsgFlags::PEEK, true), (MsgFlags::EMPTY, false)] {
                let out = table
                    .recvmsg_taking_rights(b, &mut buf, flags, limit, &mut deferred, |_, peek| {
                        assert_eq!(peek, slot_locked);
                        assert_eq!(slot.try_lock().is_err(), slot_locked, "{sock_type:?}");
                        true
                    })
                    .unwrap();
                assert_eq!(out.rights, vec![right], "{sock_type:?}");
                assert!(!out.flags.contains(MsgFlags::CTRUNC), "{sock_type:?}");
            }
            table.close(a, &mut deferred).unwrap();
            table.close(b, &mut deferred).unwrap();
        }
        assert_eq!(table.live_count(), 0);
    }

    #[test]
    fn seqpacket_zero_byte_messages_capped_by_unix_max_dgram_qlen() {
        let table = UnixTable::new();
        let mut deferred = DeferredActions::new();
        let creds = PeerCredentials::new(1, 0, 0);
        let (a, b) = table.socketpair(UnixSockType::SeqPacket, creds).unwrap();

        for i in 0..UNIX_MAX_DGRAM_QLEN {
            let n = table
                .sendmsg(
                    a,
                    &[],
                    None,
                    SendControl::default(),
                    MsgFlags::EMPTY,
                    creds,
                    &mut deferred,
                )
                .unwrap_or_else(|e| panic!("zero-byte seqpacket send #{i} failed: {e:?}"));
            assert_eq!(n, 0);
        }

        // The (UNIX_MAX_DGRAM_QLEN + 1)-th zero-byte message must fail with EAGAIN.
        let err = table
            .sendmsg(
                a,
                &[],
                None,
                SendControl::default(),
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap_err();
        assert_eq!(err, Errno::EAGAIN);
        assert!(
            !table.poll_readiness(a).unwrap().contains(Readiness::OUT),
            "full seqpacket peer queue must clear POLLOUT"
        );

        table.close(a, &mut deferred).unwrap();
        table.close(b, &mut deferred).unwrap();
        assert_eq!(table.live_count(), 0);
    }
}
