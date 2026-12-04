use std::collections::BinaryHeap;
use std::ops::Bound;

use super::{
    InFlightEntry, PEEK_INDEX_BUILD_THRESHOLD, PEEK_MAX_SCAN_STEPS, QueueEntry, QueueInner,
    QueueObject, waited_ms,
};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinWriter, MAX_DATA_FRAME_LEN, MAX_QUEUE_PEEK_LIMIT, MAX_QUEUE_PEEK_PREVIEW_BYTES,
    QueuePeekState,
};

impl QueueObject {
    /// Non-consuming paginated read of waiting and in-flight messages in ascending `seq` order
    /// strictly above `after_seq`.
    ///
    /// Never consumes, acknowledges, counts a delivery attempt, touches visibility timers, or
    /// sweeps/expires messages. Copies metadata and O(1) `StoredValue` handles under the queue
    /// lock, releases the lock, and reads any spilled body previews by range afterwards.
    #[allow(clippy::too_many_arguments)]
    pub fn peek_into_writer(
        &self,
        after_seq: Option<u64>,
        limit: u32,
        preview_bytes: u32,
        now_ms: u64,
        eval_clock_expiry: bool,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.peek_with_limits(
            after_seq,
            limit,
            preview_bytes,
            now_ms,
            eval_clock_expiry,
            spiller,
            MAX_DATA_FRAME_LEN as usize,
            PEEK_MAX_SCAN_STEPS,
            out,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn peek_with_limits(
        &self,
        after_seq: Option<u64>,
        limit: u32,
        preview_bytes: u32,
        now_ms: u64,
        eval_clock_expiry: bool,
        spiller: &BlobSpiller,
        frame_budget: usize,
        max_scan_steps: usize,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let lim = if limit == 0 {
            MAX_QUEUE_PEEK_LIMIT
        } else {
            limit.min(MAX_QUEUE_PEEK_LIMIT)
        } as usize;
        let preview_cap = preview_bytes.min(MAX_QUEUE_PEEK_PREVIEW_BYTES) as usize;
        let step_cap = max_scan_steps.max(1);

        struct PeekItem {
            seq: u64,
            state: QueuePeekState,
            attempts: u32,
            age_ms: Option<u64>,
            expire_at_ms: u64,
            visible_at_ms: u64,
            consumer_id: String,
            payload: StoredValue,
        }

        #[derive(Copy, Clone)]
        enum PeekSource {
            Suffix,
            Front,
            InFlight,
        }

        #[inline]
        fn push_smallest<T: Ord>(heap: &mut BinaryHeap<(u64, T)>, keep: usize, seq: u64, val: T) {
            if heap.len() < keep {
                heap.push((seq, val));
            } else if let Some(mut top) = heap.peek_mut()
                && seq < top.0
            {
                *top = (seq, val);
            }
        }

        enum InFlightStream<'a> {
            Empty,
            Small(std::iter::Peekable<std::vec::IntoIter<(u64, u64)>>),
            Indexed(std::iter::Peekable<std::collections::btree_map::Range<'a, u64, u64>>),
        }

        impl InFlightStream<'_> {
            #[inline]
            fn peek_seq(&mut self) -> Option<u64> {
                match self {
                    Self::Empty => None,
                    Self::Small(it) => it.peek().map(|&(seq, _)| seq),
                    Self::Indexed(it) => it.peek().map(|&(&seq, _)| seq),
                }
            }

            #[inline]
            fn next_did(&mut self) -> Option<(u64, u64)> {
                match self {
                    Self::Empty => None,
                    Self::Small(it) => it.next(),
                    Self::Indexed(it) => it.next().map(|(&seq, &did)| (seq, did)),
                }
            }
        }

        enum InFlightView {
            InFlight,
            Waiting,
            Expired,
        }

        #[inline]
        fn is_ready_entry_live(g: &QueueInner, entry: &QueueEntry, eff_now: Option<u64>) -> bool {
            if !g.tombstones.is_empty() && g.tombstones.contains(&entry.seq) {
                return false;
            }
            if let Some(eff_now) = eff_now
                && entry.expire_at_ms != 0
                && entry.expire_at_ms <= eff_now
                && (g.pinned_ready_seqs.is_empty() || !g.pinned_ready_seqs.contains(&entry.seq))
            {
                return false;
            }
            true
        }

        #[inline]
        fn classify_in_flight(
            g: &QueueInner,
            did: u64,
            inf: &InFlightEntry,
            now_ms: u64,
            eff_now: Option<u64>,
        ) -> InFlightView {
            let Some(eff_now) = eff_now else {
                return InFlightView::InFlight;
            };
            let pinned =
                !g.pinned_in_flight_dids.is_empty() && g.pinned_in_flight_dids.contains_key(&did);
            if pinned || inf.expires_at_ms > now_ms {
                InFlightView::InFlight
            } else if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now {
                InFlightView::Expired
            } else {
                InFlightView::Waiting
            }
        }

        let keep = lim + 1;
        let mut scan_after = after_seq;

        let (done, queued, in_flight, wire_bytes, selected) = loop {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.in_flight.len() > PEEK_INDEX_BUILD_THRESHOLD && g.in_flight_by_seq.is_none() {
                let mut pairs: Vec<(u64, u64)> = g
                    .in_flight
                    .iter()
                    .map(|(&did, inf)| (inf.entry.seq, did))
                    .collect();
                pairs.sort_unstable_by_key(|&(seq, _)| seq);
                g.in_flight_by_seq = Some(pairs.into_iter().collect());
            }
            if g.in_flight_by_seq.is_some() {
                g.last_peek_ms = g.last_peek_ms.max(now_ms);
            }

            let eff_now = eval_clock_expiry.then(|| g.max_reaped_ms.max(now_ms));

            let min_bound = match scan_after {
                None => Bound::Unbounded,
                Some(s) => Bound::Excluded(s),
            };

            // Stream 1: strictly ascending suffix `ready[front_unsorted..]`.
            let mut suffix_idx = match scan_after {
                None => g.front_unsorted,
                Some(after) => {
                    let mut lo = g.front_unsorted;
                    let mut hi = g.ready.len();
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        if g.ready[mid].seq <= after {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    lo
                }
            };

            // Stream 2: out-of-order front `ready[..front_unsorted]`, keeping the `limit + 1`
            // smallest live entries above `scan_after` so `done` stays exact.
            let mut front_stream = if g.front_unsorted == 0 {
                Vec::new().into_iter().peekable()
            } else {
                let mut heap = BinaryHeap::with_capacity(keep.min(g.front_unsorted));
                for (i, entry) in g.ready.iter().take(g.front_unsorted).enumerate() {
                    if scan_after.is_some_and(|a| entry.seq <= a) {
                        continue;
                    }
                    if is_ready_entry_live(&g, entry, eff_now) {
                        push_smallest(&mut heap, keep, entry.seq, i);
                    }
                }
                heap.into_sorted_vec().into_iter().peekable()
            };

            // Stream 3: `in_flight` entries (active leases and unswept expired leases).
            let mut inflight_stream = if g.in_flight.is_empty() {
                InFlightStream::Empty
            } else if let Some(ref map) = g.in_flight_by_seq {
                InFlightStream::Indexed(map.range((min_bound, Bound::Unbounded)).peekable())
            } else {
                let mut heap = BinaryHeap::with_capacity(keep.min(g.in_flight.len()));
                for (&did, inf) in &g.in_flight {
                    if scan_after.is_some_and(|a| inf.entry.seq <= a) {
                        continue;
                    }
                    if !matches!(
                        classify_in_flight(&g, did, inf, now_ms, eff_now),
                        InFlightView::Expired
                    ) {
                        push_smallest(&mut heap, keep, inf.entry.seq, did);
                    }
                }
                InFlightStream::Small(heap.into_sorted_vec().into_iter().peekable())
            };

            // Header: done(1) + queued(8) + in_flight(8) + count(4) = 21 bytes.
            let mut wire_bytes = 21usize;
            let mut selected: Vec<PeekItem> = Vec::with_capacity(lim.min(64));
            let mut steps = 0usize;
            let mut last_examined_seq: Option<u64> = None;
            let mut retry_after: Option<u64> = None;
            let done;

            loop {
                let s_suffix = (suffix_idx < g.ready.len()).then(|| g.ready[suffix_idx].seq);
                let s_front = front_stream.peek().map(|&(seq, _)| seq);
                let s_inflight = inflight_stream.peek_seq();

                let mut best: Option<(u64, PeekSource)> = None;
                if let Some(s) = s_suffix {
                    best = Some((s, PeekSource::Suffix));
                }
                if let Some(s) = s_front
                    && best.is_none_or(|(b, _)| s < b)
                {
                    best = Some((s, PeekSource::Front));
                }
                if let Some(s) = s_inflight
                    && best.is_none_or(|(b, _)| s < b)
                {
                    best = Some((s, PeekSource::InFlight));
                }

                let Some((seq, source)) = best else {
                    done = true;
                    break;
                };

                if steps >= step_cap {
                    if selected.is_empty() {
                        // Every candidate in `(scan_after, last_examined_seq]` was dead; release
                        // the lock and continue so the caller never receives an empty `done = 0`
                        // page with no cursor to advance to.
                        retry_after = last_examined_seq;
                    }
                    done = false;
                    break;
                }

                steps += 1;
                last_examined_seq = Some(seq);

                let (entry, state, visible_at_ms, consumer_id): (
                    &QueueEntry,
                    QueuePeekState,
                    u64,
                    &str,
                ) = match source {
                    PeekSource::Suffix => {
                        let e = &g.ready[suffix_idx];
                        suffix_idx += 1;
                        if !is_ready_entry_live(&g, e, eff_now) {
                            continue;
                        }
                        (e, QueuePeekState::Waiting, 0, "")
                    }
                    PeekSource::Front => {
                        let (_, idx) = front_stream.next().unwrap();
                        let e = &g.ready[idx];
                        debug_assert_eq!(e.seq, seq);
                        (e, QueuePeekState::Waiting, 0, "")
                    }
                    PeekSource::InFlight => {
                        let (_, did) = inflight_stream.next_did().unwrap();
                        let inf = g.in_flight.get(&did).expect("in_flight_by_seq consistent");
                        debug_assert_eq!(inf.entry.seq, seq);
                        match classify_in_flight(&g, did, inf, now_ms, eff_now) {
                            InFlightView::Expired => continue,
                            InFlightView::Waiting => (&inf.entry, QueuePeekState::Waiting, 0, ""),
                            InFlightView::InFlight => (
                                &inf.entry,
                                QueuePeekState::InFlight,
                                inf.expires_at_ms,
                                inf.consumer_id.as_str(),
                            ),
                        }
                    }
                };

                if selected.len() >= lim {
                    done = false;
                    break;
                }

                let age_ms = Some(waited_ms(now_ms, entry.put_stamp));
                let body_len = entry.payload.byte_len();
                let preview_len = preview_cap.min(body_len);
                let item_wire = 46usize
                    .saturating_add(if age_ms.is_some() { 8 } else { 0 })
                    .saturating_add(consumer_id.len())
                    .saturating_add(preview_len);
                if wire_bytes.saturating_add(item_wire) > frame_budget {
                    if selected.is_empty() {
                        return Err(DataError::InvalidFrame(format!(
                            "QueuePeek entry {} exceeds max frame size {frame_budget}",
                            entry.seq
                        )));
                    }
                    done = false;
                    break;
                }
                wire_bytes += item_wire;
                selected.push(PeekItem {
                    seq: entry.seq,
                    state,
                    attempts: entry.attempts,
                    age_ms,
                    expire_at_ms: entry.expire_at_ms,
                    visible_at_ms,
                    consumer_id: if consumer_id.is_empty() {
                        String::new()
                    } else {
                        consumer_id.to_owned()
                    },
                    payload: entry.payload.clone(),
                });
            }

            if let Some(next_after) = retry_after {
                drop(g);
                scan_after = Some(next_after);
                continue;
            }

            let (queued, in_flight) = g.readonly_counts(eval_clock_expiry.then_some(now_ms));
            break (done, queued, in_flight, wire_bytes, selected);
        };

        out.reserve(wire_bytes);
        out.write_u8(u8::from(done));
        out.write_u64(queued);
        out.write_u64(in_flight);
        out.write_u32(selected.len() as u32);
        for item in selected {
            out.write_u64(item.seq);
            out.write_u8(item.state as u8);
            out.write_u32(item.attempts);
            out.write_opt_u64(item.age_ms);
            out.write_u64(item.expire_at_ms);
            out.write_u64(item.visible_at_ms);
            out.write_str(&item.consumer_id);
            out.write_u64(item.payload.byte_len() as u64);
            spiller.write_preview_bytes(&item.payload, preview_cap, out)?;
        }
        Ok(())
    }
}
