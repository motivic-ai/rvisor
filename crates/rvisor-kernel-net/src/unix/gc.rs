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
use std::collections::{HashMap, HashSet};

use crate::abi::{DeferredActions, EndpointId, Readiness, net_errno};
use crate::unix::types::{UnixAddr, UnixConnState};
use crate::unix::{ExtractedTeardown, UnixTable};

/// Cumulative counters across all Unix socket cycle-collection runs.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UnixGcCounters {
    /// Total number of full cycle-collection scans executed.
    pub collections_run: u64,
    /// Total number of unreachable endpoints reclaimed across all collections.
    pub endpoints_collected: u64,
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
    /// Candidates rescued because they were reachable from an external root.
    pub rescued: usize,
    /// Unreachable cyclic endpoints reclaimed (including unaccepted embryos owned by swept listeners).
    pub collected: usize,
    /// Queued messages dropped during sweep.
    pub dropped_messages: usize,
    /// Non-swept file descriptions queued for deferred release (`remove_inflight`).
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
    /// in-flight counts.
    ///
    /// - `pin_counts(index, generation)` returns `Some((external_pins, inflight_count, dead))`
    ///   for a live `FileDescription` (lock-free, invoked with `gc_lock.write()` held and
    ///   zero `Slot` locks held).
    /// - `try_gc_kill(index, generation)` atomically sets `FILE_DESC_DEAD` iff
    ///   `!dead && external_pins == 0` (lock-free, invoked with `gc_lock.write()` held and
    ///   zero `Slot` locks held).
    ///
    /// Returns `(stats, killed_file_descs)` where `killed_file_descs` lists the
    /// `(index, generation)` handles for which `try_gc_kill` succeeded; the caller MUST
    /// invoke `FileDescriptionTable::finish_release` on each and execute `deferred` strictly
    /// after this method returns (with zero locks held).
    pub fn collect_garbage_vfs<F, K>(
        &self,
        pin_counts: F,
        try_gc_kill: K,
        deferred: &mut DeferredActions,
    ) -> (GcStats, Vec<(u32, u32)>)
    where
        F: Fn(u32, u32) -> Option<(u32, u32, bool)>,
        K: Fn(u32, u32) -> bool,
    {
        let _gc_guard = self.gc_lock.write().expect("gc_lock poisoned");
        self.gc_runs.fetch_add(1, Ordering::Relaxed);

        let slot_arcs = {
            let slots = self.slots.read().expect("slots lock poisoned");
            slots.clone()
        };
        let n = slot_arcs.len();
        if n == 0 {
            return (GcStats::default(), Vec::new());
        }

        // Phase 1: Scan all live endpoints and identify VFS GC candidates
        // (`!dead && external_pins == 0 && inflight_count > 0`).
        // Unaccepted embryos in a listener's `accept_queue` have `file_desc == None`:
        // their lifetime is owned strictly by their parent listener's `accept_queue`.
        let mut stats = GcStats::default();
        let mut remaining_inflight = vec![0u32; n];
        let mut cand_file_desc: Vec<Option<(u32, u32)>> = vec![None; n];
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
                cand_file_desc[idx] = Some((fh_idx, fh_gen));
                fh_to_cand.insert((fh_idx, fh_gen), idx);
                candidates.push(idx);
            }
        }

        stats.candidates = candidates.len();
        if candidates.is_empty() {
            return (stats, Vec::new());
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

        let mut garbage_indices: Vec<usize> = Vec::new();
        for &u in &candidates {
            if rescued[u] {
                stats.rescued += 1;
            } else {
                garbage_indices.push(u);
            }
        }
        if garbage_indices.is_empty() {
            return (stats, Vec::new());
        }

        // Phase 4a: Atomically mark each unrescued `FileDescription` dead via `try_gc_kill`
        // (refusing if a concurrent transient external pin, e.g. `epoll` readiness poll,
        // appeared), then detach its `UnixEndpoint` and any unaccepted embryos in its
        // `accept_queue`.
        let mut killed_file_descs: Vec<(u32, u32)> = Vec::with_capacity(garbage_indices.len());
        let mut killed_set: HashSet<(u32, u32)> = HashSet::with_capacity(garbage_indices.len());
        let mut extracted: Vec<ExtractedTeardown> = Vec::with_capacity(garbage_indices.len());
        let mut recycled_slots: Vec<u32> = Vec::with_capacity(garbage_indices.len());

        for &idx in &garbage_indices {
            let Some((fh_idx, fh_gen)) = cand_file_desc[idx] else {
                continue;
            };
            if !try_gc_kill(fh_idx, fh_gen) {
                stats.rescued += 1;
                continue;
            }
            killed_file_descs.push((fh_idx, fh_gen));
            killed_set.insert((fh_idx, fh_gen));

            let accept_children: Vec<EndpointId> = {
                let mut guard = slot_arcs[idx].lock().expect("slot lock poisoned");
                let id = EndpointId::new(idx as u32, guard.generation);
                if guard.endpoint.is_none() {
                    Vec::new()
                } else {
                    let (mut item, recycled) = self.extract_dead_slot_locked(id, &mut guard);
                    if let Some(r) = recycled {
                        recycled_slots.push(r);
                    }
                    let children: Vec<EndpointId> = item.accept_queue.drain(..).collect();
                    stats.collected += 1;
                    stats.dropped_messages += item.recv_queue.len();
                    extracted.push(item);
                    children
                }
            };

            // Tear down unaccepted embryos owned exclusively by this swept listener.
            for child_id in accept_children {
                let c_idx = child_id.index as usize;
                if c_idx >= n {
                    continue;
                }
                let mut c_guard = slot_arcs[c_idx].lock().expect("slot lock poisoned");
                if c_guard.generation == child_id.generation
                    && let Some(ep) = &mut c_guard.endpoint
                {
                    ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
                    if ep.refs.total() == 0 {
                        let (mut child_item, recycled) =
                            self.extract_dead_slot_locked(child_id, &mut c_guard);
                        // Linux `unix_release_sock`: closing a listener with unaccepted
                        // connections resets each pending client with `ECONNRESET`.
                        child_item.had_unread_data = true;
                        if let Some(r) = recycled {
                            recycled_slots.push(r);
                        }
                        stats.collected += 1;
                        stats.dropped_messages += child_item.recv_queue.len();
                        extracted.push(child_item);
                    }
                }
            }
        }

        if !recycled_slots.is_empty() {
            let mut free = self.free_list.lock().expect("free_list lock poisoned");
            free.extend(recycled_slots);
        }

        // Phase 4b: Unbind namespaces, notify surviving peers, and queue all non-killed
        // in-flight `FileDescription`s for deferred `remove_inflight` outside all locks.
        for item in extracted {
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

            if let Some(peer_id) = item.peer {
                let p_idx = peer_id.index as usize;
                if p_idx < n {
                    let mut p_guard = slot_arcs[p_idx].lock().expect("peer slot lock poisoned");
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
            }

            for msg in item.recv_queue {
                for fd in msg.rights {
                    if !killed_set.contains(&(fd.index, fd.generation)) {
                        stats.released_foreign_fds += 1;
                        deferred.push_release_fd(fd);
                    }
                }
            }
        }

        if stats.collected > 0 {
            self.gc_collected
                .fetch_add(stats.collected as u64, Ordering::Relaxed);
        }

        (stats, killed_file_descs)
    }
}
