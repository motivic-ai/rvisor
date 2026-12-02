//! In-flight `SCM_RIGHTS` mark-and-sweep cycle collector for Unix domain sockets.
//!
//! Algorithm:
//! 1. Acquire exclusive `gc_lock` so the socket table graph is quiescent.
//! 2. Identify candidate endpoints where `fd_refs == 0 && blocker_pins == 0 && inflight_refs > 0`.
//!    Any endpoint with `fd_refs > 0` OR `blocker_pins > 0` (including a socket pinned ONLY by a
//!    task blocked in `recvmsg` with zero FD-table entries — Hazard O:D11.4!) is an external root
//!    and is NEVER a candidate.
//! 3. Subtract all candidate-to-candidate in-flight edges (both `SCM_RIGHTS` in `recv_queue` and
//!    unaccepted sockets in `accept_queue`). Any candidate with remaining count > 0 is reachable
//!    from an external root.
//! 4. Iteratively BFS/DFS rescue every candidate reachable from those externally-referenced
//!    candidates (O(1) call stack — zero recursion!).
//! 5. Sweep all unrescued candidates: mark their slots dead (bumping generation odd -> even),
//!    unbind namespaces, notify any surviving connected peers, decrement `inflight_refs` on any
//!    surviving Unix sockets referenced by swept messages, and queue all wakes and foreign FD
//!    releases into [`DeferredActions`] so nothing runs under locks.

use core::sync::atomic::Ordering;
use std::collections::{HashMap, VecDeque};

use crate::abi::{DeferredActions, EndpointId, Readiness};
use crate::unix::types::{UnixAddr, UnixConnState, UnixEndpoint};
use crate::unix::{ExtractedTeardown, UnixTable};

/// Cumulative counters across all Unix socket cycle-collection runs.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UnixGcCounters {
    /// Total number of full cycle-collection scans executed.
    pub collections_run: u64,
    /// Total number of unreachable endpoints collected across all collections
    /// (native path: endpoints detached; VFS path: endpoints judged garbage whose
    /// rights-bearing queues were emptied onto the hitlist).
    pub endpoints_collected: u64,
    /// Drains of released in-flight references that reached their bound on follow-up
    /// collections and left candidates for a later trigger or an explicit collection.
    pub drain_pass_limit_hits: u64,
}

/// Metrics reported by a [`UnixTable::collect_garbage`] or
/// [`UnixTable::collect_garbage_vfs`] cycle.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GcStats {
    /// Total live endpoints scanned.
    pub scanned: usize,
    /// Endpoints with `fd_refs == 0 && blocker_pins == 0 && inflight_refs > 0`
    /// (native path) or VFS descriptions with `is_gc_candidate()` (VFS seam path).
    pub candidates: usize,
    /// Candidates rescued because they were reached from outside the candidate set.
    pub rescued: usize,
    /// Endpoints reclaimed by this pass:
    /// - native path: endpoints detached (including unaccepted embryos owned by swept listeners);
    /// - VFS path: endpoints judged garbage whose rights-bearing messages were moved to the hitlist.
    pub collected: usize,
    /// Queued messages dropped during sweep (VFS path: rights-bearing messages moved to the hitlist).
    pub dropped_messages: usize,
    /// File descriptions queued in `deferred.released_fds` for out-of-lock `remove_inflight`
    /// (VFS path: every in-flight right extracted onto the hitlist).
    pub released_foreign_fds: usize,
}

impl UnixTable {
    /// Run a full mark-and-sweep garbage collection cycle over in-flight Unix endpoints
    /// using the table's native reference counts (`FdHandle::unix`, `UnixRefCounts`).
    ///
    /// Returns [`GcStats`] and appends all peer wake notifications and foreign FD
    /// releases to `deferred` (never invoking callbacks while holding any table lock).
    pub fn collect_garbage(&self, deferred: &mut DeferredActions) -> GcStats {
        let _gc_guard = self.gc_lock.write().expect("gc_lock poisoned");
        self.gc_runs.fetch_add(1, Ordering::Relaxed);

        // Snapshot the current slot Arcs once while holding exclusive gc_lock.
        let slot_arcs = {
            let slots = self.slots.read().expect("slots lock poisoned");
            slots.clone()
        };
        let n = slot_arcs.len();
        if n == 0 {
            return GcStats::default();
        }

        // Phase 1: Scan all slots and identify GC candidates.
        // External roots (`fd_refs > 0 || blocker_pins > 0`) are excluded here,
        // guaranteeing Hazard O:D11.4 (a socket pinned only by a blocked recvmsg survives!).
        let mut stats = GcStats::default();
        let mut is_candidate = vec![false; n];
        let mut live_gen = vec![0u32; n];
        let mut remaining_inflight = vec![0u32; n];
        let mut candidates: Vec<usize> = Vec::new();

        for (idx, slot_arc) in slot_arcs.iter().enumerate() {
            let guard = slot_arc.lock().expect("slot lock poisoned");
            if let Some(ep) = &guard.endpoint {
                stats.scanned += 1;
                live_gen[idx] = guard.generation;
                if !ep.refs.is_externally_rooted() && ep.refs.inflight_refs > 0 {
                    is_candidate[idx] = true;
                    remaining_inflight[idx] = ep.refs.inflight_refs;
                    candidates.push(idx);
                }
            }
        }

        stats.candidates = candidates.len();
        if candidates.is_empty() {
            return stats;
        }

        // Phase 2: Subtract candidate-to-candidate in-flight edges.
        // Any candidate whose `remaining_inflight` stays > 0 is referenced from outside
        // the candidate set (a live FD, a blocked syscall pin, or a live listener).
        for &u in &candidates {
            let guard = slot_arcs[u].lock().expect("slot lock poisoned");
            let Some(ep) = &guard.endpoint else {
                continue;
            };
            for msg in &ep.recv_queue {
                for fd in &msg.rights {
                    if let Some(target) = fd.unix_endpoint {
                        let v = target.index as usize;
                        if v < n && is_candidate[v] && live_gen[v] == target.generation {
                            remaining_inflight[v] = remaining_inflight[v].saturating_sub(1);
                        }
                    }
                }
            }
            if let UnixConnState::Listening { accept_queue, .. } = &ep.state {
                for &child in accept_queue {
                    let v = child.index as usize;
                    if v < n && is_candidate[v] && live_gen[v] == child.generation {
                        remaining_inflight[v] = remaining_inflight[v].saturating_sub(1);
                    }
                }
            }
        }

        // Phase 3: Iterative mark (rescue) starting from candidates with external references.
        let mut rescued = vec![false; n];
        let mut worklist: Vec<usize> = Vec::new();
        for &u in &candidates {
            if remaining_inflight[u] > 0 {
                rescued[u] = true;
                worklist.push(u);
            }
        }

        while let Some(u) = worklist.pop() {
            let guard = slot_arcs[u].lock().expect("slot lock poisoned");
            let Some(ep) = &guard.endpoint else {
                continue;
            };
            for msg in &ep.recv_queue {
                for fd in &msg.rights {
                    if let Some(target) = fd.unix_endpoint {
                        let v = target.index as usize;
                        if v < n
                            && is_candidate[v]
                            && !rescued[v]
                            && live_gen[v] == target.generation
                        {
                            rescued[v] = true;
                            worklist.push(v);
                        }
                    }
                }
            }
            if let UnixConnState::Listening { accept_queue, .. } = &ep.state {
                for &child in accept_queue {
                    let v = child.index as usize;
                    if v < n && is_candidate[v] && !rescued[v] && live_gen[v] == child.generation {
                        rescued[v] = true;
                        worklist.push(v);
                    }
                }
            }
        }

        // Partition candidates into rescued vs garbage.
        let mut garbage_indices: Vec<usize> = Vec::new();
        for &u in &candidates {
            if rescued[u] {
                stats.rescued += 1;
            } else {
                garbage_indices.push(u);
            }
        }
        stats.collected = garbage_indices.len();
        if garbage_indices.is_empty() {
            return stats;
        }

        // Phase 4a: Detach all garbage endpoints atomically (bump generation odd -> even)
        // before processing peers and queued rights.
        let mut extracted: Vec<ExtractedTeardown> = Vec::with_capacity(garbage_indices.len());
        let mut recycled_slots: Vec<u32> = Vec::with_capacity(garbage_indices.len());

        for &idx in &garbage_indices {
            let mut guard = slot_arcs[idx].lock().expect("slot lock poisoned");
            let id = EndpointId::new(idx as u32, guard.generation);
            if let Some(ep) = guard.endpoint.take() {
                let retired = guard.advance_generation_to_free();
                if !retired {
                    recycled_slots.push(idx as u32);
                }
                let had_unread_data = ep.sock_type.is_connection_oriented() && ep.recv_bytes > 0;
                let peer = if ep.sock_type.is_connection_oriented() {
                    ep.connected_peer()
                } else {
                    None
                };
                let accept_queue = match ep.state {
                    UnixConnState::Listening { accept_queue, .. } => accept_queue,
                    _ => Default::default(),
                };
                stats.dropped_messages += ep.recv_queue.len();
                extracted.push(ExtractedTeardown {
                    id,
                    local_addr: ep.local_addr,
                    peer,
                    had_unread_data,
                    recv_queue: ep.recv_queue,
                    accept_queue,
                });
            }
        }

        // Return freed non-retired indices to free list.
        if !recycled_slots.is_empty() {
            let mut free = self.free_list.lock().expect("free_list lock poisoned");
            free.extend(recycled_slots);
        }

        // Phase 4b: Unbind namespaces, notify surviving peers, adjust inflight_refs on
        // surviving Unix endpoints, and queue foreign FDs for deferred release.
        for item in extracted {
            match item.local_addr {
                UnixAddr::Abstract(name) => {
                    let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                    if ns.get(&name) == Some(&item.id) {
                        ns.remove(&name);
                    }
                }
                UnixAddr::Pathname(path) => {
                    if let Some(hook) = &self.path_hook {
                        hook.unbind_path(&path, item.id);
                    } else {
                        let mut ns = self.path_ns.lock().expect("path_ns poisoned");
                        if ns.get(&path).map(|(id, _)| *id) == Some(item.id) {
                            ns.remove(&path);
                        }
                    }
                }
                UnixAddr::Unbound => {}
            }

            if let Some(peer_id) = item.peer {
                let p_idx = peer_id.index as usize;
                if p_idx < n {
                    let mut p_guard = slot_arcs[p_idx].lock().expect("peer slot lock poisoned");
                    if p_guard.generation == peer_id.generation
                        && let Some(peer_ep) = &mut p_guard.endpoint
                        && peer_ep.connected_peer() == Some(item.id)
                    {
                        peer_ep.peer_closed = true;
                        peer_ep.peer_shut_wr = true;
                        let mut wake = Readiness::IN | Readiness::HUP | Readiness::RDHUP;
                        if item.had_unread_data {
                            peer_ep.peer_reset = true;
                            wake |= Readiness::ERR;
                        }
                        deferred.push_wake(peer_id.wait_token(), wake);
                    }
                }
            }

            // Decrement `inflight_refs` on any surviving Unix socket that happened to be
            // referenced by a message or accept queue inside the swept garbage cycle.
            for msg in item.recv_queue {
                for fd in msg.rights {
                    if let Some(right_ep) = fd.unix_endpoint {
                        let r_idx = right_ep.index as usize;
                        if r_idx < n {
                            let mut r_guard =
                                slot_arcs[r_idx].lock().expect("right slot lock poisoned");
                            if r_guard.generation == right_ep.generation
                                && let Some(ep) = &mut r_guard.endpoint
                            {
                                ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
                            }
                        }
                    } else {
                        stats.released_foreign_fds += 1;
                        deferred.push_release_fd(fd);
                    }
                }
            }

            for child_id in item.accept_queue {
                let c_idx = child_id.index as usize;
                if c_idx < n {
                    let mut c_guard = slot_arcs[c_idx].lock().expect("child slot lock poisoned");
                    if c_guard.generation == child_id.generation
                        && let Some(ep) = &mut c_guard.endpoint
                    {
                        ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
                    }
                }
            }
        }

        if stats.collected > 0 {
            self.gc_collected
                .fetch_add(stats.collected as u64, Ordering::Relaxed);
        }

        stats
    }

    /// Run a full mark-and-sweep garbage collection cycle using `rvisor-kernel-fs`'s
    /// `FileDescription` pin word as the single source of truth for external roots and
    /// in-flight counts, breaking cycles by emptying rights-bearing queues into a hitlist
    /// (Linux `net/unix/garbage.c` semantics) without ever killing a `FileDescription` or
    /// detaching an endpoint out of band.
    ///
    /// - `pin_counts(index, generation)` returns `Some((external_pins, inflight_count, dead))`
    ///   for a live `FileDescription` (lock-free, invoked with `gc_lock.write()` held and
    ///   zero `Slot` locks held).
    /// - Rescued candidates are stamped with `(collection_id, graph_gen)` so the trigger
    ///   filter avoids repeating scans while the graph is unchanged.
    /// - Phase 4 steals every queued message carrying `SCM_RIGHTS` from each garbage
    ///   endpoint's `recv_queue` and from the `recv_queue` of every unaccepted connection
    ///   in its `accept_queue`, pushing all extracted rights onto `deferred.released_fds`
    ///   (the hitlist), maintaining `recv_bytes` and peer `OUT` wakes, and leaving plain
    ///   messages, endpoint state, bindings, peers, and descriptions untouched.
    /// - A description that held a transient `epoll` pin during Phase 1 is treated as a
    ///   root for this pass (nothing in its group changes) and its group is collected on a
    ///   later pass when that pin drops. A description that gains an `epoll` pin between
    ///   Phase 1 and Phase 4 still has its rights-bearing messages emptied onto the hitlist,
    ///   and its description reaches zero references by ordinary counting once the `epoll`
    ///   pin drops.
    ///
    /// The caller MUST execute `deferred` strictly after this method returns (with zero
    /// locks held) so `release_inflight_file_descs` drops the hitlist's in-flight counts
    /// and ordinary `finish_release` tears down every unreachable socket.
    pub fn collect_garbage_vfs<F>(&self, pin_counts: F, deferred: &mut DeferredActions) -> GcStats
    where
        F: Fn(u32, u32) -> Option<(u32, u32, bool)>,
    {
        let _gc_guard = self.gc_lock.write().expect("gc_lock poisoned");
        let collection_id = self.gc_runs.fetch_add(1, Ordering::AcqRel) + 1;
        let graph_gen = self.gc_graph_gen.load(Ordering::Acquire);

        let slot_arcs = {
            let slots = self.slots.read().expect("slots lock poisoned");
            slots.clone()
        };
        let n = slot_arcs.len();
        if n == 0 {
            return GcStats::default();
        }

        // Phase 1: Scan all live endpoints and identify VFS GC candidates
        // (`!dead && external_pins == 0 && inflight_count > 0`).
        // Unaccepted embryos in a listener's `accept_queue` have `file_desc == None`:
        // their lifetime is owned strictly by their parent listener's `accept_queue`.
        let mut stats = GcStats::default();
        let mut remaining_inflight = vec![0u32; n];
        let mut fh_to_cand: HashMap<(u32, u32), usize> = HashMap::new();
        let mut candidates: Vec<usize> = Vec::new();

        for (idx, slot_arc) in slot_arcs.iter().enumerate() {
            let maybe_fh = {
                let guard = slot_arc.lock().expect("slot lock poisoned");
                match &guard.endpoint {
                    Some(ep) => {
                        stats.scanned += 1;
                        ep.file_desc
                    }
                    None => continue,
                }
            };
            if let Some((fh_idx, fh_gen)) = maybe_fh
                && let Some((ext, inflight, dead)) = pin_counts(fh_idx, fh_gen)
                && !dead
                && ext == 0
                && inflight > 0
            {
                remaining_inflight[idx] = inflight;
                fh_to_cand.insert((fh_idx, fh_gen), idx);
                candidates.push(idx);
            }
        }

        stats.candidates = candidates.len();
        if candidates.is_empty() {
            return stats;
        }

        // Phase 2: Subtract candidate-to-candidate in-flight edges (from each candidate's
        // `recv_queue`, plus from the `recv_queue` of every unaccepted embryo sitting in a
        // listening candidate's `accept_queue`). Never holds more than one `Slot` lock.
        for &u in &candidates {
            let accept_children: Vec<EndpointId> = {
                let guard = slot_arcs[u].lock().expect("slot lock poisoned");
                let Some(ep) = &guard.endpoint else {
                    continue;
                };
                for msg in &ep.recv_queue {
                    for fd in &msg.rights {
                        if let Some(&v) = fh_to_cand.get(&(fd.index, fd.generation)) {
                            remaining_inflight[v] = remaining_inflight[v].saturating_sub(1);
                        }
                    }
                }
                match &ep.state {
                    UnixConnState::Listening { accept_queue, .. } if !accept_queue.is_empty() => {
                        accept_queue.iter().copied().collect()
                    }
                    _ => Vec::new(),
                }
            };
            for child_id in accept_children {
                let c_idx = child_id.index as usize;
                if c_idx >= n {
                    continue;
                }
                let guard = slot_arcs[c_idx].lock().expect("slot lock poisoned");
                if guard.generation == child_id.generation
                    && let Some(child_ep) = &guard.endpoint
                {
                    for msg in &child_ep.recv_queue {
                        for fd in &msg.rights {
                            if let Some(&v) = fh_to_cand.get(&(fd.index, fd.generation)) {
                                remaining_inflight[v] = remaining_inflight[v].saturating_sub(1);
                            }
                        }
                    }
                }
            }
        }

        // Phase 3: Iterative rescue BFS starting from every candidate with
        // `remaining_inflight > 0` (reachable from an external root, a blocked syscall pin,
        // an in-progress `recvmsg` pop, or a non-candidate listener's accept queue).
        let mut rescued = vec![false; n];
        let mut worklist: Vec<usize> = Vec::new();
        for &u in &candidates {
            if remaining_inflight[u] > 0 {
                rescued[u] = true;
                worklist.push(u);
            }
        }

        while let Some(u) = worklist.pop() {
            let accept_children: Vec<EndpointId> = {
                let guard = slot_arcs[u].lock().expect("slot lock poisoned");
                let Some(ep) = &guard.endpoint else {
                    continue;
                };
                for msg in &ep.recv_queue {
                    for fd in &msg.rights {
                        if let Some(&v) = fh_to_cand.get(&(fd.index, fd.generation))
                            && !rescued[v]
                        {
                            rescued[v] = true;
                            worklist.push(v);
                        }
                    }
                }
                match &ep.state {
                    UnixConnState::Listening { accept_queue, .. } if !accept_queue.is_empty() => {
                        accept_queue.iter().copied().collect()
                    }
                    _ => Vec::new(),
                }
            };
            for child_id in accept_children {
                let c_idx = child_id.index as usize;
                if c_idx >= n {
                    continue;
                }
                let guard = slot_arcs[c_idx].lock().expect("slot lock poisoned");
                if guard.generation == child_id.generation
                    && let Some(child_ep) = &guard.endpoint
                {
                    for msg in &child_ep.recv_queue {
                        for fd in &msg.rights {
                            if let Some(&v) = fh_to_cand.get(&(fd.index, fd.generation))
                                && !rescued[v]
                            {
                                rescued[v] = true;
                                worklist.push(v);
                            }
                        }
                    }
                }
            }
        }

        // Stamp every rescued candidate with `(collection_id, graph_gen)` and collect
        // unrescued candidates into `garbage_indices`.
        let mut garbage_indices: Vec<usize> = Vec::new();
        for &u in &candidates {
            if rescued[u] {
                stats.rescued += 1;
                let mut guard = slot_arcs[u].lock().expect("slot lock poisoned");
                if let Some(ep) = &mut guard.endpoint {
                    ep.gc_rescue_stamp = Some((collection_id, graph_gen));
                }
            } else {
                garbage_indices.push(u);
            }
        }
        if garbage_indices.is_empty() {
            return stats;
        }

        // Phase 4: Break cycles by moving every rights-bearing message out of each
        // garbage endpoint's `recv_queue` (and out of its pending embryos' `recv_queue`s)
        // onto `deferred.released_fds` (the hitlist). Never touch endpoint state, bindings,
        // peer state, or `FileDescription` death bits here; dropping the hitlist's in-flight
        // references after `gc_lock` is released lets ordinary refcounting tear down every
        // unreachable socket cleanly via `finish_release`.
        for &idx in &garbage_indices {
            let accept_children: Vec<EndpointId> = {
                let mut guard = slot_arcs[idx].lock().expect("slot lock poisoned");
                let Some(ep) = &mut guard.endpoint else {
                    continue;
                };
                steal_rights_messages(ep, &mut stats, deferred);
                stats.collected += 1;
                match &ep.state {
                    UnixConnState::Listening { accept_queue, .. } if !accept_queue.is_empty() => {
                        accept_queue.iter().copied().collect()
                    }
                    _ => Vec::new(),
                }
            };

            for child_id in accept_children {
                let c_idx = child_id.index as usize;
                if c_idx >= n {
                    continue;
                }
                let mut c_guard = slot_arcs[c_idx].lock().expect("slot lock poisoned");
                if c_guard.generation == child_id.generation
                    && let Some(child_ep) = &mut c_guard.endpoint
                {
                    steal_rights_messages(child_ep, &mut stats, deferred);
                }
            }
        }

        if stats.collected > 0 {
            self.gc_collected
                .fetch_add(stats.collected as u64, Ordering::Relaxed);
        }

        stats
    }
}

/// Remove every message carrying `SCM_RIGHTS` from `ep.recv_queue`, pushing all extracted
/// rights onto `deferred.released_fds` (the hitlist), keeping `ep.recv_bytes` exact,
/// waking any connected writer waiting for room, and leaving plain messages untouched.
fn steal_rights_messages(
    ep: &mut UnixEndpoint,
    stats: &mut GcStats,
    deferred: &mut DeferredActions,
) {
    if !ep.recv_queue.iter().any(|m| !m.rights.is_empty()) {
        return;
    }
    let mut kept = VecDeque::with_capacity(ep.recv_queue.len());
    let mut removed_bytes = 0usize;
    let mut removed_any = false;
    while let Some(msg) = ep.recv_queue.pop_front() {
        if !msg.rights.is_empty() {
            removed_bytes += msg.unread_len();
            removed_any = true;
            stats.dropped_messages += 1;
            for fd in msg.rights {
                stats.released_foreign_fds += 1;
                deferred.push_release_fd(fd);
            }
            ep.recycle_buf(msg.data);
        } else {
            kept.push_back(msg);
        }
    }
    ep.recv_queue = kept;
    ep.recv_bytes = ep.recv_bytes.saturating_sub(removed_bytes);
    if removed_any
        && ep.sock_type.is_connection_oriented()
        && let Some(peer_id) = ep.connected_peer()
    {
        deferred.push_wake(peer_id.wait_token(), Readiness::OUT);
    }
}
