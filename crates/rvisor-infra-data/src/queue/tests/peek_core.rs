use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rvisor_blob::MemoryStore;

use super::super::{
    COMPACT_MIN_TOMBSTONES, PEEK_INDEX_BUILD_THRESHOLD, PEEK_INDEX_IDLE_MS, QueueObject,
};
use super::{assert_queue_invariants, brute_force_peek, walk_peek_all};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::proto::{BinReader, BinWriter, MAX_QUEUE_PEEK_LIMIT};
use crate::util::{Clock, ManualClock};

#[test]
fn queue_peek_invariants_across_every_mutation_path() {
    const SEED: u64 = 0x51A7_E9EE_D001_CAFE;
    let mut rng = SEED;
    let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let store = Arc::new(MemoryStore::new());
    let spiller = BlobSpiller::new(store, 32);
    let clock = ManualClock::new(10_000);
    let queue = QueueObject::new(false, 400, 0);
    let mut live_dids: Vec<u64> = Vec::new();
    let mut race_hits = 0usize;
    let mut middle_removal_hits = 0usize;
    let mut compaction_hits = 0usize;
    let mut snapshot_hits = 0usize;
    let mut last_snapshot_step = 0u64;

    for step in 0..350u64 {
        let op = next_u64() % 14;
        match op {
            0..=2 => {
                // Non-durable put (inline or spilled, with or without max_wait_ms).
                let n = (next_u64() % 5 + 1) as usize;
                let wait = match next_u64() % 4 {
                    0 => 0,
                    1 => 150,
                    2 => 500,
                    _ => 3_000,
                };
                let mut items = Vec::with_capacity(n);
                for j in 0..n {
                    let len = if next_u64() % 5 == 0 { 48 } else { 12 };
                    let mut buf = vec![((step + j as u64) & 0xFF) as u8; len];
                    buf[..8].copy_from_slice(&step.to_le_bytes());
                    items.push(spiller.store_owned(buf).unwrap());
                }
                queue.put_batch(items, wait, &clock);
            }
            3 => {
                // Mixed durable + non-durable put race (out-of-order back append).
                let (s_dur, e_dur) = queue.reserve_put(2, 1_000, clock.now_unix_ms());
                if next_u64() % 2 == 0 {
                    queue.put_batch(
                        vec![spiller.store_slice(b"race-nondur").unwrap()],
                        0,
                        &clock,
                    );
                    race_hits += 1;
                }
                queue.commit_put_batch(
                    s_dur,
                    e_dur,
                    vec![
                        spiller.store_slice(b"dur-a").unwrap(),
                        spiller.store_slice(b"dur-b").unwrap(),
                    ],
                    &clock,
                );
            }
            4..=5 => {
                // Visibility-lease QueueGet.
                let n = (next_u64() % 4 + 1) as u32;
                let vis = if next_u64() % 3 == 0 { 200 } else { 800 };
                let cid = format!("worker-{}", next_u64() % 5);
                let mut out = BinWriter::new();
                let dids = queue
                    .get_into_writer(
                        &cid,
                        n,
                        0,
                        vis,
                        false,
                        &clock,
                        &spiller,
                        &AtomicBool::new(false),
                        None,
                        &mut out,
                    )
                    .unwrap();
                live_dids.extend(dids);
            }
            6 => {
                // Ack (either direct or pinned durable ack commit / drop).
                if !live_dids.is_empty() {
                    let idx = (next_u64() as usize) % live_dids.len();
                    let did = live_dids.swap_remove(idx);
                    match next_u64() % 3 {
                        0 => {
                            queue.ack(&[did]);
                        }
                        1 => {
                            let pin = queue.peek_ack_seqs(&[did], &clock);
                            assert_queue_invariants(&queue);
                            queue.commit_ack_dids_and_seqs(pin);
                        }
                        _ => {
                            let pin = queue.peek_ack_seqs(&[did], &clock);
                            assert_queue_invariants(&queue);
                            drop(pin);
                            live_dids.push(did);
                        }
                    }
                }
            }
            7 => {
                // Nack (returns to the front; counted in front_unsorted when out of order).
                if !live_dids.is_empty() {
                    let idx = (next_u64() as usize) % live_dids.len();
                    let did = live_dids.swap_remove(idx);
                    queue.nack(&[did], clock.now_unix_ms());
                }
            }
            8 => {
                // Durable fast-path pin + commit or drop.
                let mut out = BinWriter::new();
                let pin = queue
                    .peek_fast_path_into_writer(2, &clock, &spiller, &mut out)
                    .unwrap();
                assert_queue_invariants(&queue);
                if next_u64() % 2 == 0 {
                    queue.commit_fast_path_pop(pin);
                } else {
                    drop(pin);
                }
            }
            9 => {
                // Advance clock (without tick first, so unswept expiries are tested).
                clock.advance_ms(50 + (next_u64() % 250));
            }
            10 => {
                // Periodic tick (reaps wait expiries, compaction, visibility timeouts).
                queue.tick(clock.now_unix_ms());
            }
            11 => {
                // Replay ack / expire on a random existing seq (exercises middle removals).
                let seq = {
                    let g = queue.inner.lock().unwrap();
                    if g.ready.is_empty() {
                        None
                    } else {
                        let i = (next_u64() as usize) % g.ready.len();
                        Some(g.ready[i].seq)
                    }
                };
                if let Some(seq) = seq {
                    middle_removal_hits += 1;
                    if next_u64() % 2 == 0 {
                        queue.replay_ack_seqs(&[seq]);
                    } else {
                        queue.replay_expire_seqs(&[seq]);
                    }
                }
            }
            12 => {
                // Trigger compaction with tombstones inside `ready[..front_unsorted]` and a
                // live head so `drain_front_tombstones` does not drain them first.
                if compaction_hits < 3 {
                    let cur_len = queue.inner.lock().unwrap().ready.len();
                    let burst_n = cur_len.max(COMPACT_MIN_TOMBSTONES) + 32;
                    let burst: Vec<StoredValue> = (0..burst_n)
                        .map(|j| StoredValue::from_owned(format!("cmp-{step}-{j}").into_bytes()))
                        .collect();
                    queue.put_batch(burst, 40, &clock);
                    let mut out = BinWriter::new();
                    let claimed = queue
                        .get_into_writer(
                            "cmp",
                            (cur_len + 32) as u32,
                            0,
                            10_000,
                            false,
                            &clock,
                            &spiller,
                            &AtomicBool::new(false),
                            None,
                            &mut out,
                        )
                        .unwrap();
                    // Returned lowest seq first, so the front is out of order.
                    for did in &claimed {
                        queue.nack(std::slice::from_ref(did), clock.now_unix_ms());
                    }
                    // Put a long-lived head in front so middle tombstones trigger compaction.
                    queue.put_batch(vec![StoredValue::from_slice(b"cmp-guard")], 0, &clock);
                    {
                        let mut g = queue.inner.lock().unwrap();
                        let guard = g.ready.pop_back().unwrap();
                        g.push_ready_front(guard);
                    }
                    clock.advance_ms(50);
                    let had_front = queue.inner.lock().unwrap().front_unsorted;
                    queue.tick(clock.now_unix_ms());
                    let after_front = queue.inner.lock().unwrap().front_unsorted;
                    assert!(
                        after_front < had_front,
                        "compaction should have reduced front_unsorted ({had_front} -> {after_front})"
                    );
                    compaction_hits += 1;
                }
            }
            _ => {
                // Snapshot round-trip periodically.
                if step.saturating_sub(last_snapshot_step) >= 25 {
                    let mut snap = BinWriter::new();
                    queue.encode_snapshot(&spiller, &mut snap).unwrap();
                    queue
                        .restore_snapshot(
                            &spiller,
                            &mut BinReader::new(snap.as_slice()),
                            clock.now_unix_ms(),
                        )
                        .unwrap();
                    live_dids.clear();
                    snapshot_hits += 1;
                    last_snapshot_step = step;
                }
            }
        }

        assert_queue_invariants(&queue);
        let now = clock.now_unix_ms();
        let preview_cap = [0u32, 8, 24, 64][(step as usize) % 4];
        let page_lim = [1u32, 3, 7, 20][(step as usize) % 4];
        let (pq, pi, got) = walk_peek_all(&queue, now, page_lim, preview_cap, &spiller);
        let (eq, ei, want) = brute_force_peek(&queue, now, preview_cap as usize, &spiller);
        assert_eq!(
            (pq, pi),
            (eq, ei),
            "step {step} (seed {SEED}): counts mismatch"
        );
        assert_eq!(got, want, "step {step} (seed {SEED}): entries mismatch");
        assert_queue_invariants(&queue);
    }
    assert!(race_hits > 0, "randomized test never hit durability race");
    assert!(
        middle_removal_hits > 0,
        "randomized test never hit middle removals"
    );
    assert!(compaction_hits > 0, "randomized test never hit compaction");
    assert!(
        snapshot_hits > 0,
        "randomized test never hit snapshot restore"
    );
}

#[test]
fn queue_peek_indexes_build_on_demand_and_drop_when_idle_or_empty() {
    let store = Arc::new(MemoryStore::new());
    let spiller = BlobSpiller::new(store, 1 << 20);
    let clock = ManualClock::new(50_000);
    let queue = QueueObject::new(false, 60_000, 0);

    let total = 700usize;
    let batch: Vec<StoredValue> = (0..total)
        .map(|i| StoredValue::from_owned(format!("msg-{i:04}").into_bytes()))
        .collect();
    queue.put_batch(batch, 0, &clock);

    // Claim 620 messages into in_flight (> PEEK_INDEX_BUILD_THRESHOLD = 256).
    let mut dids = Vec::new();
    for _ in 0..62 {
        let mut out = BinWriter::new();
        dids.extend(
            queue
                .get_into_writer(
                    "c-idx",
                    10,
                    0,
                    60_000,
                    false,
                    &clock,
                    &spiller,
                    &AtomicBool::new(false),
                    None,
                    &mut out,
                )
                .unwrap(),
        );
    }
    // Nack 300 of them, highest seq first, so `ready` stays ascending; in_flight = 320 (> 256).
    let to_nack: Vec<u64> = dids.drain(..300).collect();
    for chunk in to_nack.chunks(15).rev() {
        queue.nack(chunk, clock.now_unix_ms());
    }

    // Before any peek: on-demand in-flight index must still be None.
    {
        let g = queue.inner.lock().unwrap();
        assert!(g.in_flight_by_seq.is_none());
        assert_eq!(g.front_unsorted, 0);
        assert_eq!(g.in_flight.len(), 320);
    }

    // First peek builds `in_flight_by_seq` and matches brute-force exactly.
    let (pq, pi, got) = walk_peek_all(&queue, clock.now_unix_ms(), 37, 64, &spiller);
    let (eq, ei, want) = brute_force_peek(&queue, clock.now_unix_ms(), 64, &spiller);
    assert_eq!((pq, pi), (eq, ei));
    assert_eq!(got, want);
    assert_queue_invariants(&queue);
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

    // Mutations while the index is live keep it in sync.
    queue.ack(&dids[..20]);
    queue.nack(&dids[20..30], clock.now_unix_ms());
    let mut out = BinWriter::new();
    let new_dids = queue
        .get_into_writer(
            "c-2",
            15,
            0,
            60_000,
            false,
            &clock,
            &spiller,
            &AtomicBool::new(false),
            None,
            &mut out,
        )
        .unwrap();
    assert_queue_invariants(&queue);
    let (pq, pi, got) = walk_peek_all(&queue, clock.now_unix_ms(), 53, 64, &spiller);
    let (eq, ei, want) = brute_force_peek(&queue, clock.now_unix_ms(), 64, &spiller);
    assert_eq!((pq, pi), (eq, ei));
    assert_eq!(got, want);

    // Idle timeout drops the on-demand index on tick.
    clock.advance_ms(PEEK_INDEX_IDLE_MS);
    queue.tick(clock.now_unix_ms());
    assert!(
        queue.inner.lock().unwrap().in_flight_by_seq.is_none(),
        "in_flight_by_seq should drop when idle"
    );

    // Rebuild via peek, then drain in_flight completely -> in_flight_by_seq drops immediately.
    let _ = walk_peek_all(&queue, clock.now_unix_ms(), 200, 16, &spiller);
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());
    queue.ack(&dids[30..]);
    queue.ack(&new_dids);
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());
    assert_queue_invariants(&queue);
}

#[test]
fn queue_peek_shuffled_front_larger_than_page_merges_with_suffix_and_inflight() {
    let store = Arc::new(MemoryStore::new());
    let spiller = BlobSpiller::new(store, 1 << 20);

    // Exercise both unindexed in_flight (<= 256) and indexed in_flight (> 256).
    for &(in_flight_target, label) in &[(120usize, "unindexed"), (320usize, "indexed")] {
        let clock = ManualClock::new(10_000);
        let queue = QueueObject::new(false, 60_000, 0);

        let total = 1_200usize;
        let batch: Vec<StoredValue> = (0..total)
            .map(|i| StoredValue::from_owned(format!("shuf-{i:04}").into_bytes()))
            .collect();
        queue.put_batch(batch, 0, &clock);

        // Claim the first 900 messages, keep `in_flight_target` evenly interleaved in flight,
        // and nack the rest (580 or 780 > MAX_QUEUE_PEEK_LIMIT = 200) in shuffled order.
        let mut claimed = Vec::with_capacity(900);
        for _ in 0..90 {
            let mut out = BinWriter::new();
            claimed.extend(
                queue
                    .get_into_writer(
                        "c-shuf",
                        10,
                        0,
                        60_000,
                        false,
                        &clock,
                        &spiller,
                        &AtomicBool::new(false),
                        None,
                        &mut out,
                    )
                    .unwrap(),
            );
        }
        let mut to_nack = Vec::new();
        let mut kept_in_flight = 0usize;
        for (i, &did) in claimed.iter().enumerate() {
            // Keep roughly `in_flight_target` spread across seq 0..900.
            let want_keep = ((i + 1) * in_flight_target) / claimed.len();
            if want_keep > kept_in_flight {
                kept_in_flight += 1;
            } else {
                to_nack.push(did);
            }
        }
        assert_eq!(kept_in_flight, in_flight_target);
        assert!(
            to_nack.len() > MAX_QUEUE_PEEK_LIMIT as usize,
            "shuffled front must exceed one page ({label})"
        );

        // Deterministic Fisher-Yates shuffle.
        let mut rng: u64 = 0xD00D_F00D_1234_5678 ^ (in_flight_target as u64);
        for i in (1..to_nack.len()).rev() {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let j = (rng as usize) % (i + 1);
            to_nack.swap(i, j);
        }
        for &did in &to_nack {
            assert_eq!(queue.nack(&[did], clock.now_unix_ms()), 1);
        }
        assert_queue_invariants(&queue);

        // Also append more messages to the suffix and check seq interleaving across all 3 streams.
        for page_lim in [73u32, MAX_QUEUE_PEEK_LIMIT] {
            let (pq, pi, got) = walk_peek_all(&queue, clock.now_unix_ms(), page_lim, 32, &spiller);
            let (eq, ei, want) = brute_force_peek(&queue, clock.now_unix_ms(), 32, &spiller);
            assert_eq!((pq, pi), (eq, ei), "{label} lim={page_lim}");
            assert_eq!(got.len(), total, "{label} lim={page_lim}");
            assert_eq!(got, want, "{label} lim={page_lim}");
        }
        assert_eq!(
            queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
            in_flight_target > PEEK_INDEX_BUILD_THRESHOLD,
            "{label}"
        );
    }
}

#[test]
fn queue_peek_idle_drop_clamps_backwards_clock_step() {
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

    // Build the in-flight index at t = 100_000.
    out.clear();
    queue
        .peek_into_writer(None, 10, 0, clock.now_unix_ms(), true, &spiller, &mut out)
        .unwrap();
    assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

    // Clock steps backwards to 50_000: tick must clamp last_peek_ms down to 50_000 without
    // dropping immediately, and then drop once PEEK_INDEX_IDLE_MS elapses from 50_000.
    clock.set_ms(50_000);
    queue.tick(clock.now_unix_ms());
    assert!(
        queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
        "index must survive the backwards step itself"
    );

    clock.set_ms(50_000 + PEEK_INDEX_IDLE_MS - 1);
    queue.tick(clock.now_unix_ms());
    assert!(
        queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
        "index must stay alive 1 ms before idle timeout from clamped time"
    );

    clock.set_ms(50_000 + PEEK_INDEX_IDLE_MS);
    queue.tick(clock.now_unix_ms());
    assert!(
        queue.inner.lock().unwrap().in_flight_by_seq.is_none(),
        "index must drop after idle timeout counted from the stepped-back clock"
    );
}

#[test]
fn queue_peek_idle_period_is_not_shortened_by_a_caller_behind_the_last_peek() {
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
    out.clear();
    queue
        .peek_into_writer(None, 10, 0, 100_000, true, &spiller, &mut out)
        .unwrap();
    let has_index = || queue.inner.lock().unwrap().in_flight_by_seq.is_some();
    assert!(has_index());

    // Exactly one idle period behind the last peek: not a clock step, so nothing is rewound.
    queue.tick(100_000 - PEEK_INDEX_IDLE_MS);
    queue.tick(100_000);
    assert!(has_index());
    queue.tick(100_000 + PEEK_INDEX_IDLE_MS - 1);
    assert!(has_index());
    queue.tick(100_000 + PEEK_INDEX_IDLE_MS);
    assert!(!has_index());
}
