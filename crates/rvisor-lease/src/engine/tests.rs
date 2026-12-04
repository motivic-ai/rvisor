use super::*;

#[test]
fn expiry_heap_stays_bounded_under_shorten_extend_compact_repeat() {
    let cfg = LeaseConfig {
        default_ttl_ms: 100_000,
        max_ttl_ms: 100_000,
        recall_silence_ms: 5_000,
        leader_grace_ms: 10_000,
        max_reentrant_depth: 8,
    };
    let mut eng = LeaseEngine::new(cfg);

    let AcquireOutcome::Granted(g) = eng
        .acquire("hot", "A", LeaseMode::Exclusive, 100_000, 0)
        .unwrap()
    else {
        panic!("expected grant");
    };

    // Part 1: Exact shorten -> extend -> compact -> repeat sequence.
    // Without deduplication in `maybe_compact_heap()`, compacting while `expires_at_ms`
    // equals a previously scheduled deadline (`100_000`) emitted duplicate entries on every
    // compaction (doubling exponentially: 1 -> 2 -> 4 -> 8 -> ...).
    for round in 0..15usize {
        // Shorten from 100_000 to 50_000 (pushes `(50_000, hot, tok)` while `(100_000, hot, tok)` stays in heap).
        eng.renew("hot", "A", g.fencing_token, 50_000, 0).unwrap();
        // Extend back to 100_000 (`scheduled_deadline_ms` remains 50_000).
        eng.renew("hot", "A", g.fencing_token, 100_000, 0).unwrap();

        // Trigger compaction via transient acquire/release churn while `hot` is extended to 100_000.
        let mut compacted = false;
        for _ in 0..4_200usize {
            let AcquireOutcome::Granted(tmp) = eng
                .acquire("tmp", "B", LeaseMode::Exclusive, 10_000, 0)
                .unwrap()
            else {
                panic!("expected tmp grant");
            };
            let before = eng.expiry_heap.len();
            eng.release("tmp", "B", tmp.fencing_token, 0).unwrap();
            if eng.expiry_heap.len() < before {
                compacted = true;
                break;
            }
        }
        assert!(compacted, "round {round}: expected compaction to trigger");
        assert_eq!(
            eng.expiry_heap.len(),
            1,
            "round {round}: compaction must emit exactly 1 entry per active lease (no duplicates)"
        );
        assert_eq!(eng.expiry_heap.len(), eng.total_active_leases);
    }

    // Part 2: Pure `renew()` shorten -> extend loop (no release/tick) must also stay bounded
    // because `renew()` invokes `maybe_compact_heap()` after scheduling shorter deadlines.
    let mut renew_compactions = 0usize;
    for step in 1..=25_000u64 {
        let prev_len = eng.expiry_heap.len();
        eng.renew("hot", "A", g.fencing_token, 100_000 - step, 0)
            .unwrap();
        assert!(
            eng.expiry_heap.len() <= 4096,
            "step {step}: expiry_heap exceeded bound: {}",
            eng.expiry_heap.len()
        );
        if eng.expiry_heap.len() < prev_len {
            renew_compactions += 1;
            assert_eq!(eng.expiry_heap.len(), eng.total_active_leases);
        }
        eng.renew("hot", "A", g.fencing_token, 100_000, 0).unwrap();
    }
    assert!(
        renew_compactions >= 5,
        "expected >= 5 renew-driven compactions, saw {renew_compactions}"
    );

    // Final check: lease still expires at exact 100_000 ms!
    assert!(eng.tick(99_999).is_empty());
    let revoked = eng.tick(100_000);
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].fencing_token, g.fencing_token);
    assert_eq!(eng.active_lease_count(), 0);
}

#[test]
fn expiry_heap_compacts_during_request_recall_burst() {
    let cfg = LeaseConfig {
        default_ttl_ms: 100_000,
        max_ttl_ms: 100_000,
        recall_silence_ms: 1_000,
        leader_grace_ms: 10_000,
        max_reentrant_depth: 8,
    };
    let mut eng = LeaseEngine::new(cfg);

    // Create 5000 active leases (threshold = max(4096, 4 * 5000) = 20_000).
    // First churn stale heap entries to sit just under threshold, then recall many leases.
    let mut active_res = Vec::new();
    for i in 0..50usize {
        let name = format!("r-{i}");
        eng.acquire(&name, "A", LeaseMode::Exclusive, 100_000, 0)
            .unwrap();
        active_res.push(name);
    }
    // Push stale entries via shorten-only renewals (not yet triggering compaction).
    let tok0 = FencingToken(1);
    for step in 1..=4_040u64 {
        eng.renew("r-0", "A", tok0, 100_000 - step, 0).unwrap();
    }
    assert!(eng.expiry_heap.len() > 4_080);

    // Recalling all 50 active resources pushes 50 shorter recall deadlines, crossing 4096 and
    // triggering compaction directly from `request_recall_filtered()`.
    for name in &active_res {
        let notices = eng.request_recall(name, 1, 100);
        assert_eq!(notices.len(), 1);
        assert!(eng.expiry_heap.len() <= 4096);
    }
    // After compaction, heap must be small (around 50, certainly << 4096).
    assert!(
        eng.expiry_heap.len() <= active_res.len() * 2,
        "expected compacted heap near active count, got {}",
        eng.expiry_heap.len()
    );
    assert!(eng.tick(1_099).is_empty());
    assert_eq!(eng.tick(1_100).len(), active_res.len());
}
