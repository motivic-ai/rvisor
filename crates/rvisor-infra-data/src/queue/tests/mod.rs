mod expiry;
mod peek_core;
mod peek_edges;
mod pins;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rvisor_blob::MemoryStore;

use super::{QueueObject, waited_ms};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::proto::{BinReader, BinWriter, QueuePeekState, QueuePutResp, QueueStatsResp};
use crate::util::{Clock, ManualClock};

struct Fixture {
    queue: QueueObject,
    clock: ManualClock,
    spiller: BlobSpiller,
}

impl Fixture {
    fn new(single_reader: bool, start_ms: u64) -> Self {
        Self {
            queue: QueueObject::new(single_reader, 500, 0),
            clock: ManualClock::new(start_ms),
            spiller: BlobSpiller::new(Arc::new(MemoryStore::new()), 1 << 20),
        }
    }

    fn put(&self, payload: &[u8]) -> QueuePutResp {
        self.put_with_wait(payload, 0)
    }

    fn put_with_wait(&self, payload: &[u8], max_wait_ms: u64) -> QueuePutResp {
        self.queue.put_batch(
            vec![StoredValue::from_slice(payload)],
            max_wait_ms,
            &self.clock,
        )
    }

    fn get(&self, max_items: u32) -> Vec<u64> {
        let mut out = BinWriter::new();
        self.queue
            .get_into_writer(
                "c",
                max_items,
                0,
                0,
                false,
                &self.clock,
                &self.spiller,
                &AtomicBool::new(false),
                None,
                &mut out,
            )
            .unwrap()
    }

    fn get_decoded(&self, max_items: u32, auto_ack: bool) -> Vec<(u64, u64, u32, Vec<u8>)> {
        self.get_decoded_vis(max_items, 0, auto_ack)
    }

    fn get_decoded_vis(
        &self,
        max_items: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
    ) -> Vec<(u64, u64, u32, Vec<u8>)> {
        let mut out = BinWriter::new();
        self.queue
            .get_into_writer(
                "c",
                max_items,
                0,
                visibility_timeout_ms,
                auto_ack,
                &self.clock,
                &self.spiller,
                &AtomicBool::new(false),
                None,
                &mut out,
            )
            .unwrap();
        let mut r = BinReader::new(out.as_slice());
        let count = r.read_u32().unwrap();
        let mut items = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let did = r.read_u64().unwrap();
            let seq = r.read_u64().unwrap();
            let attempts = r.read_u32().unwrap();
            let payload = r.read_bytes_vec().unwrap();
            items.push((did, seq, attempts, payload));
        }
        items
    }

    fn age_ms(&self) -> Option<u64> {
        self.queue
            .stats(self.clock.now_unix_ms())
            .oldest_queued_age
            .map(|age| age.as_millis() as u64)
    }
}

struct MonotonicExpired {
    max_seen: u64,
}

impl MonotonicExpired {
    fn new() -> Self {
        Self { max_seen: 0 }
    }

    fn sample(&mut self, f: &Fixture) -> QueueStatsResp {
        let st = f.queue.stats(f.clock.now_unix_ms());
        assert!(
            st.total_expired >= self.max_seen,
            "total_expired decreased from {} to {}",
            self.max_seen,
            st.total_expired
        );
        self.max_seen = st.total_expired;
        st
    }
}

fn decode_peek_resp(buf: &[u8]) -> crate::proto::QueuePeekResp {
    let mut r = BinReader::new(buf);
    let done = r.read_bool_u8("done").unwrap();
    let queued = r.read_u64().unwrap();
    let in_flight = r.read_u64().unwrap();
    let count = r.read_checked_count(46).unwrap();
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let seq = r.read_u64().unwrap();
        let state = QueuePeekState::from_u8(r.read_u8().unwrap()).unwrap();
        let attempts = r.read_u32().unwrap();
        let age_ms = r.read_opt_u64().unwrap();
        let expire_at_ms = r.read_u64().unwrap();
        let visible_at_ms = r.read_u64().unwrap();
        let consumer_id = r.read_string().unwrap();
        let body_len = r.read_u64().unwrap();
        let preview = r.read_bytes_vec().unwrap();
        entries.push(crate::proto::QueuePeekEntry {
            seq,
            state,
            attempts,
            age_ms,
            expire_at_ms,
            visible_at_ms,
            consumer_id,
            body_len,
            preview,
        });
    }
    r.finish().unwrap();
    crate::proto::QueuePeekResp {
        done,
        queued,
        in_flight,
        entries,
    }
}

fn assert_queue_invariants(queue: &QueueObject) {
    let g = queue.inner.lock().unwrap();
    assert!(
        g.front_unsorted <= g.ready.len(),
        "front_unsorted {} > ready.len() {}",
        g.front_unsorted,
        g.ready.len()
    );
    // Suffix ready[front_unsorted..] must be strictly ascending in seq.
    for i in g.front_unsorted..g.ready.len().saturating_sub(1) {
        assert!(
            g.ready[i].seq < g.ready[i + 1].seq,
            "ready suffix not strictly ascending at {i}: {} >= {} (front_unsorted={})",
            g.ready[i].seq,
            g.ready[i + 1].seq,
            g.front_unsorted
        );
    }
    // Recompute in_flight_by_seq from scratch and compare if present.
    if let Some(ref map) = g.in_flight_by_seq {
        assert!(
            !g.in_flight.is_empty(),
            "in_flight_by_seq present when in_flight empty"
        );
        let mut expected = BTreeMap::new();
        for (&did, inf) in &g.in_flight {
            let prev = expected.insert(inf.entry.seq, did);
            assert!(
                prev.is_none(),
                "duplicate seq {} in in_flight",
                inf.entry.seq
            );
        }
        assert_eq!(
            map, &expected,
            "in_flight_by_seq diverged from recomputation"
        );
    }
}

fn brute_force_peek(
    queue: &QueueObject,
    now_ms: u64,
    preview_cap: usize,
    spiller: &BlobSpiller,
) -> (u64, u64, Vec<crate::proto::QueuePeekEntry>) {
    let g = queue.inner.lock().unwrap();
    let eff_now = g.max_reaped_ms.max(now_ms);
    let mut queued = 0u64;
    let mut in_flight = 0u64;
    let mut items = Vec::new();
    for e in &g.ready {
        if g.tombstones.contains(&e.seq) {
            continue;
        }
        if e.expire_at_ms != 0 && e.expire_at_ms <= eff_now && !g.pinned_ready_seqs.contains(&e.seq)
        {
            continue;
        }
        queued += 1;
        let full = spiller.resolve_to_vec(&e.payload).unwrap();
        let take = preview_cap.min(full.len());
        items.push(crate::proto::QueuePeekEntry {
            seq: e.seq,
            state: QueuePeekState::Waiting,
            attempts: e.attempts,
            age_ms: Some(waited_ms(now_ms, e.put_stamp)),
            expire_at_ms: e.expire_at_ms,
            visible_at_ms: 0,
            consumer_id: String::new(),
            body_len: full.len() as u64,
            preview: full[..take].to_vec(),
        });
    }
    for (&did, inf) in &g.in_flight {
        let pinned = g.pinned_in_flight_dids.contains_key(&did);
        let (state, vis, cid) = if pinned || inf.expires_at_ms > now_ms {
            in_flight += 1;
            (
                QueuePeekState::InFlight,
                inf.expires_at_ms,
                inf.consumer_id.clone(),
            )
        } else if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now {
            continue;
        } else {
            queued += 1;
            (QueuePeekState::Waiting, 0, String::new())
        };
        let full = spiller.resolve_to_vec(&inf.entry.payload).unwrap();
        let take = preview_cap.min(full.len());
        items.push(crate::proto::QueuePeekEntry {
            seq: inf.entry.seq,
            state,
            attempts: inf.entry.attempts,
            age_ms: Some(waited_ms(now_ms, inf.entry.put_stamp)),
            expire_at_ms: inf.entry.expire_at_ms,
            visible_at_ms: vis,
            consumer_id: cid,
            body_len: full.len() as u64,
            preview: full[..take].to_vec(),
        });
    }
    items.sort_unstable_by_key(|e| e.seq);
    (queued, in_flight, items)
}

fn walk_peek_all(
    queue: &QueueObject,
    now_ms: u64,
    limit: u32,
    preview_bytes: u32,
    spiller: &BlobSpiller,
) -> (u64, u64, Vec<crate::proto::QueuePeekEntry>) {
    let mut after = None;
    let mut all = Vec::new();
    let mut first_counts = None;
    loop {
        let mut out = BinWriter::new();
        queue
            .peek_into_writer(after, limit, preview_bytes, now_ms, true, spiller, &mut out)
            .unwrap();
        let page = decode_peek_resp(out.as_slice());
        if let Some((q, inf)) = first_counts {
            assert_eq!((page.queued, page.in_flight), (q, inf));
        } else {
            first_counts = Some((page.queued, page.in_flight));
        }
        if let Some(last) = page.entries.last() {
            if let Some(prev) = after {
                assert!(
                    page.entries[0].seq > prev,
                    "cursor did not advance strictly"
                );
            }
            after = Some(last.seq);
        }
        all.extend(page.entries);
        if page.done {
            break;
        }
    }
    let (q, inf) = first_counts.unwrap();
    (q, inf, all)
}
