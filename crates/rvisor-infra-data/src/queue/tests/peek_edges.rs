use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rvisor_blob::{BlobId, MemoryStore};

use super::super::{PEEK_INDEX_IDLE_MS, PEEK_MAX_SCAN_STEPS, QueueObject};
use super::{Fixture, assert_queue_invariants, brute_force_peek, decode_peek_resp, walk_peek_all};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinReader, BinWriter, MAX_DATA_FRAME_LEN};
use crate::util::{Clock, ManualClock};

fn peek_fixture(puts: usize, gets: u32) -> (QueueObject, ManualClock, BlobSpiller, Vec<u64>) {
    let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 1 << 20);
    let clock = ManualClock::new(100_000);
    let queue = QueueObject::new(false, 600_000, 0);
    let batch: Vec<StoredValue> = (0..puts)
        .map(|i| StoredValue::from_owned(format!("m-{i}").into_bytes()))
        .collect();
    queue.put_batch(batch, 0, &clock);
    let dids = peek_fixture_get(&queue, &clock, &spiller, gets);
    (queue, clock, spiller, dids)
}

fn peek_fixture_get(
    queue: &QueueObject,
    clock: &ManualClock,
    spiller: &BlobSpiller,
    max_items: u32,
) -> Vec<u64> {
    if max_items == 0 {
        return Vec::new();
    }
    queue
        .get_into_writer(
            "c",
            max_items,
            0,
            600_000,
            false,
            clock,
            spiller,
            &AtomicBool::new(false),
            None,
            &mut BinWriter::new(),
        )
        .unwrap()
}

#[test]
fn queue_peek_unindexed_in_flight_pages_are_done_only_on_the_last() {
    let (queue, clock, spiller, _dids) = peek_fixture(10, 10);
    let mut after = None;
    let mut seqs = Vec::new();
    let mut dones = Vec::new();
    loop {
        let mut out = BinWriter::new();
        queue
            .peek_into_writer(after, 3, 0, clock.now_unix_ms(), true, &spiller, &mut out)
            .unwrap();
        let page = decode_peek_resp(out.as_slice());
        assert_eq!((page.queued, page.in_flight), (0, 10));
        seqs.extend(page.entries.iter().map(|e| e.seq));
        dones.push(page.done);
        after = page.entries.last().map(|e| e.seq);
        if page.done {
            break;
        }
    }
    assert_eq!(seqs, (0..10).collect::<Vec<u64>>());
    assert_eq!(dones, [false, false, false, true]);
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());
}

#[test]
fn queue_peek_restore_snapshot_drops_a_live_in_flight_index() {
    let (queue, clock, spiller, _dids) = peek_fixture(300, 300);
    walk_peek_all(&queue, clock.now_unix_ms(), 50, 0, &spiller);
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

    let mut snap = BinWriter::new();
    queue.encode_snapshot(&spiller, &mut snap).unwrap();
    queue
        .restore_snapshot(
            &spiller,
            &mut BinReader::new(snap.as_slice()),
            clock.now_unix_ms(),
        )
        .unwrap();
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());

    // Fewer claims than the index threshold: a page must not read a stale index.
    peek_fixture_get(&queue, &clock, &spiller, 100);
    let (pq, pi, got) = walk_peek_all(&queue, clock.now_unix_ms(), 37, 0, &spiller);
    let (eq, ei, want) = brute_force_peek(&queue, clock.now_unix_ms(), 0, &spiller);
    assert_eq!((pq, pi), (eq, ei));
    assert_eq!(got, want);
    assert_eq!(got.len(), 300);
    assert_queue_invariants(&queue);
}

#[test]
fn queue_peek_idle_index_is_dropped_by_a_get_without_ticks() {
    // Inline bodies and spilled ones are claimed on different paths of a get.
    for spilled in [false, true] {
        let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 32);
        let clock = ManualClock::new(100_000);
        let queue = QueueObject::new(false, 600_000, 0);
        let body = vec![7u8; if spilled { 128 } else { 8 }];
        let batch: Vec<StoredValue> = (0..400)
            .map(|_| spiller.store_slice(&body).unwrap())
            .collect();
        assert_eq!(batch[0].is_spilled(), spilled);
        queue.put_batch(batch, 0, &clock);
        peek_fixture_get(&queue, &clock, &spiller, 300);
        walk_peek_all(&queue, clock.now_unix_ms(), 50, 0, &spiller);
        let has_index = || queue.inner.lock().unwrap().in_flight_by_seq.is_some();
        assert!(has_index());

        clock.set_ms(100_000 + PEEK_INDEX_IDLE_MS - 1);
        peek_fixture_get(&queue, &clock, &spiller, 1);
        assert!(has_index(), "spilled={spilled}");
        assert_queue_invariants(&queue);

        clock.set_ms(100_000 + PEEK_INDEX_IDLE_MS);
        peek_fixture_get(&queue, &clock, &spiller, 1);
        assert!(!has_index(), "spilled={spilled}");
        assert_queue_invariants(&queue);
    }
}

#[test]
fn queue_peek_redelivery_below_the_front_keeps_ready_ascending() {
    let (queue, clock, spiller, dids) = peek_fixture(10, 4);
    let front_unsorted = || queue.inner.lock().unwrap().front_unsorted;
    let now = clock.now_unix_ms();

    // seq 1 returns below the front (seq 4): still ascending.
    queue.nack(&dids[1..2], now);
    assert_eq!(front_unsorted(), 0);
    // seq 3 returns above seq 1: one entry out of order.
    queue.nack(&dids[3..4], now);
    assert_eq!(front_unsorted(), 1);
    // With an unsorted front, every entry pushed to the front counts.
    queue.nack(&dids[0..1], now);
    assert_eq!(front_unsorted(), 2);
    assert_queue_invariants(&queue);

    let (pq, pi, got) = walk_peek_all(&queue, now, 2, 0, &spiller);
    let (eq, ei, want) = brute_force_peek(&queue, now, 0, &spiller);
    assert_eq!((pq, pi), (eq, ei));
    assert_eq!(got, want);
    assert_eq!(
        got.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (0..10).collect::<Vec<u64>>()
    );

    // A whole batch returned at once goes back highest seq first and stays ascending.
    let (queue, clock, _spiller, dids) = peek_fixture(10, 10);
    queue.nack(&dids, clock.now_unix_ms());
    assert_eq!(queue.inner.lock().unwrap().front_unsorted, 0);
    assert_queue_invariants(&queue);
}

#[test]
fn queue_peek_last_peek_time_only_moves_forward() {
    let store = Arc::new(MemoryStore::new());
    let spiller = BlobSpiller::new(store, 1 << 20);
    let clock = ManualClock::new(100_000);
    let queue = QueueObject::new(false, 600_000, 0);

    let batch: Vec<StoredValue> = (0..300)
        .map(|i| StoredValue::from_owned(format!("m-{i}").into_bytes()))
        .collect();
    queue.put_batch(batch, 0, &clock);
    let mut out = BinWriter::new();
    queue
        .get_into_writer(
            "c",
            300,
            0,
            600_000,
            false,
            &clock,
            &spiller,
            &AtomicBool::new(false),
            None,
            &mut out,
        )
        .unwrap();

    // Build index at t = 100_000.
    out.clear();
    queue
        .peek_into_writer(None, 10, 0, 100_000, true, &spiller, &mut out)
        .unwrap();
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

    // A concurrent peek carrying an earlier timestamp must not move last_peek_ms backwards.
    out.clear();
    queue
        .peek_into_writer(None, 10, 0, 50_000, true, &spiller, &mut out)
        .unwrap();

    // A tick at 100_000 (and up to 1 ms before timeout from 100_000) must NOT drop the index.
    queue.tick(100_000);
    assert!(
        queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
        "earlier peek timestamp must not cause immediate idle drop at 100_000"
    );
    queue.tick(100_000 + PEEK_INDEX_IDLE_MS - 1);
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

    queue.tick(100_000 + PEEK_INDEX_IDLE_MS);
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());
}

#[test]
fn queue_peek_mixed_durable_and_nondurable_put_race() {
    let f = Fixture::new(false, 10_000);
    // Seed initial ascending entries seq 0..10.
    for i in 0..10u32 {
        f.put(format!("init-{i}").as_bytes());
    }
    assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 0);

    // Durable producer reserves seq 10..13 while non-durable producer slips seq 13..15 in first.
    let (first_seq, expire_at_ms) = f.queue.reserve_put(3, 0, f.clock.now_unix_ms());
    assert_eq!(first_seq, 10);
    let nd_resp = f.queue.put_batch(
        vec![
            StoredValue::from_slice(b"nondur-13"),
            StoredValue::from_slice(b"nondur-14"),
        ],
        0,
        &f.clock,
    );
    assert_eq!((nd_resp.first_seq, nd_resp.last_seq), (13, 14));

    // Durable batch commits after the non-durable batch -> ready = [0..9, 13, 14, 10, 11, 12].
    let dur_resp = f.queue.commit_put_batch(
        first_seq,
        expire_at_ms,
        vec![
            StoredValue::from_slice(b"dur-10"),
            StoredValue::from_slice(b"dur-11"),
            StoredValue::from_slice(b"dur-12"),
        ],
        &f.clock,
    );
    assert_eq!((dur_resp.first_seq, dur_resp.last_seq), (10, 12));
    assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 12);
    assert_queue_invariants(&f.queue);

    // Subsequent puts append to the ascending suffix without growing front_unsorted.
    for i in 15..20u32 {
        f.put(format!("after-{i}").as_bytes());
    }
    assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 12);
    assert_queue_invariants(&f.queue);

    // Peeks at multiple page sizes return exact ascending seq 0..20.
    for lim in [1u32, 3, 7, 200] {
        let (pq, pi, got) = walk_peek_all(&f.queue, f.clock.now_unix_ms(), lim, 64, &f.spiller);
        let (eq, ei, want) = brute_force_peek(&f.queue, f.clock.now_unix_ms(), 64, &f.spiller);
        assert_eq!((pq, pi), (eq, ei));
        assert_eq!(got, want);
        let seqs: Vec<u64> = got.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (0..20u64).collect::<Vec<_>>());
    }

    // Draining the 12 pre-commit entries brings front_unsorted back down to 0.
    let mut drained = Vec::new();
    for expected_front in (0..12).rev() {
        let got = f.get_decoded(1, true);
        assert_eq!(got.len(), 1);
        drained.push(got[0].1);
        assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, expected_front);
        assert_queue_invariants(&f.queue);
        let (pq, pi, peeked) = walk_peek_all(&f.queue, f.clock.now_unix_ms(), 5, 64, &f.spiller);
        let (eq, ei, want) = brute_force_peek(&f.queue, f.clock.now_unix_ms(), 64, &f.spiller);
        assert_eq!((pq, pi), (eq, ei));
        assert_eq!(peeked, want);
    }
    assert_eq!(drained, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 13, 14]);
    assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 0);
}

#[test]
fn queue_peek_scan_cap_and_frame_budget_stop_early_with_done_false() {
    let f = Fixture::new(false, 10_000);
    // seq 0: live; seq 1..=50: expire at 10_100; seq 51..=52: live.
    f.put_with_wait(b"first-live", 10_000);
    for i in 1..=50u32 {
        f.put_with_wait(format!("exp-{i}").as_bytes(), 100);
    }
    f.put_with_wait(b"after-wall-1", 10_000);
    f.put_with_wait(b"after-wall-2", 10_000);

    // Advance past 10_100 WITHOUT sweeping.
    f.clock.set_ms(10_200);

    // First page with max_scan_steps = 12 picks seq=0, examines 11 dead entries, hits cap -> done=false.
    let mut out = BinWriter::new();
    f.queue
        .peek_with_limits(
            None,
            200,
            64,
            f.clock.now_unix_ms(),
            true,
            &f.spiller,
            MAX_DATA_FRAME_LEN as usize,
            12,
            &mut out,
        )
        .unwrap();
    let p1 = decode_peek_resp(out.as_slice());
    assert!(!p1.done, "hitting scan cap must return done=false");
    assert_eq!((p1.queued, p1.in_flight), (3, 0));
    assert_eq!(p1.entries.len(), 1);
    assert_eq!(p1.entries[0].seq, 0);

    // Second page starts at after_seq=Some(0), crosses the remaining dead wall in bounded lock
    // holds, and returns [51, 52] with done=true.
    out.clear();
    f.queue
        .peek_with_limits(
            Some(0),
            200,
            64,
            f.clock.now_unix_ms(),
            true,
            &f.spiller,
            MAX_DATA_FRAME_LEN as usize,
            12,
            &mut out,
        )
        .unwrap();
    let p2 = decode_peek_resp(out.as_slice());
    assert!(p2.done);
    assert_eq!((p2.queued, p2.in_flight), (3, 0));
    let seqs: Vec<u64> = p2.entries.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![51, 52]);

    // Peek must NOT have swept or changed total_expired.
    assert_eq!(f.queue.inner.lock().unwrap().total_expired, 0);

    // Tight frame budget stops after 1 item with done=false.
    // Header (21) + 1 entry (~54 + 12 = 66) = 87 bytes; budget 100 fits 1 item, not 2.
    out.clear();
    f.queue
        .peek_with_limits(
            Some(0),
            200,
            64,
            f.clock.now_unix_ms(),
            true,
            &f.spiller,
            100,
            PEEK_MAX_SCAN_STEPS,
            &mut out,
        )
        .unwrap();
    let pf = decode_peek_resp(out.as_slice());
    assert!(!pf.done, "hitting frame budget must return done=false");
    assert_eq!(pf.entries.len(), 1);
    assert_eq!(pf.entries[0].seq, 51);

    // Frame budget too small for even 1 entry returns InvalidFrame.
    out.clear();
    let err = f
        .queue
        .peek_with_limits(
            Some(0),
            200,
            64,
            f.clock.now_unix_ms(),
            true,
            &f.spiller,
            40,
            PEEK_MAX_SCAN_STEPS,
            &mut out,
        )
        .unwrap_err();
    assert!(matches!(err, DataError::InvalidFrame(_)));
}

struct CountingBlobStore {
    inner: MemoryStore,
    get_calls: std::sync::atomic::AtomicUsize,
    get_range_calls: std::sync::atomic::AtomicUsize,
    get_range_bytes: std::sync::atomic::AtomicUsize,
}

impl CountingBlobStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            get_calls: std::sync::atomic::AtomicUsize::new(0),
            get_range_calls: std::sync::atomic::AtomicUsize::new(0),
            get_range_bytes: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl rvisor_blob::BlobStore for CountingBlobStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.get_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.get(id)
    }

    fn get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.get_range_calls.fetch_add(1, Ordering::Relaxed);
        let out = self.inner.get_range(id, offset, len)?;
        self.get_range_bytes.fetch_add(out.len(), Ordering::Relaxed);
        Ok(out)
    }

    fn head(&self, id: &BlobId) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.inner.head(id)
    }

    fn delete(
        &self,
        id: &BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn queue_peek_spilled_reads_range_only_and_zero_preview_reads_nothing() {
    let store = Arc::new(CountingBlobStore::new());
    let spiller = BlobSpiller::new(store.clone(), 64);
    let clock = ManualClock::new(1_000);
    let queue = QueueObject::new(false, 500, 0);

    let body: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
    let sv = spiller.store_slice(&body).unwrap();
    assert!(sv.is_spilled());
    queue.put_batch(vec![sv], 0, &clock);

    // preview_bytes = 0 must not call get or get_range at all.
    let mut out = BinWriter::new();
    queue
        .peek_into_writer(None, 10, 0, clock.now_unix_ms(), true, &spiller, &mut out)
        .unwrap();
    let p0 = decode_peek_resp(out.as_slice());
    assert_eq!(p0.entries.len(), 1);
    assert_eq!(p0.entries[0].body_len, 8192);
    assert!(p0.entries[0].preview.is_empty());
    assert_eq!(store.get_calls.load(Ordering::Relaxed), 0);
    assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 0);

    // preview_bytes = 128 calls get_range once for 128 bytes, never full get.
    out.clear();
    queue
        .peek_into_writer(None, 10, 128, clock.now_unix_ms(), true, &spiller, &mut out)
        .unwrap();
    let p128 = decode_peek_resp(out.as_slice());
    assert_eq!(p128.entries[0].body_len, 8192);
    assert_eq!(p128.entries[0].preview, &body[..128]);
    assert_eq!(store.get_calls.load(Ordering::Relaxed), 0);
    assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 1);
    assert_eq!(store.get_range_bytes.load(Ordering::Relaxed), 128);
}
