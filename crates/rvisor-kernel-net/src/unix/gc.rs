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

use crate::abi::{DeferredActions, EndpointId, Readiness};
use crate::unix::types::{UnixAddr, UnixConnState};
use crate::unix::{ExtractedTeardown, UnixTable};

/// Metrics reported by a [`UnixTable::collect_garbage`] cycle.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GcStats {
    /// Total live endpoints scanned.
    pub scanned: usize,
    /// Endpoints with `fd_refs == 0 && blocker_pins == 0 && inflight_refs > 0`.
    pub candidates: usize,
    /// Candidates rescued because they were reachable from an external root.
    pub rescued: usize,
    /// Unreachable cyclic endpoints reclaimed.
    pub collected: usize,
    /// Queued messages dropped during sweep.
    pub dropped_messages: usize,
    /// Foreign (non-Unix) file descriptions queued for deferred release.
    pub released_foreign_fds: usize,
}

impl UnixTable {
    /// Run a full mark-and-sweep garbage collection cycle over in-flight Unix endpoints.
    ///
    /// Returns [`GcStats`] and appends all peer wake notifications and foreign FD
    /// releases to `deferred` (never invoking callbacks while holding any table lock).
    pub fn collect_garbage(&self, deferred: &mut DeferredActions) -> GcStats {
        let _gc_guard = self.gc_lock.write().expect("gc_lock poisoned");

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

        stats
    }
}
