use std::time::Duration;

use super::super::{PEEK_INDEX_BUILD_THRESHOLD, QueueEntry};
use super::{Fixture, MonotonicExpired, decode_peek_resp};
use crate::catalog::StoredValue;
use crate::proto::{BinReader, BinWriter};
use crate::util::Clock;

#[test]
fn put_stamp_fits_in_the_padding_queue_entry_already_had() {
    assert_eq!(
        size_of::<QueueEntry>(),
        size_of::<u64>() + size_of::<u64>() + size_of::<u64>() + size_of::<StoredValue>()
    );
}

#[test]
fn age_is_absent_unless_a_message_is_queued() {
    let f = Fixture::new(false, 10_000);
    assert_eq!(f.age_ms(), None);

    f.put(b"a");
    assert_eq!(f.age_ms(), Some(0));
    f.clock.advance_ms(250);
    assert_eq!(f.age_ms(), Some(250));

    let dids = f.get(1);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!((st.queued, st.in_flight), (0, 1));
    assert_eq!(st.oldest_queued_age, None);

    f.queue.ack(&dids);
    assert_eq!(f.age_ms(), None);
}

#[test]
fn age_follows_the_head_as_never_delivered_messages_leave() {
    let f = Fixture::new(true, 10_000);
    f.put(b"a");
    f.clock.advance_ms(400);
    f.put(b"b");
    f.clock.advance_ms(600);
    assert_eq!(f.age_ms(), Some(1_000));

    assert!(
        f.get(1).is_empty(),
        "single-reader fast path leaves nothing in flight"
    );
    assert_eq!(f.age_ms(), Some(600));

    f.get(1);
    assert_eq!(f.age_ms(), None);
}

#[test]
fn redelivered_message_has_waited_since_it_was_first_put() {
    let f = Fixture::new(false, 10_000);
    f.put(b"a");
    f.clock.advance_ms(400);
    f.put(b"b");
    f.clock.advance_ms(100);

    let a = f.get(1);
    f.clock.advance_ms(100);
    assert_eq!(
        f.age_ms(),
        Some(200),
        "a is in flight, b is the oldest queued"
    );

    assert_eq!(f.queue.nack(&a, f.clock.now_unix_ms()), 1);
    assert_eq!(f.age_ms(), Some(600), "a is back with its first put time");

    f.get(1);
    f.clock.advance_ms(499);
    assert_eq!(f.age_ms(), Some(699), "a is in flight again");
    f.clock.advance_ms(1);
    assert_eq!(
        f.age_ms(),
        Some(1_100),
        "a's visibility timeout returned it"
    );
}

#[test]
fn oldest_is_found_among_redelivered_messages_that_came_back_out_of_put_order() {
    let f = Fixture::new(false, 10_000);
    f.put(b"a");
    f.clock.advance_ms(100);
    f.put(b"b");
    f.clock.advance_ms(100);
    let a = f.get(1);
    let b = f.get(1);
    f.queue.nack(&a, f.clock.now_unix_ms());
    f.queue.nack(&b, f.clock.now_unix_ms());
    f.put(b"c");
    f.clock.advance_ms(800);

    // ready = [b, a, c]: the head is b, the oldest is a.
    assert_eq!(f.age_ms(), Some(1_000));
    f.get(1);
    assert_eq!(f.age_ms(), Some(1_000));
    f.get(1);
    assert_eq!(f.age_ms(), Some(800));
}

#[test]
fn age_never_exceeds_the_true_wait_when_the_clock_misbehaves() {
    let f = Fixture::new(false, u64::from(u32::MAX) - 99);
    f.put(b"a");
    f.clock.advance_ms(500);
    assert_eq!(
        f.age_ms(),
        Some(500),
        "stamp and now on either side of 2^32 ms"
    );

    f.clock.set_ms(u64::from(u32::MAX) - 5_000);
    assert_eq!(f.age_ms(), Some(0), "clock stepped back");

    let put_ms = u64::from(u32::MAX) - 99;
    f.clock.set_ms(put_ms + (1 << 31) - 1);
    assert_eq!(f.age_ms(), Some((1 << 31) - 1));
    f.clock.set_ms(put_ms + (1 << 31));
    assert_eq!(f.age_ms(), Some(0), "past the 2^31 ms horizon");
}

#[test]
fn replayed_and_restored_messages_are_measured_from_replay_and_restore() {
    let f = Fixture::new(false, 10_000);
    f.put(b"a");
    f.clock.advance_ms(100);
    f.put(b"b");
    f.get(1);
    f.clock.advance_ms(5_000);
    let mut snap = BinWriter::new();
    f.queue.encode_snapshot(&f.spiller, &mut snap).unwrap();

    let restored = Fixture::new(false, 90_000);
    restored
        .queue
        .restore_snapshot(
            &restored.spiller,
            &mut BinReader::new(snap.as_slice()),
            restored.clock.now_unix_ms(),
        )
        .unwrap();
    let st = restored.queue.stats(restored.clock.now_unix_ms());
    assert_eq!((st.queued, st.in_flight), (2, 0));
    assert_eq!(restored.age_ms(), Some(0));
    restored.clock.advance_ms(300);
    assert_eq!(restored.age_ms(), Some(300));

    let replayed = Fixture::new(false, 70_000);
    replayed
        .queue
        .commit_put_batch(0, 0, vec![StoredValue::from_slice(b"a")], &replayed.clock);
    assert_eq!(replayed.age_ms(), Some(0));
    replayed.clock.advance_ms(40);
    assert_eq!(replayed.age_ms(), Some(40));
}

#[test]
fn expired_message_never_delivered_on_any_get_path() {
    // Test single-reader fast path, auto-ack on multi-reader, and visibility leases.
    for &(single_reader, auto_ack) in &[(true, false), (false, true), (false, false)] {
        let f = Fixture::new(single_reader, 10_000);
        f.put_with_wait(b"short", 100);
        f.clock.advance_ms(50);
        f.put_with_wait(b"long", 500);
        // At t=10_100, "short" expires (expire_at_ms == 10_100 <= 10_100), "long" is alive.
        f.clock.advance_ms(50);
        let items = f.get_decoded(10, auto_ack);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].3, b"long");
        let st = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!(st.queued, 0);
        assert_eq!(st.total_expired, 1);
        if single_reader || auto_ack {
            assert_eq!(items[0].0, 0);
            assert_eq!(st.in_flight, 0);
            assert_eq!(st.total_acked, 1);
        } else {
            assert_ne!(items[0].0, 0);
            assert_eq!(st.in_flight, 1);
        }
    }
}

#[test]
fn out_of_order_waits_expire_independently_and_keep_stats_and_backlog_accurate() {
    let f = Fixture::new(false, 1_000);
    // Put order: a (wait 500 -> 1500), b (wait 100 -> 1100), c (no limit), d (wait 200 -> 1200)
    assert_eq!(f.put_with_wait(b"a", 500).backlog, 1);
    f.clock.advance_ms(10); // t=1010
    assert_eq!(f.put_with_wait(b"b", 90).backlog, 2); // expire 1100
    f.clock.advance_ms(10); // t=1020
    assert_eq!(f.put_with_wait(b"c", 0).backlog, 3); // no limit
    f.clock.advance_ms(10); // t=1030
    assert_eq!(f.put_with_wait(b"d", 170).backlog, 4); // expire 1200

    // Advance to t=1100: only b (middle of ready!) expires.
    f.clock.set_ms(1_100);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 3);
    assert_eq!(st.total_expired, 1);
    assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(100)));

    // Advance to t=1200 and put e (no limit): d expires on put; backlog excludes b and d.
    f.clock.set_ms(1_200);
    let put_e = f.put_with_wait(b"e", 0);
    assert_eq!(put_e.backlog, 3); // live: a(1500), c(inf), e(inf)
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 3);
    assert_eq!(st.total_expired, 2);
    assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(200)));

    // Advance to t=1500: a expires too; oldest queued is now c (put at t=1020 -> age 480ms).
    f.clock.set_ms(1_500);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 2);
    assert_eq!(st.total_expired, 3);
    assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(480)));

    // Get delivers only c and e (never a, b, d).
    let items = f.get_decoded(10, true);
    let payloads: Vec<&[u8]> = items.iter().map(|i| i.3.as_slice()).collect();
    assert_eq!(payloads, vec![b"c".as_slice(), b"e".as_slice()]);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 0);
    assert_eq!(st.total_acked, 2);
    assert_eq!(st.total_expired, 3);
    assert_eq!(st.oldest_queued_age, None);
}

#[test]
fn out_of_order_backlog_and_compaction_are_exact() {
    let f = Fixture::new(true, 1_000);
    // Put 1 long-lived head, then 100 short-lived middle entries, then 1 no-limit tail.
    assert_eq!(f.put_with_wait(b"head", 10_000).backlog, 1);
    f.clock.advance_ms(10); // t=1010
    for i in 0..100u32 {
        let r = f.put_with_wait(&i.to_le_bytes(), 100);
        assert_eq!(r.backlog, u64::from(i) + 2);
    }
    f.clock.advance_ms(10); // t=1020
    assert_eq!(f.put_with_wait(b"tail", 0).backlog, 102);

    // Expire all 100 middle entries (t=1110) — triggers compaction (>= 64 tombstones & >= half).
    f.clock.set_ms(1_110);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 2);
    assert_eq!(st.total_expired, 100);
    assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(110)));
    {
        let g = f.queue.inner.lock().unwrap();
        assert!(
            g.tombstones.is_empty(),
            "compaction should clear tombstones"
        );
        assert_eq!(g.ready.len(), 2);
    }

    // Now expire head too (t=11_000): oldest_queued_age should switch to tail (put at 1020).
    f.clock.set_ms(11_000);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 1);
    assert_eq!(st.total_expired, 101);
    assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(9_980)));

    let items = f.get_decoded(10, false);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].3, b"tail");
}

#[test]
fn in_flight_message_acked_after_expiry_succeeds_but_nack_or_timeout_drops_it() {
    let f = Fixture::new(false, 5_000);
    f.put_with_wait(b"ack-me", 100);
    f.put_with_wait(b"nack-me", 100);
    f.put_with_wait(b"timeout-me", 100);
    f.put_with_wait(b"still-valid", 5_000);

    let items = f.get_decoded(4, false);
    assert_eq!(items.len(), 4);
    let (did_ack, did_nack, did_timeout, did_valid) =
        (items[0].0, items[1].0, items[2].0, items[3].0);

    // Advance past the 100ms wait, before the 500ms visibility timeout.
    f.clock.advance_ms(200);

    // In-flight ack still succeeds after wait expiry.
    let (acked, seqs) = f.queue.ack(&[did_ack]);
    assert_eq!(acked, 1);
    assert_eq!(seqs, vec![0]);

    // Nack after wait expiry drops the message and counts total_expired, NOT total_redelivered.
    let requeued = f.queue.nack(&[did_nack], f.clock.now_unix_ms());
    assert_eq!(requeued, 0);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 0);
    assert_eq!(st.in_flight, 2);
    assert_eq!(st.total_acked, 1);
    assert_eq!(st.total_redelivered, 0);
    assert_eq!(st.total_expired, 1);

    // Advance past the 500ms visibility timeout: did_timeout drops, did_valid is redelivered.
    f.clock.advance_ms(400);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!(st.queued, 1);
    assert_eq!(st.in_flight, 0);
    assert_eq!(st.total_redelivered, 1);
    assert_eq!(st.total_expired, 2);

    let redelivered = f.get_decoded(10, false);
    assert_eq!(redelivered.len(), 1);
    assert_eq!(redelivered[0].3, b"still-valid");
    assert_eq!(redelivered[0].2, 2);
    let _ = did_timeout;
    let _ = did_valid;
}

#[test]
fn backwards_clock_step_never_double_counts_or_resurrects_expired_messages() {
    let f = Fixture::new(false, 10_000);
    f.put_with_wait(b"a", 100);
    f.put_with_wait(b"b", 300);

    f.clock.set_ms(10_150);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (1, 1));

    // Step clock backwards before "a"'s expiry; "a" stays gone and count stays 1.
    f.clock.set_ms(9_000);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (1, 1));

    // Putting a new message with wait 50 after backwards step uses monotonic effective time
    // (10_150 + 50 = 10_200), so it does not expire immediately.
    let r = f.put_with_wait(b"c", 50);
    assert_eq!(r.backlog, 2);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (2, 1));

    // Advance to 10_200: "c" expires, "b" (10_300) remains.
    f.clock.set_ms(10_200);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (1, 2));
    let items = f.get_decoded(10, false);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].3, b"b");
}

#[test]
fn durable_two_counter_expiry_replication_and_snapshot_roundtrip() {
    let f = Fixture::new(false, 1_000);
    let (seq0, exp0) = f.queue.reserve_put(2, 100, f.clock.now_unix_ms());
    assert_eq!((seq0, exp0), (0, 1_100));
    f.queue.commit_put_batch(
        seq0,
        exp0,
        vec![
            StoredValue::from_slice(b"m0"),
            StoredValue::from_slice(b"m1"),
        ],
        &f.clock,
    );
    let (seq2, exp2) = f.queue.reserve_put(1, 500, f.clock.now_unix_ms());
    assert_eq!((seq2, exp2), (2, 1_500));
    f.queue
        .commit_put_batch(seq2, exp2, vec![StoredValue::from_slice(b"m2")], &f.clock);

    // Advance past m0/m1 expiry: locally expired, pending replication.
    f.clock.set_ms(1_200);
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (1, 2));
    let pending = f.queue.peek_pending_expired_seqs(10, &[]);
    assert_eq!(pending, vec![0, 1]);

    // Commit replication record: total_expired stays 2 (never double-counted).
    f.queue.commit_expire_seqs(&pending);
    assert!(!f.queue.has_pending_expired_seqs());
    let st = f.queue.stats(f.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (1, 2));

    // Verify snapshot preserves expire_at_ms of m2 and total_expired == 2, and size estimate.
    let est = f.queue.estimated_snapshot_bytes();
    let mut snap = BinWriter::new();
    f.queue.encode_snapshot(&f.spiller, &mut snap).unwrap();
    assert_eq!(snap.as_slice().len(), est);

    // Restore on another node at t=1_400: m2 is still alive until 1_500, total_expired == 2.
    let r = Fixture::new(false, 1_400);
    r.queue
        .restore_snapshot(&r.spiller, &mut BinReader::new(snap.as_slice()), 1_400)
        .unwrap();
    let st = r.queue.stats(r.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (1, 2));

    // At t=1_500, m2 expires at its original absolute time (not restarted on restore).
    r.clock.set_ms(1_500);
    let st = r.queue.stats(r.clock.now_unix_ms());
    assert_eq!((st.queued, st.total_expired), (0, 3));
}

#[test]
fn replay_put_does_not_reap_before_subsequent_ack_record() {
    let f = Fixture::new(false, 100_000);
    f.queue
        .replay_put_batch(0, 1_100, vec![StoredValue::from_slice(b"acked")], 100_000);
    f.queue.replay_ack_seqs(&[0]);
    let st = f.queue.stats(100_000);
    assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 0));
}

#[test]
fn non_wal_tracked_double_ack_does_not_erase_unrelated_expiry_or_double_count() {
    let f = Fixture::new(false, 1_000);
    let mut mono = MonotonicExpired::new();

    // seq=0 expires locally on a non-WAL-tracked queue.
    f.put_with_wait(b"exp-0", 50);
    f.clock.advance_ms(60);
    let st = mono.sample(&f);
    assert_eq!((st.queued, st.total_expired), (0, 1));

    // seq=1 is non-durable with no wait limit; claimed by a consumer.
    f.put_with_wait(b"live-1", 0);
    let items = f.get_decoded(1, false);
    assert_eq!(items.len(), 1);
    let did = items[0].0;
    let _ = mono.sample(&f);

    // Client A starts durable QueueAck([did]) -> peeks & pins seq=[1], releases lock for WAL commit.
    let ack_pin = f.queue.peek_ack_seqs(&[did], &f.clock);
    assert_eq!(ack_pin.seqs(), &[1]);

    // Concurrently, Client B sends a non-durable QueueAck([did]).
    let (b_acked, _) = f.queue.ack(&[did]);
    let _ = mono.sample(&f);

    // Client A's WAL commit completes and commits.
    let a_acked = f.queue.commit_ack_dids_and_seqs(ack_pin);
    let st = mono.sample(&f);

    assert_eq!(b_acked, 0, "a non-durable ack must skip a pinned delivery");
    assert_eq!(a_acked, 1, "the committing durable ack claims the delivery");
    assert_eq!(st.queued, 0);
    assert_eq!(st.in_flight, 0);
    assert_eq!(st.total_acked, 1);
    assert_eq!(st.total_expired, 1);
}

#[test]
fn replay_ack_and_expire_remove_deposed_leader_in_flight_entries() {
    // Checked right after the replay: a later `stats` sweeps `expirations` by itself.
    let assert_no_delivery_state = |f: &Fixture, what: &str| {
        let g = f.queue.inner.lock().unwrap();
        assert!(g.in_flight.is_empty(), "{what}");
        assert!(g.expirations.is_empty(), "{what}");
        assert!(g.pinned_in_flight_dids.is_empty(), "{what}");
        assert!(g.in_flight_by_seq.is_none(), "{what}");
    };

    // Case A: new leader acks messages that were in flight on the deposed leader (one with
    // max_wait_ms, one unlimited). After the old visibility lease expires, neither is
    // requeued nor counted expired.
    {
        let f = Fixture::new(false, 10_000);
        let (s0, e0) = f.queue.reserve_put(1, 100, f.clock.now_unix_ms());
        f.queue
            .commit_put_batch(s0, e0, vec![StoredValue::from_slice(b"exp-wait")], &f.clock);
        let (s1, e1) = f.queue.reserve_put(1, 0, f.clock.now_unix_ms());
        f.queue
            .commit_put_batch(s1, e1, vec![StoredValue::from_slice(b"no-wait")], &f.clock);

        let items = f.get_decoded_vis(2, 500, false);
        assert_eq!(items.len(), 2);

        f.queue.replay_ack_seqs(&[0, 1]);
        assert_no_delivery_state(&f, "after the ack replay");

        f.clock.advance_ms(600);
        let st_ro = f.queue.stats_readonly(f.clock.now_unix_ms());
        assert_eq!(
            (
                st_ro.queued,
                st_ro.in_flight,
                st_ro.total_enqueued,
                st_ro.total_acked,
                st_ro.total_expired,
                st_ro.total_redelivered,
            ),
            (0, 0, 2, 2, 0, 0),
            "follower stats must agree after ack replay"
        );
        assert_eq!(f.queue.live_count_readonly(None), 0);
        assert_eq!(f.queue.live_count_readonly(Some(f.clock.now_unix_ms())), 0);
        let st = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!(
            (
                st.queued,
                st.in_flight,
                st.total_enqueued,
                st.total_acked,
                st.total_expired,
                st.total_redelivered,
            ),
            (0, 0, 2, 2, 0, 0),
            "acked in-flight entries must not be requeued or expired after old lease deadline"
        );

        for eval_clock in [false, true] {
            let mut out = BinWriter::new();
            f.queue
                .peek_into_writer(
                    None,
                    10,
                    64,
                    f.clock.now_unix_ms(),
                    eval_clock,
                    &f.spiller,
                    &mut out,
                )
                .unwrap();
            let peek = decode_peek_resp(out.as_slice());
            assert!(peek.done);
            assert_eq!((peek.queued, peek.in_flight), (0, 0));
            assert!(peek.entries.is_empty());
        }

        let g = f.queue.inner.lock().unwrap();
        assert!(g.in_flight.is_empty());
        assert!(g.expirations.is_empty());
        assert!(g.pinned_in_flight_dids.is_empty());
        assert!(g.in_flight_by_seq.is_none());
    }

    // Case B: new leader expires messages that were in flight on the deposed leader (one past
    // local wait, one still inside local wait due to clock skew). After the old lease runs
    // out, neither is requeued nor counted expired a second time.
    {
        let f = Fixture::new(false, 20_000);
        let (s0, e0) = f.queue.reserve_put(1, 100, f.clock.now_unix_ms());
        f.queue
            .commit_put_batch(s0, e0, vec![StoredValue::from_slice(b"short")], &f.clock);
        let (s1, e1) = f.queue.reserve_put(1, 5_000, f.clock.now_unix_ms());
        f.queue
            .commit_put_batch(s1, e1, vec![StoredValue::from_slice(b"skewed")], &f.clock);

        let items = f.get_decoded_vis(2, 500, false);
        assert_eq!(items.len(), 2);

        f.queue.replay_expire_seqs(&[0, 1]);
        assert_no_delivery_state(&f, "after the expire replay");

        f.clock.advance_ms(600);
        let st = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!(
            (
                st.queued,
                st.in_flight,
                st.total_enqueued,
                st.total_acked,
                st.total_expired,
                st.total_redelivered,
            ),
            (0, 0, 2, 0, 2, 0),
            "expired in-flight entries must be counted once and never requeued"
        );

        // Advancing further past the longer wait must not expire anything a second time.
        f.clock.advance_ms(10_000);
        let st2 = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!(
            (
                st2.queued,
                st2.in_flight,
                st2.total_enqueued,
                st2.total_acked,
                st2.total_expired,
                st2.total_redelivered,
            ),
            (0, 0, 2, 0, 2, 0)
        );
        assert!(!f.queue.has_pending_expired_seqs());

        let mut out = BinWriter::new();
        f.queue
            .peek_into_writer(
                None,
                10,
                64,
                f.clock.now_unix_ms(),
                true,
                &f.spiller,
                &mut out,
            )
            .unwrap();
        let peek = decode_peek_resp(out.as_slice());
        assert!(peek.done);
        assert_eq!((peek.queued, peek.in_flight), (0, 0));
        assert!(peek.entries.is_empty());
    }

    // Case C: in_flight_by_seq index (> PEEK_INDEX_BUILD_THRESHOLD) and a live AckPin held
    // across replay_ack_seqs / replay_expire_seqs are cleaned without leaking pins or index
    // entries.
    {
        let count = (PEEK_INDEX_BUILD_THRESHOLD + 10) as u64;
        let f = Fixture::new(false, 30_000);
        let (s0, e0) = f.queue.reserve_put(count, 100, f.clock.now_unix_ms());
        let payloads: Vec<StoredValue> = (0..count)
            .map(|i| StoredValue::from_slice(&i.to_le_bytes()))
            .collect();
        f.queue.commit_put_batch(s0, e0, payloads, &f.clock);

        let items = f.get_decoded_vis(count as u32, 500, false);
        assert_eq!(items.len(), count as usize);

        // Build in_flight_by_seq via QueuePeek.
        let mut out = BinWriter::new();
        f.queue
            .peek_into_writer(
                None,
                10,
                0,
                f.clock.now_unix_ms(),
                true,
                &f.spiller,
                &mut out,
            )
            .unwrap();
        assert!(f.queue.inner.lock().unwrap().in_flight_by_seq.is_some());

        // Hold an AckPin on the first two deliveries (simulating an uncommitted durable ack).
        let ack_pin = f.queue.peek_ack_seqs(&[items[0].0, items[1].0], &f.clock);
        assert_eq!(ack_pin.seqs(), &[0, 1]);

        let half = count / 2;
        let ack_seqs: Vec<u64> = (0..half).collect();
        let exp_seqs: Vec<u64> = (half..count).collect();
        f.queue.replay_ack_seqs(&ack_seqs);
        f.queue.replay_expire_seqs(&exp_seqs);
        assert_no_delivery_state(&f, "after both replays, pin still held");

        // Dropping the aborted AckPin after replay must not restore expirations or leak pins.
        drop(ack_pin);
        assert_no_delivery_state(&f, "after the pin is dropped");

        f.clock.advance_ms(600);
        let st = f.queue.stats(f.clock.now_unix_ms());
        assert_eq!(
            (
                st.queued,
                st.in_flight,
                st.total_enqueued,
                st.total_acked,
                st.total_expired,
                st.total_redelivered,
            ),
            (0, 0, count, half, count - half, 0)
        );
        let g = f.queue.inner.lock().unwrap();
        assert!(g.in_flight.is_empty());
        assert!(g.in_flight_by_seq.is_none());
        assert!(g.expirations.is_empty());
        assert!(g.pinned_in_flight_dids.is_empty());
    }
}
