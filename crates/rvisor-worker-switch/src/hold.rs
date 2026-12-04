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

/// Key identifying what a held frame is waiting on.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) enum HoldKey {
    Location(JobId),
    Alias { network_id: u64, alias: String },
}

/// Kind-specific metadata carried by a held frame.
pub(crate) enum HeldPayload {
    /// Sandbox-to-sandbox IPv6 frame waiting on `dst_id`'s location.
    Data { dst_id: JobId },
    /// Sandbox UDP/53 DNS query frame waiting on an internal-name alias or candidate location.
    UdpDns {
        dns_server_ip: IpAddr,
        client_ip: IpAddr,
        client_port: u16,
        query_offset: usize,
        query_len: usize,
    },
}

/// One frame held while a location or alias fetch is pending.
pub(crate) struct HeldItem {
    pub src_id: JobId,
    pub src_gen: u64,
    pub waiting_on: HoldKey,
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
    /// Intrusive list of currently queued (non-checked-out) items for this source.
    list: ListEnds,
    /// Total frames charged to this source (queued plus checked-out).
    frames: usize,
    /// Total payload bytes charged to this source (queued plus checked-out).
    bytes: usize,
}

struct HoldNode {
    /// `None` only while checked out for off-lock re-processing; remains linked in `fifo`.
    item: Option<HeldItem>,
    src_id: JobId,
    bytes: usize,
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
    by_dst: HashMap<HoldKey, ListEnds>,
    by_src: HashMap<JobId, SrcBucket>,
    /// Frames currently linked in `by_dst` / `by_src` (not checked out).
    queued_frames: usize,
    /// Payload bytes of frames currently linked in `by_dst` / `by_src`.
    queued_bytes: usize,
    /// Frames transiently checked out for off-lock re-processing (still linked in `fifo` and
    /// still charged against both per-source and total budgets until finished).
    in_flight_frames: usize,
    /// Payload bytes of frames transiently checked out for off-lock re-processing.
    in_flight_bytes: usize,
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
            in_flight_frames: 0,
            in_flight_bytes: 0,
        }
    }

    /// Total items currently held (queued plus transiently checked out for re-processing).
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.queued_frames + self.in_flight_frames
    }

    #[inline]
    fn total_bytes(&self) -> usize {
        self.queued_bytes + self.in_flight_bytes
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

    /// Return every wait key that currently has at least one queued item.
    /// Bounded by `limits.max_frames_total`.
    pub(crate) fn waiting_destinations(&self) -> Vec<HoldKey> {
        self.by_dst.keys().cloned().collect()
    }

    /// Try to enqueue a newly held frame, enforcing per-source and total frame/byte budgets
    /// across both queued and checked-out items.
    /// Returns `true` if admitted, or `false` if holding is disabled or a budget would be exceeded.
    pub(crate) fn push_new(&mut self, mut item: HeldItem) -> bool {
        if self.limits.hold_ms == 0 {
            return false;
        }
        let bytes = item.frame.payload.len();
        if self.len().saturating_add(1) > self.limits.max_frames_total
            || self.total_bytes().saturating_add(bytes) > self.limits.max_bytes_total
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
        let waiting_on = item.waiting_on.clone();
        let deadline_ms = item.deadline_ms.min(u64::MAX - 1);
        item.deadline_ms = deadline_ms;

        let node = HoldNode {
            item: Some(item),
            src_id,
            bytes,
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
        self.link_src_tail(idx, src_id, true, bytes);
        self.queued_frames += 1;
        self.queued_bytes += bytes;
        true
    }

    /// Check out the oldest arrival-ordered item waiting on `dst_key`. The node stays linked in
    /// `fifo` at its original deadline position and remains charged against per-source and total
    /// budgets until [`Self::finish_checked_out`] is called.
    pub(crate) fn checkout_next_for_dst(&mut self, dst_key: &HoldKey) -> Option<(usize, HeldItem)> {
        let idx = self.by_dst.get(dst_key)?.head?;
        self.unlink_dst(idx, dst_key);
        let (item, bytes) = {
            let node = self.slots[idx]
                .as_mut()
                .expect("checked-out slot must be occupied");
            let item = node.item.take().expect("queued node must hold an item");
            let bytes = node.bytes;
            debug_assert_eq!(bytes, item.frame.payload.len());
            (item, bytes)
        };
        self.unlink_src(idx, item.src_id, false, bytes);
        self.queued_frames -= 1;
        self.queued_bytes -= bytes;
        self.in_flight_frames += 1;
        self.in_flight_bytes += bytes;
        Some((idx, item))
    }

    /// Return a checked-out item to the hold queue under its original `fifo` position and
    /// `deadline_ms`. Because budgets continue counting checked-out items until finished,
    /// re-holding cannot exceed any per-source or total cap.
    ///
    /// Pass `prepend_dst = true` when re-holding on the same `dst_id` it was checked out from so
    /// it returns to the head of `by_dst[waiting_on]` ahead of later arrivals; pass `false` when
    /// moving to a different `waiting_on` ID (e.g. a second DNS alias candidate).
    pub(crate) fn rehold_checked_out(&mut self, idx: usize, item: HeldItem, prepend_dst: bool) {
        let src_id = item.src_id;
        let waiting_on = item.waiting_on.clone();
        let bytes = item.frame.payload.len();
        {
            let node = self.slots[idx]
                .as_mut()
                .expect("reheld slot must be occupied");
            debug_assert!(node.item.is_none());
            debug_assert_eq!(node.src_id, src_id);
            debug_assert_eq!(node.bytes, bytes);
            debug_assert_eq!(node.deadline_ms, item.deadline_ms);
            node.item = Some(item);
        }
        if prepend_dst {
            self.link_dst_head(idx, waiting_on);
        } else {
            self.link_dst_tail(idx, waiting_on);
        }
        self.link_src_tail(idx, src_id, false, bytes);
        self.queued_frames += 1;
        self.queued_bytes += bytes;
        self.in_flight_frames -= 1;
        self.in_flight_bytes -= bytes;
    }

    /// Finalize and free a checked-out item that reached a terminal outcome, releasing its
    /// per-source and total budget charges.
    pub(crate) fn finish_checked_out(&mut self, idx: usize) {
        self.unlink_fifo(idx);
        let node = self.slots[idx]
            .take()
            .expect("finished slot must be occupied");
        debug_assert!(node.item.is_none());
        self.release_src_budget(node.src_id, 1, node.bytes);
        self.in_flight_frames -= 1;
        self.in_flight_bytes -= node.bytes;
        self.free_list.push(idx);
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
        self.unlink_dst(idx, &item.waiting_on);
        self.unlink_src(idx, item.src_id, true, bytes);
        self.queued_frames -= 1;
        self.queued_bytes -= bytes;
        self.slots[idx] = None;
        self.free_list.push(idx);
        Some(item)
    }

    /// Remove and drop every queued item belonging to `src_id` in O(k) where `k` is the number
    /// of queued items held for `src_id`. Returns the number of items dropped. Any transiently
    /// checked-out items for `src_id` stay charged until their release path finishes them.
    pub(crate) fn remove_all_for_source(&mut self, src_id: JobId) -> usize {
        let head = match self.by_src.get_mut(&src_id) {
            Some(bucket) => {
                bucket.list.tail = None;
                bucket.list.head.take()
            }
            None => return 0,
        };
        let mut cursor = head;
        let mut removed = 0usize;
        let mut removed_bytes = 0usize;
        while let Some(idx) = cursor {
            let (next, waiting_on, bytes) = {
                let node = self.slots[idx]
                    .as_mut()
                    .expect("src list node must be occupied");
                let next = node.src_next.take();
                node.src_prev = None;
                let item = node.item.take().expect("src-linked node must hold an item");
                let bytes = node.bytes;
                debug_assert_eq!(bytes, item.frame.payload.len());
                (next, item.waiting_on, bytes)
            };
            self.unlink_fifo(idx);
            self.unlink_dst(idx, &waiting_on);
            self.queued_frames -= 1;
            self.queued_bytes -= bytes;
            self.slots[idx] = None;
            self.free_list.push(idx);
            removed += 1;
            removed_bytes += bytes;
            cursor = next;
        }
        self.release_src_budget(src_id, removed, removed_bytes);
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

    fn link_dst_head(&mut self, idx: usize, dst_key: HoldKey) {
        let old_head = self.by_dst.get(&dst_key).and_then(|l| l.head);
        {
            let node = self.slots[idx].as_mut().expect("dst node occupied");
            node.dst_prev = None;
            node.dst_next = old_head;
        }
        match old_head {
            Some(h) => {
                self.slots[h].as_mut().expect("dst head occupied").dst_prev = Some(idx);
                if let Some(ends) = self.by_dst.get_mut(&dst_key) {
                    ends.head = Some(idx);
                }
            }
            None => {
                self.by_dst.insert(
                    dst_key,
                    ListEnds {
                        head: Some(idx),
                        tail: Some(idx),
                    },
                );
            }
        }
    }

    fn link_dst_tail(&mut self, idx: usize, dst_key: HoldKey) {
        let old_tail = self.by_dst.get(&dst_key).and_then(|l| l.tail);
        {
            let node = self.slots[idx].as_mut().expect("dst node occupied");
            node.dst_prev = old_tail;
            node.dst_next = None;
        }
        match old_tail {
            Some(t) => {
                self.slots[t].as_mut().expect("dst tail occupied").dst_next = Some(idx);
                if let Some(ends) = self.by_dst.get_mut(&dst_key) {
                    ends.tail = Some(idx);
                }
            }
            None => {
                self.by_dst.insert(
                    dst_key,
                    ListEnds {
                        head: Some(idx),
                        tail: Some(idx),
                    },
                );
            }
        }
    }

    fn unlink_dst(&mut self, idx: usize, dst_key: &HoldKey) {
        let (prev, next) = {
            let node = self.slots[idx].as_mut().expect("dst node occupied");
            (node.dst_prev.take(), node.dst_next.take())
        };
        match prev {
            Some(p) => {
                self.slots[p].as_mut().expect("dst prev occupied").dst_next = next;
            }
            None => {
                if let Some(ends) = self.by_dst.get_mut(dst_key) {
                    ends.head = next;
                }
            }
        }
        match next {
            Some(n) => {
                self.slots[n].as_mut().expect("dst next occupied").dst_prev = prev;
            }
            None => {
                if let Some(ends) = self.by_dst.get_mut(dst_key) {
                    ends.tail = prev;
                }
            }
        }
        if self
            .by_dst
            .get(dst_key)
            .is_some_and(|ends| ends.head.is_none())
        {
            self.by_dst.remove(dst_key);
        }
    }

    fn link_src_tail(&mut self, idx: usize, src_id: JobId, charge_budget: bool, bytes: usize) {
        let old_tail = self.by_src.get(&src_id).and_then(|b| b.list.tail);
        {
            let node = self.slots[idx].as_mut().expect("src node occupied");
            node.src_prev = old_tail;
            node.src_next = None;
        }
        if let Some(t) = old_tail {
            self.slots[t].as_mut().expect("src tail occupied").src_next = Some(idx);
        }
        let bucket = self.by_src.entry(src_id).or_default();
        if old_tail.is_none() {
            bucket.list.head = Some(idx);
        }
        bucket.list.tail = Some(idx);
        if charge_budget {
            bucket.frames += 1;
            bucket.bytes += bytes;
        }
    }

    fn unlink_src(&mut self, idx: usize, src_id: JobId, release_budget: bool, bytes: usize) {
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
        if release_budget {
            self.release_src_budget(src_id, 1, bytes);
        }
    }

    fn release_src_budget(&mut self, src_id: JobId, frames: usize, bytes: usize) {
        if frames == 0 {
            return;
        }
        let remove = if let Some(bucket) = self.by_src.get_mut(&src_id) {
            bucket.frames -= frames;
            bucket.bytes -= bytes;
            bucket.frames == 0
        } else {
            false
        };
        if remove {
            debug_assert!(self.by_src[&src_id].list.head.is_none());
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
            waiting_on: HoldKey::Location(dst_id),
            deadline_ms,
            frame: NicFrame::new_ip(payload.to_vec()),
            payload: HeldPayload::Data { dst_id },
        }
    }

    fn assert_invariants(q: &HoldQueue) {
        assert_eq!(q.len() + q.free_list.len(), q.slots.len());
        assert!(q.len() <= q.limits.max_frames_total);
        assert!(q.total_bytes() <= q.limits.max_bytes_total);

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
        let mut bytes_in_flight = 0usize;
        let mut per_src_total: HashMap<JobId, (usize, usize)> = HashMap::new();
        while let Some(idx) = cur {
            assert!(fifo_seen.insert(idx), "cycle in fifo at {idx}");
            let node = q.slots[idx].as_ref().expect("fifo slot occupied");
            assert_eq!(node.fifo_prev, prev);
            assert!(node.deadline_ms < u64::MAX, "sentinel collision");
            assert!(
                node.deadline_ms >= prev_deadline,
                "fifo deadline out of order"
            );
            prev_deadline = node.deadline_ms;
            let entry = per_src_total.entry(node.src_id).or_default();
            entry.0 += 1;
            entry.1 += node.bytes;
            if let Some(item) = &node.item {
                assert_eq!(item.src_id, node.src_id);
                assert_eq!(item.frame.payload.len(), node.bytes);
                count_queued += 1;
                bytes_queued += node.bytes;
            } else {
                count_in_flight += 1;
                bytes_in_flight += node.bytes;
            }
            prev = Some(idx);
            cur = node.fifo_next;
        }
        assert_eq!(prev, q.fifo.tail);
        assert_eq!(fifo_seen.len(), q.len());
        assert_eq!(count_queued, q.queued_frames);
        assert_eq!(bytes_queued, q.queued_bytes);
        assert_eq!(count_in_flight, q.in_flight_frames);
        assert_eq!(bytes_in_flight, q.in_flight_bytes);

        // Verify by_dst lists cover all queued nodes exactly once.
        let mut dst_seen = HashSet::new();
        for (dst_key, ends) in &q.by_dst {
            assert!(ends.head.is_some() && ends.tail.is_some());
            let mut prev = None;
            let mut cur = ends.head;
            while let Some(idx) = cur {
                assert!(dst_seen.insert(idx), "duplicate in by_dst at {idx}");
                let node = q.slots[idx].as_ref().expect("dst slot occupied");
                let item = node.item.as_ref().expect("dst slot must have item");
                assert_eq!(&item.waiting_on, dst_key);
                assert_eq!(node.dst_prev, prev);
                prev = Some(idx);
                cur = node.dst_next;
            }
            assert_eq!(prev, ends.tail);
        }
        assert_eq!(dst_seen.len(), q.queued_frames);

        // Verify by_src lists cover all queued nodes exactly once and budgets cover queued +
        // checked-out items.
        assert_eq!(q.by_src.len(), per_src_total.len());
        let mut src_seen = HashSet::new();
        for (&src_id, bucket) in &q.by_src {
            assert!(bucket.frames > 0);
            assert!(bucket.frames <= q.limits.max_frames_per_sandbox);
            assert!(bucket.bytes <= q.limits.max_bytes_per_sandbox);
            assert_eq!(bucket.list.head.is_some(), bucket.list.tail.is_some());
            let mut prev = None;
            let mut cur = bucket.list.head;
            while let Some(idx) = cur {
                assert!(src_seen.insert(idx), "duplicate in by_src at {idx}");
                let node = q.slots[idx].as_ref().expect("src slot occupied");
                let item = node.item.as_ref().expect("src slot must have item");
                assert_eq!(item.src_id, src_id);
                assert_eq!(node.src_prev, prev);
                prev = Some(idx);
                cur = node.src_next;
            }
            assert_eq!(prev, bucket.list.tail);
            let &(total_frames, total_bytes) = per_src_total.get(&src_id).unwrap();
            assert_eq!(bucket.frames, total_frames);
            assert_eq!(bucket.bytes, total_bytes);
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
        let dst10 = HoldKey::Location(JobId::new(1, 10));
        let (idx_a1, item_a1) = q.checkout_next_for_dst(&dst10).unwrap();
        assert_eq!(item_a1.frame.payload, b"a1");
        assert_invariants(&q);
        q.rehold_checked_out(idx_a1, item_a1, true);
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), Some(1100));

        // Verify arrival order on dst 10 is still [a1, a2] on next checkout, and finalize a1.
        let (idx1, item1) = q.checkout_next_for_dst(&dst10).unwrap();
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

        // Checking out an item keeps its per-sandbox and total frame/byte budget charged until
        // finish_checked_out, so pushing at either cap is still refused and reholding stays within
        // budget by construction.
        let dst10 = HoldKey::Location(JobId::new(1, 10));
        let (idx_co, item_co) = q.checkout_next_for_dst(&dst10).unwrap();
        assert_eq!(item_co.src_id, JobId::new(1, 1));
        assert_invariants(&q);
        assert!(!q.push_new(make_item(1, 10, 1000, &[0u8; 0]))); // still at sb1 frame cap (2/2)
        assert!(!q.push_new(make_item(3, 10, 1000, &[0u8; 0]))); // still at total frame cap (3/3)
        q.rehold_checked_out(idx_co, item_co, true);
        assert_invariants(&q);

        // Checking out an item for sandbox 1 while removing all queued items for sandbox 1 drops
        // only the queued item, keeps the checked-out item's 6 bytes charged until finished, and
        // releases that budget on finish.
        let (idx_co, _item_co) = q.checkout_next_for_dst(&dst10).unwrap();
        assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 1);
        assert_invariants(&q);
        // Sandbox 1 still has 1 checked-out frame (6 bytes), so a 5-byte push exceeds sb1's 10B cap,
        // while a 4-byte push fits (6 + 4 = 10B; total = 3 frames, 16B).
        assert!(!q.push_new(make_item(1, 20, 1000, &[0u8; 5])));
        assert!(q.push_new(make_item(1, 20, 1000, &[0u8; 4])));
        assert!(!q.push_new(make_item(3, 20, 1000, &[0u8; 0]))); // total frame cap (3/3)
        assert_invariants(&q);

        // Finishing the checked-out item frees its budget immediately.
        q.finish_checked_out(idx_co);
        assert_invariants(&q);
        assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 1);
        assert!(q.push_new(make_item(3, 10, 1000, &[0u8; 10])));
        assert_invariants(&q);
    }

    #[test]
    fn hold_queue_transitions_alias_to_location_preserving_deadline_and_fifo() {
        let mut q = HoldQueue::new(HoldLimits {
            hold_ms: 1000,
            max_frames_per_sandbox: 4,
            max_bytes_per_sandbox: 64,
            max_frames_total: 8,
            max_bytes_total: 128,
        });
        let alias_key = HoldKey::Alias {
            network_id: 42,
            alias: "db".to_owned(),
        };
        let loc_key = HoldKey::Location(JobId::new(1, 99));

        assert!(q.push_new(HeldItem {
            src_id: JobId::new(1, 1),
            src_gen: 1,
            waiting_on: alias_key.clone(),
            deadline_ms: 1100,
            frame: NicFrame::new_ip(b"q1".to_vec()),
            payload: HeldPayload::Data {
                dst_id: JobId::new(1, 99),
            },
        }));
        assert!(q.push_new(make_item(2, 50, 1200, b"d2")));
        assert_invariants(&q);

        let (idx, mut item) = q.checkout_next_for_dst(&alias_key).unwrap();
        assert_eq!(item.deadline_ms, 1100);
        item.waiting_on = loc_key.clone();
        q.rehold_checked_out(idx, item, false);
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), Some(1100));
        assert!(q.checkout_next_for_dst(&alias_key).is_none());

        let (idx2, item2) = q.checkout_next_for_dst(&loc_key).unwrap();
        assert_eq!(item2.frame.payload, b"q1");
        assert_eq!(item2.deadline_ms, 1100);
        q.finish_checked_out(idx2);
        assert_invariants(&q);
        assert_eq!(q.earliest_deadline_ms(), Some(1200));
    }
}
