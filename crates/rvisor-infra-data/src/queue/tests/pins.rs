use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rvisor_blob::{BlobId, MemoryStore};

use super::super::QueueObject;
use super::{Fixture, MonotonicExpired};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::proto::{BinReader, BinWriter};
use crate::util::{Clock, ManualClock};

#[test]
fn a_refused_pinned_delivery_expires_at_release() {
    for rewind in [false, true] {
        let f = Fixture::new(false, 1000);
        f.put_with_wait(b"only", 15);
        let dids = f.get(1);
        let pin = f.queue.peek_ack_seqs(&dids, &f.clock);
        assert_eq!(pin.seqs(), &[0]);
        f.queue.give_back_refused(&dids, f.clock.now_unix_ms());
        f.clock.advance_ms(50);
        if rewind {
            // A nack has already observed the later time.
            f.queue.nack(&[], f.clock.now_unix_ms());
            f.clock.set_ms(1000);
        }
        drop(pin);
        let stats = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!(
            (
                stats.queued,
                stats.in_flight,
                stats.total_expired,
                stats.total_redelivered
            ),
            (0, 0, 1, 0),
            "rewind={rewind}"
        );
    }
}

#[test]
fn a_refused_pinned_delivery_follows_the_ack_outcome() {
    for commit in [false, true] {
        let f = Fixture::new(false, 1000);
        f.put(b"first");
        f.put(b"second");
        f.put(b"accepted");
        let dids = f.get(3);
        let pin = f.queue.peek_ack_seqs(&dids, &f.clock);
        assert_eq!(pin.seqs(), &[0, 1, 2]);
        f.queue.give_back_refused(&dids[..2], f.clock.now_unix_ms());
        assert_eq!(f.queue.nack(&dids, f.clock.now_unix_ms()), 0);
        let held = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!((held.queued, held.in_flight), (0, 3));
        if commit {
            assert_eq!(f.queue.commit_ack_dids_and_seqs(pin), 3);
        } else {
            drop(pin);
        }
        let stats = f.queue.stats(f.clock.now_unix_ms());
        if commit {
            assert_eq!(
                (stats.in_flight, stats.total_acked, stats.total_redelivered),
                (0, 3, 0)
            );
        } else {
            assert_eq!(
                (stats.in_flight, stats.total_acked, stats.total_redelivered),
                (1, 0, 2)
            );
            let retry = f.get_decoded(3, false);
            assert_eq!(retry.iter().map(|item| item.1).collect::<Vec<_>>(), [0, 1]);
        }
        assert!(f.get(1).is_empty());
    }
}

#[test]
fn replay_of_a_pinned_seq_unpins_it() {
    // A deposed leader applies the new leader's record while its own fast-path get still
    // holds the pin on the same message.
    for expire in [false, true] {
        let f = Fixture::new(true, 1_000);
        f.put(b"m0");
        f.put(b"m1");
        let mut out = BinWriter::new();
        let pin = f
            .queue
            .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
            .unwrap();
        assert_eq!(pin.seqs(), &[0]);
        if expire {
            f.queue.replay_expire_seqs(&[0]);
        } else {
            f.queue.replay_ack_seqs(&[0]);
        }
        let st = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!(
            (st.queued, st.total_acked, st.total_expired),
            (1, u64::from(!expire), u64::from(expire))
        );
        let got = f.get_decoded(1, true);
        assert_eq!(got.len(), 1, "the live message behind it is delivered");
        assert_eq!(got[0].1, 1);
        drop(pin);
        let st = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!((st.queued, st.in_flight), (0, 0));
        assert!(f.get_decoded(1, true).is_empty());
    }
}

#[test]
fn fast_path_peek_not_expired_by_stats_during_wal_commit() {
    let f = Fixture::new(true, 1_000);
    let sm = Fixture::new(true, 0);
    let mut mono = MonotonicExpired::new();

    let (seq0, exp0) = f.queue.reserve_put(1, 100, f.clock.now_unix_ms());
    f.queue
        .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
    sm.queue
        .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
    let st = mono.sample(&f);
    assert_eq!((st.queued, st.total_expired), (1, 0));

    // Durable fast-path QueueGet peeks & pins seq=0 at t=1_050 (before 1_100) and encodes into `out`.
    f.clock.set_ms(1_050);
    let mut out = BinWriter::new();
    let fast_pin = f
        .queue
        .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
        .unwrap();
    assert_eq!(fast_pin.seqs(), &[0]);

    // While WAL commit is in flight, clock passes 1_100 and stats() runs.
    f.clock.set_ms(1_200);
    let st_mid = mono.sample(&f);
    assert_eq!(
        st_mid.total_expired, 0,
        "peeked message must not expire while its WAL ack is committing"
    );

    // WAL_CMD_QUEUE_ACK_SEQS([0]) commits on both SM and leader.
    sm.queue.replay_ack_seqs(fast_pin.seqs());
    f.queue.commit_fast_path_pop(fast_pin);
    let st_leader = mono.sample(&f);
    let st_sm = sm.queue.stats(0);
    assert_eq!(
        (
            st_leader.queued,
            st_leader.in_flight,
            st_leader.total_acked,
            st_leader.total_expired
        ),
        (0, 0, 1, 0)
    );
    assert_eq!(
        (
            st_sm.queued,
            st_sm.in_flight,
            st_sm.total_acked,
            st_sm.total_expired
        ),
        (0, 0, 1, 0)
    );
}

#[test]
fn durable_ack_delivery_not_expired_when_lease_and_wait_elapse_during_wal_commit() {
    let f = Fixture::new(false, 1_000);
    let sm = Fixture::new(false, 0);
    let mut mono = MonotonicExpired::new();

    let (seq0, exp0) = f.queue.reserve_put(1, 100, f.clock.now_unix_ms());
    f.queue
        .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
    sm.queue
        .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
    let _ = mono.sample(&f);

    // Claim seq=0 at t=1_000 with 500ms visibility (expires at 1_500); wait expires at 1_100.
    let items = f.get_decoded_vis(1, 500, false);
    assert_eq!(items.len(), 1);
    let did = items[0].0;
    let _ = mono.sample(&f);

    // At t=1_450, durable QueueAck peeks & pins did.
    f.clock.set_ms(1_450);
    let ack_pin = f.queue.peek_ack_seqs(&[did], &f.clock);
    assert_eq!(ack_pin.seqs(), &[0]);

    // While WAL commit runs, clock advances past both wait (1_100) and visibility (1_500).
    f.clock.set_ms(1_600);
    let st_mid = mono.sample(&f);
    assert_eq!(
        st_mid.total_expired, 0,
        "in-flight delivery must not expire while its durable WAL ack is committing"
    );
    assert_eq!(st_mid.in_flight, 1);

    // WAL_CMD_QUEUE_ACK_SEQS([0]) commits on both SM and leader.
    sm.queue.replay_ack_seqs(ack_pin.seqs());
    let acked = f.queue.commit_ack_dids_and_seqs(ack_pin);
    assert_eq!(acked, 1);
    let st_leader = mono.sample(&f);
    let st_sm = sm.queue.stats(0);
    assert_eq!(
        (
            st_leader.queued,
            st_leader.in_flight,
            st_leader.total_acked,
            st_leader.total_expired
        ),
        (0, 0, 1, 0)
    );
    assert_eq!(
        (
            st_sm.queued,
            st_sm.in_flight,
            st_sm.total_acked,
            st_sm.total_expired
        ),
        (0, 0, 1, 0)
    );
}

#[test]
fn durable_ack_racing_visibility_timeout_and_redelivery_keeps_leader_and_sm_identical() {
    let f = Fixture::new(false, 1_000);
    let sm = Fixture::new(false, 0);
    let mut mono = MonotonicExpired::new();

    // 1. Put seq=0 with max_wait_ms=500 (expire_at_ms=1_500) on both leader and SM.
    let (seq0, exp0) = f.queue.reserve_put(1, 500, f.clock.now_unix_ms());
    f.queue
        .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
    sm.queue
        .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
    let _ = mono.sample(&f);

    // 2. Consumer A claims seq=0 at t=1_000 with visibility_timeout_ms=100 (expires at 1_100).
    let items_a = f.get_decoded_vis(1, 100, false);
    assert_eq!(items_a.len(), 1);
    let did_a = items_a[0].0;
    let _ = mono.sample(&f);

    // 3. At t=1_099, Consumer A begins durable QueueAck([did_a]).
    f.clock.set_ms(1_099);
    let ack_pin = f.queue.peek_ack_seqs(&[did_a], &f.clock);
    assert_eq!(ack_pin.seqs(), &[0]);

    // 4. At t=1_105 (while WAL ack is in flight), Consumer B tries to QueueGet.
    f.clock.set_ms(1_105);
    let items_b = f.get_decoded_vis(1, 500, false);
    let _ = mono.sample(&f);
    assert!(
        items_b.is_empty(),
        "delivery with durable ack in flight must not time out and redeliver"
    );

    // 5. At t=1_120, WAL_CMD_QUEUE_ACK_SEQS([0]) commits on both SM and leader.
    f.clock.set_ms(1_120);
    sm.queue.replay_ack_seqs(ack_pin.seqs());
    let acked = f.queue.commit_ack_dids_and_seqs(ack_pin);
    assert_eq!(acked, 1);
    let _ = mono.sample(&f);

    // 6. At t=1_600, tick/expire and flush any pending expired seqs to both SM and leader.
    f.clock.set_ms(1_600);
    f.queue.tick(f.clock.now_unix_ms());
    let pending = f.queue.peek_pending_expired_seqs(10, &[]);
    if !pending.is_empty() {
        sm.queue.replay_expire_seqs(&pending);
        f.queue.commit_expire_seqs(&pending);
    }

    let st_leader = mono.sample(&f);
    let st_sm = sm.queue.stats(0);
    assert_eq!(
        (
            st_leader.queued,
            st_leader.in_flight,
            st_leader.total_acked,
            st_leader.total_expired
        ),
        (0, 0, 1, 0)
    );
    assert_eq!(
        (
            st_sm.queued,
            st_sm.in_flight,
            st_sm.total_acked,
            st_sm.total_expired
        ),
        (0, 0, 1, 0)
    );
}

#[test]
fn explicit_nack_during_durable_ack_commit_is_skipped_and_keeps_leader_and_sm_consistent() {
    for &(nack_time_ms, label) in &[
        (1_050u64, "before wait expiry"),
        (1_600u64, "after wait expiry"),
    ] {
        let f = Fixture::new(false, 1_000);
        let sm = Fixture::new(false, 0);
        let mut mono = MonotonicExpired::new();

        let (seq0, exp0) = f.queue.reserve_put(1, 500, f.clock.now_unix_ms());
        f.queue
            .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
        sm.queue
            .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
        let _ = mono.sample(&f);

        let items = f.get_decoded_vis(1, 500, false);
        let did = items[0].0;
        let ack_pin = f.queue.peek_ack_seqs(&[did], &f.clock);
        assert_eq!(ack_pin.seqs(), &[0]);

        // Concurrent explicit nack while durable ack is committing.
        f.clock.set_ms(nack_time_ms);
        let requeued = f.queue.nack(&[did], f.clock.now_unix_ms());
        assert_eq!(requeued, 0, "pinned delivery must not be nacked ({label})");
        let st_mid = mono.sample(&f);
        assert_eq!(
            (
                st_mid.queued,
                st_mid.in_flight,
                st_mid.total_redelivered,
                st_mid.total_expired
            ),
            (0, 1, 0, 0),
            "{label}"
        );

        sm.queue.replay_ack_seqs(ack_pin.seqs());
        assert_eq!(f.queue.commit_ack_dids_and_seqs(ack_pin), 1);
        let st_leader = mono.sample(&f);
        let st_sm = sm.queue.stats(0);
        assert_eq!(
            (
                st_leader.queued,
                st_leader.in_flight,
                st_leader.total_acked,
                st_leader.total_expired
            ),
            (0, 0, 1, 0),
            "{label}"
        );
        assert_eq!(
            (
                st_sm.queued,
                st_sm.in_flight,
                st_sm.total_acked,
                st_sm.total_expired
            ),
            (0, 0, 1, 0),
            "{label}"
        );
    }
}

#[test]
fn pin_drop_on_failed_wal_commit_restores_expiry_and_delivery_automatically() {
    // 1. FastPathPin drop restores wait_expirations and allows subsequent expiry or delivery.
    {
        let f = Fixture::new(true, 1_000);
        let mut mono = MonotonicExpired::new();
        f.put_with_wait(b"m0", 100);
        f.put_with_wait(b"m1", 500);
        let mut out = BinWriter::new();
        let pin = f
            .queue
            .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
            .unwrap();
        assert_eq!(pin.seqs(), &[0]);

        // While pinned, concurrent get skips seq=0 and delivers seq=1; stats does not expire seq=0.
        let got = f.get_decoded(1, true);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, 1);
        f.clock.set_ms(1_200);
        assert_eq!(mono.sample(&f).total_expired, 0);

        // Simulate WAL failure by dropping `pin`: seq=0 is unpinned and re-indexed into wait_expirations.
        drop(pin);
        let st = mono.sample(&f);
        assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 1));
    }

    // 2. AckPin drop restores expirations and allows visibility timeout / nack / ack.
    {
        let f = Fixture::new(false, 1_000);
        let mut mono = MonotonicExpired::new();
        f.put_with_wait(b"m0", 100);
        let did = f.get_decoded_vis(1, 200, false)[0].0;
        let pin = f.queue.peek_ack_seqs(&[did], &f.clock);
        assert_eq!(pin.seqs(), &[0]);

        f.clock.set_ms(1_300);
        assert_eq!(mono.sample(&f).total_expired, 0);

        // Simulate WAL failure by dropping `pin`: visibility lease is re-indexed and expires on stats.
        drop(pin);
        let st = mono.sample(&f);
        assert_eq!(
            (st.queued, st.in_flight, st.total_acked, st.total_expired),
            (0, 0, 0, 1)
        );
    }
}

#[test]
fn commit_ack_removes_acknowledged_seq_present_under_another_delivery_id() {
    let f = Fixture::new(false, 1_000);
    f.put_with_wait(b"m0", 500);
    let did1 = f.get_decoded_vis(1, 100, false)[0].0;
    // Simulate redelivery to another consumer under did2 before a committed ack for (did1, seq=0).
    f.clock.set_ms(1_200);
    let did2 = f.get_decoded_vis(1, 500, false)[0].0;
    assert_ne!(did1, did2);

    let acked = {
        let mut g = f.queue.inner.lock().unwrap();
        QueueObject::commit_ack_dids_and_seqs_locked(&mut g, &[did1], &[0])
    };
    assert_eq!(acked, 1);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(
        (st.queued, st.in_flight, st.total_acked, st.total_expired),
        (0, 0, 1, 0)
    );
}

#[test]
fn replay_expire_seqs_deduplicates_pending_local_expiries_and_ignores_unknown_seqs() {
    let f = Fixture::new(false, 1_000);
    let mut mono = MonotonicExpired::new();
    // Put seq=0 (long wait), seq=1 (short wait, middle -> stays tombstoned), seq=2 (short wait, drained after seq=0?),
    // and seq=3 (long wait).
    let (s0, e0) = f.queue.reserve_put(1, 50, f.clock.now_unix_ms());
    f.queue.commit_put_batch(
        s0,
        e0,
        vec![StoredValue::from_slice(b"front-exp")],
        &f.clock,
    );
    let (s1, e1) = f.queue.reserve_put(1, 10_000, f.clock.now_unix_ms());
    f.queue.commit_put_batch(
        s1,
        e1,
        vec![StoredValue::from_slice(b"live-head")],
        &f.clock,
    );
    let (s2, e2) = f.queue.reserve_put(1, 50, f.clock.now_unix_ms());
    f.queue
        .commit_put_batch(s2, e2, vec![StoredValue::from_slice(b"mid-exp")], &f.clock);
    let (s3, e3) = f.queue.reserve_put(1, 10_000, f.clock.now_unix_ms());
    f.queue.commit_put_batch(
        s3,
        e3,
        vec![StoredValue::from_slice(b"live-tail")],
        &f.clock,
    );

    // Advance to t=1_100: seq=0 expires and is drained from front; seq=2 expires and stays tombstoned in ready.
    f.clock.set_ms(1_100);
    let st = mono.sample(&f);
    assert_eq!((st.queued, st.total_expired), (2, 2));
    assert_eq!(f.queue.peek_pending_expired_seqs(10, &[]), vec![0, 2]);

    // Replaying WAL_CMD_QUEUE_EXPIRE_SEQS for:
    // - seq=0 (already locally expired & drained, in pending set) -> cleared, NOT double-counted
    // - seq=2 (already locally expired & tombstoned in ready, in pending set) -> removed, NOT double-counted
    // - seq=3 (still live in ready) -> removed and counted (+1)
    // - seq=999 (unknown / non-durable put never in WAL) -> ignored
    f.queue.replay_expire_seqs(&[0, 2, 3, 999]);
    assert!(!f.queue.has_pending_expired_seqs());
    let st = mono.sample(&f);
    assert_eq!((st.queued, st.total_expired), (1, 3));
}

struct OnReadBlobStore {
    inner: MemoryStore,
    on_read: Box<dyn Fn() + Send + Sync>,
}

impl rvisor_blob::BlobStore for OnReadBlobStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        (self.on_read)();
        self.inner.get(id)
    }

    fn get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.inner.get_range(id, offset, len)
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
fn closed_fast_path_peek_leaves_ready_items_unpinned() {
    let f = Fixture::new(true, 1000);
    f.put(b"ready");
    f.queue.close_and_wake();
    let mut out = BinWriter::new();
    let pin = f
        .queue
        .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
        .unwrap();
    assert!(pin.is_empty(), "selected {:?}", pin.seqs());
    assert!(out.as_slice().is_empty());
    assert_eq!(f.queue.stats(f.clock.now_unix_ms()).queued, 1);
}

#[test]
fn fast_path_peek_closed_during_spill_resolution_pins_nothing() {
    let clock = ManualClock::new(1000);
    let queue = Arc::new(QueueObject::new(true, 500, 0));
    let closing = queue.clone();
    let store = OnReadBlobStore {
        inner: MemoryStore::new(),
        on_read: Box::new(move || closing.close_and_wake()),
    };
    let spiller = BlobSpiller::new(Arc::new(store), 8);
    let item = spiller.store_slice(&[7; 32]).unwrap();
    assert!(item.is_spilled());
    queue.put_batch(vec![item], 0, &clock);
    let mut out = BinWriter::new();
    let pin = queue
        .peek_fast_path_into_writer(1, &clock, &spiller, &mut out)
        .unwrap();
    assert!(queue.is_closed());
    assert!(pin.is_empty(), "selected {:?}", pin.seqs());
    assert!(out.as_slice().is_empty());
    assert_eq!(queue.stats(clock.now_unix_ms()).queued, 1);
}

#[test]
fn fast_path_peek_rechecks_expiry_after_resolving_spilled_blobs() {
    let clock = Arc::new(ManualClock::new(1_000));
    let store = crate::test_support::advancing_blob_store(&clock, 200);
    let spiller = BlobSpiller::new(store, 8);
    let queue = QueueObject::new(true, 500, 0);

    let v0 = spiller.store_slice(&[b'A'; 32]).unwrap();
    let v1 = spiller.store_slice(&[b'B'; 32]).unwrap();
    assert!(v0.is_spilled() && v1.is_spilled());

    let (s0, e0) = queue.reserve_put(1, 100, clock.now_unix_ms()); // expires at 1_100
    queue.commit_put_batch(s0, e0, vec![v0], clock.as_ref());
    let (s1, e1) = queue.reserve_put(1, 2_000, clock.now_unix_ms()); // expires at 3_000
    queue.commit_put_batch(s1, e1, vec![v1], clock.as_ref());

    // At t=1_000 both are live, but resolving spilled blobs advances clock past 1_100.
    // Re-checking after blob resolution must expire seq=0 and return only seq=1.
    let mut out = BinWriter::new();
    let mut swept = false;
    let pin = queue
        .peek_fast_path_tracking_sweep(2, 0, clock.as_ref(), &spiller, &mut out, &mut swept)
        .unwrap();
    assert!(swept);
    assert_eq!(pin.seqs(), &[1]);

    let mut r = BinReader::new(out.as_slice());
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u64().unwrap(), 0);
    assert_eq!(r.read_u64().unwrap(), 1);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_bytes_vec().unwrap(), vec![b'B'; 32]);
    r.finish().unwrap();

    queue.commit_fast_path_pop(pin);
    let st = queue.stats(clock.now_unix_ms());
    assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 1));

    let leased = QueueObject::new(false, 500, 0);
    let payload = spiller.store_slice(&[b'C'; 32]).unwrap();
    let (seq, expiry) = leased.reserve_put(1, 100, clock.now_unix_ms());
    leased.commit_put_batch(seq, expiry, vec![payload], clock.as_ref());
    swept = false;
    out.clear();
    let ids = leased
        .get_tracking_sweep(
            "reader",
            1,
            0,
            0,
            500,
            false,
            clock.as_ref(),
            &spiller,
            &AtomicBool::new(false),
            None,
            &mut out,
            &mut swept,
        )
        .unwrap();
    assert!(swept && ids.is_empty());
    assert_eq!(out.as_slice(), 0u32.to_le_bytes());
}
