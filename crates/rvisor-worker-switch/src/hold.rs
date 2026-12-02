//! Bounded O(1) hold queue for frames waiting on an in-flight location fetch.
//!
//! Each held item lives in a slab node linked into three intrusive doubly-linked lists:
//! - `fifo`: global arrival/deadline order (oldest at `head`, newest at `tail`). Because
//!   `location_hold_ms` is constant per switch and the clock is monotonic, `fifo.head` always
//!   carries the earliest deadline, making expiry checks and `epoll` timeout computation O(1).
//! - `by_dst[waiting_on]`: arrival order of items waiting on a particular `JobId`.
//! - `by_src[src_id]`: items charged to a particular source sandbox, enabling O(k) cleanup on
//!   sandbox unregister / move-out / upgrade handover without scanning other sandboxes' items.
//!
//! When a destination settles, each item is checked out from `by_dst` and `by_src` while
//! remaining pinned in `fifo` at its original deadline position. If re-processing hits
//! `Pending` again (e.g. after `invalidate` or on a second DNS alias candidate), the node is
//! re-linked into `by_dst` and `by_src` under its original `deadline_ms` without disturbing
//! `fifo` ordering.

use std::collections::HashMap;
use std::net::IpAddr;

use rvisor_protocol::JobId;

use crate::nic::NicFrame;

/// Budgets and hold timeout for [`HoldQueue`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct HoldLimits {
    pub hold_ms: u64,
    pub max_frames_per_sandbox: usize,
    pub max_bytes_per_sandbox: usize,
    pub max_frames_total: usize,
    pub max_bytes_total: usize,
}

/// Kind-specific metadata carried by a held frame.
pub(crate) enum HeldPayload {
    /// Sandbox-to-sandbox IPv6 frame waiting on `dst_id`'s location.
    Data { dst_id: JobId },
    /// Sandbox UDP/53 DNS query frame waiting on an internal-name candidate's location.
    UdpDns {
        dns_server_ip: IpAddr,
        client_ip: IpAddr,
        client_port: u16,
        query_offset: usize,
        query_len: usize,
    },
}

/// One frame held while a location fetch is pending.
pub(crate) struct HeldItem {
    pub src_id: JobId,
    pub src_gen: u64,
    pub waiting_on: JobId,
    pub deadline_ms: u64,
    pub frame: NicFrame,
    pub payload: HeldPayload,
}

#[derive(Copy, Clone, Debug, Default)]
struct ListEnds {
    head: Option<usize>,
    tail: Option<usize>,
}

#[derive(Copy, Clone, Debug, Default)]
struct SrcBucket {
    list: ListEnds,
    frames: usize,
    bytes: usize,
}

struct HoldNode {
    /// `None` only while checked out for off-lock re-processing; remains linked in `fifo`.
    item: Option<HeldItem>,
    deadline_ms: u64,
    fifo_prev: Option<usize>,
    fifo_next: Option<usize>,
    dst_prev: Option<usize>,
    dst_next: Option<usize>,
    src_prev: Option<usize>,
    src_next: Option<usize>,
}

pub(crate) struct HoldQueue {
    limits: HoldLimits,
    slots: Vec<Option<HoldNode>>,
    free_list: Vec<usize>,
    fifo: ListEnds,
    by_dst: HashMap<JobId, ListEnds>,
    by_src: HashMap<JobId, SrcBucket>,
    /// Frames currently linked in `by_dst` / `by_src` (not checked out).
    queued_frames: usize,
    /// Payload bytes of frames currently linked in `by_dst` / `by_src`.
    queued_bytes: usize,
    /// Frames transiently checked out for off-lock re-processing (still linked in `fifo`).
    in_flight: usize,
}

impl HoldQueue {
    pub(crate) fn new(limits: HoldLimits) -> Self {
        Self {
            limits,
            slots: Vec::new(),
            free_list: Vec::new(),
            fifo: ListEnds::default(),
            by_dst: HashMap::new(),
            by_src: HashMap::new(),
            queued_frames: 0,
            queued_bytes: 0,
            in_flight: 0,
        }
    }

    /// Total items currently held (queued plus transiently checked out for re-processing).
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.queued_frames + self.in_flight
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Earliest deadline among all held items, in O(1).
    #[inline]
    pub(crate) fn earliest_deadline_ms(&self) -> Option<u64> {
        let idx = self.fifo.head?;
        Some(
            self.slots[idx]
                .as_ref()
                .expect("fifo head must be occupied")
                .deadline_ms,
        )
    }

    /// Try to enqueue a newly held frame, enforcing per-source and total frame/byte budgets.
    /// Returns `true` if admitted, or `false` if holding is disabled or a budget would be exceeded.
    pub(crate) fn push_new(&mut self, item: HeldItem) -> bool {
        if self.limits.hold_ms == 0 {
            return false;
        }
        let bytes = item.frame.payload.len();
        if self.queued_frames.saturating_add(1) > self.limits.max_frames_total
            || self.queued_bytes.saturating_add(bytes) > self.limits.max_bytes_total
        {
            return false;
        }
        let (sb_frames, sb_bytes) = self
            .by_src
            .get(&item.src_id)
            .map_or((0, 0), |b| (b.frames, b.bytes));
        if sb_frames.saturating_add(1) > self.limits.max_frames_per_sandbox
            || sb_bytes.saturating_add(bytes) > self.limits.max_bytes_per_sandbox
        {
            return false;
        }

        let src_id = item.src_id;
        let waiting_on = item.waiting_on;
        let deadline_ms = item.deadline_ms;

        let node = HoldNode {
            item: Some(item),
            deadline_ms,
            fifo_prev: None,
            fifo_next: None,
            dst_prev: None,
            dst_next: None,
            src_prev: None,
            src_next: None,
        };
        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.slots[free_idx] = Some(node);
            free_idx
        } else {
            let new_idx = self.slots.len();
            self.slots.push(Some(node));
            new_idx
        };

        self.link_fifo_tail(idx);
        self.link_dst_tail(idx, waiting_on);
        self.link_src_tail(idx, src_id, bytes);
        self.queued_frames += 1;
        self.queued_bytes += bytes;
        true
    }

    /// Check out the oldest arrival-ordered item waiting on `dst_id`. The node stays linked in
    /// `fifo` at its original deadline position until either [`Self::rehold_checked_out`] or
    /// [`Self::finish_checked_out`] is called.
    pub(crate) fn checkout_next_for_dst(&mut self, dst_id: JobId) -> Option<(usize, HeldItem)> {
        let idx = self.by_dst.get(&dst_id)?.head?;
        self.unlink_dst(idx, dst_id);
        let (item, bytes) = {
            let node = self.slots[idx]
                .as_mut()
                .expect("checked-out slot must be occupied");
            let item = node.item.take().expect("queued node must hold an item");
            let bytes = item.frame.payload.len();
            (item, bytes)
        };
        self.unlink_src(idx, item.src_id, bytes);
        self.queued_frames -= 1;
        self.queued_bytes -= bytes;
        self.in_flight += 1;
        Some((idx, item))
    }

    /// Return a checked-out item to the hold queue under its original `fifo` position and
    /// `deadline_ms`.
    ///
    /// Pass `prepend_dst = true` when re-holding on the same `dst_id` it was checked out from so
    /// it returns to the head of `by_dst[waiting_on]` ahead of later arrivals; pass `false` when
    /// moving to a different `waiting_on` ID (e.g. a second DNS alias candidate).
    pub(crate) fn rehold_checked_out(&mut self, idx: usize, item: HeldItem, prepend_dst: bool) {
        let src_id = item.src_id;
        let waiting_on = item.waiting_on;
        let bytes = item.frame.payload.len();
        {
            let node = self.slots[idx]
                .as_mut()
                .expect("reheld slot must be occupied");
            debug_assert!(node.item.is_none());
            debug_assert_eq!(node.deadline_ms, item.deadline_ms);
            node.item = Some(item);
        }
        if prepend_dst {
            self.link_dst_head(idx, waiting_on);
        } else {
            self.link_dst_tail(idx, waiting_on);
        }
        self.link_src_tail(idx, src_id, bytes);
        self.queued_frames += 1;
        self.queued_bytes += bytes;
        self.in_flight -= 1;
    }

    /// Finalize and free a checked-out item that reached a terminal outcome.
    pub(crate) fn finish_checked_out(&mut self, idx: usize) {
        self.unlink_fifo(idx);
        let node = self.slots[idx]
            .take()
            .expect("finished slot must be occupied");
        debug_assert!(node.item.is_none());
        self.free_list.push(idx);
        self.in_flight -= 1;
    }

    /// Pop the oldest held item whose deadline has been reached (`deadline_ms <= now_ms`), in O(1).
    pub(crate) fn pop_expired(&mut self, now_ms: u64) -> Option<HeldItem> {
        let idx = self.fifo.head?;
        {
            let node = self.slots[idx]
                .as_ref()
                .expect("fifo head must be occupied");
            if node.deadline_ms > now_ms || node.item.is_none() {
                return None;
            }
        }
        self.unlink_fifo(idx);
        let item = self.slots[idx]
            .as_mut()
            .expect("expired slot must be occupied")
            .item
            .take()
            .expect("expired node must hold an item");
        let bytes = item.frame.payload.len();
        self.unlink_dst(idx, item.waiting_on);
        self.unlink_src(idx, item.src_id, bytes);
        self.queued_frames -= 1;
        self.queued_bytes -= bytes;
        self.slots[idx] = None;
        self.free_list.push(idx);
        Some(item)
    }

    /// Remove and drop every queued item belonging to `src_id` in O(k) where `k` is the number
    /// of items held for `src_id`. Returns the number of items dropped.
    pub(crate) fn remove_all_for_source(&mut self, src_id: JobId) -> usize {
        let Some(bucket) = self.by_src.remove(&src_id) else {
            return 0;
        };
        let mut cursor = bucket.list.head;
        let mut removed = 0usize;
        while let Some(idx) = cursor {
            let (next, waiting_on, bytes) = {
                let node = self.slots[idx]
                    .as_mut()
                    .expect("src list node must be occupied");
                let next = node.src_next.take();
                node.src_prev = None;
                let item = node.item.take().expect("src-linked node must hold an item");
                let bytes = item.frame.payload.len();
                (next, item.waiting_on, bytes)
            };
            self.unlink_fifo(idx);
            self.unlink_dst(idx, waiting_on);
            self.queued_frames -= 1;
            self.queued_bytes -= bytes;
            self.slots[idx] = None;
            self.free_list.push(idx);
            removed += 1;
            cursor = next;
        }
        debug_assert_eq!(removed, bucket.frames);
        removed
    }

    // ---- Intrusive list helpers (all O(1)) ----

    fn link_fifo_tail(&mut self, idx: usize) {
        let old_tail = self.fifo.tail;
        {
            let node = self.slots[idx].as_mut().expect("fifo node occupied");
            node.fifo_prev = old_tail;
            node.fifo_next = None;
        }
        match old_tail {
            Some(t) => {
                self.slots[t]
                    .as_mut()
                    .expect("fifo tail occupied")
                    .fifo_next = Some(idx);
            }
            None => {
                self.fifo.head = Some(idx);
            }
        }
        self.fifo.tail = Some(idx);
    }

    fn unlink_fifo(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.slots[idx].as_mut().expect("fifo node occupied");
            (node.fifo_prev.take(), node.fifo_next.take())
        };
        match prev {
            Some(p) => {
                self.slots[p]
                    .as_mut()
                    .expect("fifo prev occupied")
                    .fifo_next = next;
            }
            None => {
                self.fifo.head = next;
            }
        }
        match next {
            Some(n) => {
                self.slots[n]
                    .as_mut()
                    .expect("fifo next occupied")
                    .fifo_prev = prev;
            }
            None => {
                self.fifo.tail = prev;
            }
        }
    }

    fn link_dst_head(&mut self, idx: usize, dst_id: JobId) {
        let old_head = self.by_dst.get(&dst_id).and_then(|l| l.head);
        {
            let node = self.slots[idx].as_mut().expect("dst node occupied");
            node.dst_prev = None;
            node.dst_next = old_head;
        }
        match old_head {
            Some(h) => {
                self.slots[h].as_mut().expect("dst head occupied").dst_prev = Some(idx);
                if let Some(ends) = self.by_dst.get_mut(&dst_id) {
                    ends.head = Some(idx);
                }
            }
            None => {
                self.by_dst.insert(
                    dst_id,
                    ListEnds {
                        head: Some(idx),
                        tail: Some(idx),
                    },
                );
            }
        }
    }

    fn link_dst_tail(&mut self, idx: usize, dst_id: JobId) {
        let old_tail = self.by_dst.get(&dst_id).and_then(|l| l.tail);
        {
            let node = self.slots[idx].as_mut().expect("dst node occupied");
            node.dst_prev = old_tail;
            node.dst_next = None;
        }
        match old_tail {
            Some(t) => {
                self.slots[t].as_mut().expect("dst tail occupied").dst_next = Some(idx);
                if let Some(ends) = self.by_dst.get_mut(&dst_id) {
                    ends.tail = Some(idx);
                }
            }
            None => {
                self.by_dst.insert(
                    dst_id,
                    ListEnds {
                        head: Some(idx),
                        tail: Some(idx),
                    },
                );
            }
        }
    }

    fn unlink_dst(&mut self, idx: usize, dst_id: JobId) {
        let (prev, next) = {
            let node = self.slots[idx].as_mut().expect("dst node occupied");
            (node.dst_prev.take(), node.dst_next.take())
        };
        match prev {
            Some(p) => {
                self.slots[p].as_mut().expect("dst prev occupied").dst_next = next;
            }
            None => {
                if let Some(ends) = self.by_dst.get_mut(&dst_id) {
                    ends.head = next;
                }
            }
        }
        match next {
            Some(n) => {
                self.slots[n].as_mut().expect("dst next occupied").dst_prev = prev;
            }
            None => {
                if let Some(ends) = self.by_dst.get_mut(&dst_id) {
                    ends.tail = prev;
                }
            }
        }
        if self
            .by_dst
            .get(&dst_id)
            .is_some_and(|ends| ends.head.is_none())
        {
            self.by_dst.remove(&dst_id);
        }
    }

    fn link_src_tail(&mut self, idx: usize, src_id: JobId, bytes: usize) {
        let old_tail = self.by_src.get(&src_id).and_then(|b| b.list.tail);
        {
            let node = self.slots[idx].as_mut().expect("src node occupied");
            node.src_prev = old_tail;
            node.src_next = None;
        }
        match old_tail {
            Some(t) => {
                self.slots[t].as_mut().expect("src tail occupied").src_next = Some(idx);
                let bucket = self.by_src.get_mut(&src_id).expect("src bucket must exist");
                bucket.list.tail = Some(idx);
                bucket.frames += 1;
                bucket.bytes += bytes;
            }
            None => {
                self.by_src.insert(
                    src_id,
                    SrcBucket {
                        list: ListEnds {
                            head: Some(idx),
                            tail: Some(idx),
                        },
                        frames: 1,
                        bytes,
                    },
                );
            }
        }
    }

    fn unlink_src(&mut self, idx: usize, src_id: JobId, bytes: usize) {
        let (prev, next) = {
            let node = self.slots[idx].as_mut().expect("src node occupied");
            (node.src_prev.take(), node.src_next.take())
        };
        match prev {
            Some(p) => {
                self.slots[p].as_mut().expect("src prev occupied").src_next = next;
            }
            None => {
                if let Some(bucket) = self.by_src.get_mut(&src_id) {
                    bucket.list.head = next;
                }
            }
        }
        match next {
            Some(n) => {
                self.slots[n].as_mut().expect("src next occupied").src_prev = prev;
            }
            None => {
                if let Some(bucket) = self.by_src.get_mut(&src_id) {
                    bucket.list.tail = prev;
                }
            }
        }
        let remove = if let Some(bucket) = self.by_src.get_mut(&src_id) {
            bucket.frames -= 1;
            bucket.bytes -= bytes;
            bucket.frames == 0
        } else {
            false
        };
        if remove {
            self.by_src.remove(&src_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn make_item(src: u64, dst: u64, deadline_ms: u64, payload: &[u8]) -> HeldItem {
        let src_id = JobId::new(1, src);
        let dst_id = JobId::new(1, dst);
        HeldItem {
            src_id,
            src_gen: 1,
            waiting_on: dst_id,
            deadline_ms,
            frame: NicFrame::new_ip(payload.to_vec()),
            payload: HeldPayload::Data { dst_id },
        }
    }

    fn assert_invariants(q: &HoldQueue) {
        assert_eq!(q.len() + q.free_list.len(), q.slots.len());

        let mut free_set = HashSet::new();
        for &idx in &q.free_list {
            assert!(idx < q.slots.len());
            assert!(q.slots[idx].is_none());
            assert!(free_set.insert(idx), "duplicate free slot {idx}");
        }

        // Verify FIFO list order and non-decreasing deadlines.
        assert_eq!(q.fifo.head.is_some(), q.fifo.tail.is_some());
        let mut fifo_seen = HashSet::new();
        let mut prev = None;
        let mut prev_deadline = 0u64;
        let mut cur = q.fifo.head;
        let mut count_queued = 0usize;
        let mut count_in_flight = 0usize;
        let mut bytes_queued = 0usize;
        while let Some(idx) = cur {
            assert!(fifo_seen.insert(idx), "cycle in fifo at {idx}");
            let node = q.slots[idx].as_ref().expect("fifo slot occupied");
            assert_eq!(node.fifo_prev, prev);
            assert!(
                node.deadline_ms >= prev_deadline,
                "fifo deadline out of order"
            );
            prev_deadline = node.deadline_ms;
            if let Some(item) = &node.item {
                count_queued += 1;
                bytes_queued += item.frame.payload.len();
            } else {
                count_in_flight += 1;
            }
            prev = Some(idx);
            cur = node.fifo_next;
        }
        assert_eq!(prev, q.fifo.tail);
        assert_eq!(fifo_seen.len(), q.len());
        assert_eq!(count_queued, q.queued_frames);
        assert_eq!(bytes_queued, q.queued_bytes);
        assert_eq!(count_in_flight, q.in_flight);

        // Verify by_dst lists cover all queued nodes exactly once.
        let mut dst_seen = HashSet::new();
        for (&dst_id, ends) in &q.by_dst {
            assert!(ends.head.is_some() && ends.tail.is_some());
            let mut prev = None;
            let mut cur = ends.head;
            while let Some(idx) = cur {
                assert!(dst_seen.insert(idx), "duplicate in by_dst at {idx}");
                let node = q.slots[idx].as_ref().expect("dst slot occupied");
                let item = node.item.as_ref().expect("dst slot must have item");
                assert_eq!(item.waiting_on, dst_id);
                assert_eq!(node.dst_prev, prev);
                prev = Some(idx);
                cur = node.dst_next;
            }
            assert_eq!(prev, ends.tail);
        }
        assert_eq!(dst_seen.len(), q.queued_frames);

        // Verify by_src lists cover all queued nodes exactly once and match budgets.
        let mut src_seen = HashSet::new();
        for (&src_id, bucket) in &q.by_src {
            assert!(bucket.frames > 0);
            assert!(bucket.list.head.is_some() && bucket.list.tail.is_some());
            let mut prev = None;
            let mut cur = bucket.list.head;
            let mut frames = 0usize;
            let mut bytes = 0usize;
            while let Some(idx) = cur {
                assert!(src_seen.insert(idx), "duplicate in by_src at {idx}");
                let node = q.slots[idx].as_ref().expect("src slot occupied");
                let item = node.item.as_ref().expect("src slot must have item");
                assert_eq!(item.src_id, src_id);
                assert_eq!(node.src_prev, prev);
                frames += 1;
                bytes += item.frame.payload.len();
                prev = Some(idx);
                cur = node.src_next;
            }
            assert_eq!(prev, bucket.list.tail);
            assert_eq!(frames, bucket.frames);
            assert_eq!(bytes, bucket.bytes);
        }
        assert_eq!(src_seen.len(), q.queued_frames);
    }

    #[test]
    fn hold_queue_preserves_fifo_order_across_rehold_expire_and_source_removal() {
        let mut q = HoldQueue::new(HoldLimits {
            hold_ms: 1000,
            max_frames_per_sandbox: 4,
            max_bytes_per_sandbox: 64,
            max_frames_total: 8,
            max_bytes_total: 128,
        });
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), None);

        // Push interleaved items from src 1 and src 2 to dst 10 and dst 20.
        assert!(q.push_new(make_item(1, 10, 1100, b"a1")));
        assert!(q.push_new(make_item(2, 20, 1150, b"b1")));
        assert!(q.push_new(make_item(1, 10, 1200, b"a2")));
        assert!(q.push_new(make_item(1, 20, 1250, b"a3")));
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), Some(1100));

        // Re-hold the head item for dst 10 with prepend_dst = true: FIFO deadline order and
        // dst 10 arrival order [a1, a2] must both stay intact!
        let (idx_a1, item_a1) = q.checkout_next_for_dst(JobId::new(1, 10)).unwrap();
        assert_eq!(item_a1.frame.payload, b"a1");
        assert_invariants(&q);
        q.rehold_checked_out(idx_a1, item_a1, true);
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), Some(1100));

        // Verify arrival order on dst 10 is still [a1, a2] on next checkout, and finalize a1.
        let (idx1, item1) = q.checkout_next_for_dst(JobId::new(1, 10)).unwrap();
        assert_eq!(item1.frame.payload, b"a1");
        q.finish_checked_out(idx1);
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), Some(1150));

        // Expire at 1150 pops b1 only.
        let exp = q.pop_expired(1150).unwrap();
        assert_eq!(exp.frame.payload, b"b1");
        assert!(q.pop_expired(1150).is_none());
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), Some(1200));

        // Remove all remaining items for src 1 (a2 and a3).
        assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 2);
        assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 0);
        assert!(q.is_empty());
        assert_eq!(q.earliest_deadline_ms(), None);
        assert_invariants(&q);
    }

    #[test]
    fn hold_queue_enforces_per_sandbox_and_total_budgets() {
        let mut q = HoldQueue::new(HoldLimits {
            hold_ms: 1000,
            max_frames_per_sandbox: 2,
            max_bytes_per_sandbox: 10,
            max_frames_total: 3,
            max_bytes_total: 16,
        });

        // Sandbox 1: 6 + 4 = 10 bytes (2 frames) fits; 3rd frame rejected.
        assert!(q.push_new(make_item(1, 10, 1000, &[0u8; 6])));
        assert!(!q.push_new(make_item(1, 10, 1000, &[0u8; 5]))); // over per-sandbox bytes (11 > 10)
        assert!(q.push_new(make_item(1, 10, 1000, &[0u8; 4])));
        assert!(!q.push_new(make_item(1, 10, 1000, &[0u8; 0]))); // over per-sandbox frames (3 > 2)

        // Sandbox 2 is independent of sandbox 1's per-sandbox cap, up to total caps.
        assert!(!q.push_new(make_item(2, 10, 1000, &[0u8; 7]))); // over total bytes (17 > 16)
        assert!(q.push_new(make_item(2, 10, 1000, &[0u8; 6]))); // total = 3 frames, 16 bytes
        assert!(!q.push_new(make_item(3, 10, 1000, &[0u8; 0]))); // over total frames (4 > 3)
        assert_invariants(&q);

        // Removing sandbox 1 frees its budget immediately.
        assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 2);
        assert!(q.push_new(make_item(3, 10, 1000, &[0u8; 10])));
        assert_invariants(&q);
    }
}
