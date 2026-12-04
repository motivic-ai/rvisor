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
mod io;
mod lifecycle;
pub mod snapshot;
#[cfg(test)]
mod tests;
pub mod types;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    DeferredActions, EndpointId, MsgFlags, PeerCredentials, Readiness, SCM_MAX_FD, SandboxEpoch,
    ShutdownHow,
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
            ep.connected_peer().ok_or(Errno::ENOTCONN)?
        };
        let peer_arc = self.slot_arc(peer_id.index).map_err(|_| Errno::ENOTCONN)?;
        let peer_guard = peer_arc.lock().expect("peer slot lock poisoned");
        let peer_ep = peer_guard.live_ref(peer_id).map_err(|_| Errno::ENOTCONN)?;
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
        let had_reset_err = ep.options.last_error == Errno::ECONNRESET.0;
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
