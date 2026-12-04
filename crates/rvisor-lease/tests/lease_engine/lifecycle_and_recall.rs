use super::*;

// ---------------------------------------------------------------------------
// 1. Injectable Clock
// ---------------------------------------------------------------------------

#[test]
fn clock_system_and_manual_behavior() {
    let sys = SystemClock;
    let t0 = sys.now_unix_ms();
    let t1 = sys.now_unix_ms();
    assert!(t0 > 1_700_000_000_000, "system clock should be unix ms");
    assert!(t1 >= t0);

    let manual = Arc::new(ManualClock::new(100));
    assert_eq!(manual.now_ms(), 100);
    assert_eq!(manual.now_unix_ms(), 100);
    assert_eq!(manual.advance_ms(250), 350);
    assert_eq!(manual.now_ms(), 350);
    manual.set_ms(9_999);
    assert_eq!(manual.now_ms(), 9_999);
    manual.set_ms(12_345);
    assert_eq!(manual.now_ms(), 12_345);

    // Works via dyn Clock + Arc<ManualClock>.
    let dyn_clock: Arc<dyn Clock> = manual.clone();
    assert_eq!(dyn_clock.now_unix_ms(), 12_345);

    // Saturation on overflow: never wraps around.
    manual.set_ms(u64::MAX - 5);
    assert_eq!(manual.advance_ms(100), u64::MAX);
    assert_eq!(manual.now_ms(), u64::MAX);
}

// ---------------------------------------------------------------------------
// 2. Exclusive Lock (Lock) + Lazy Expiry + Monotonicity
// ---------------------------------------------------------------------------

#[test]
fn exclusive_lock_lifecycle_and_lazy_expiry() {
    let mut eng = LeaseEngine::new(cfg_default());

    let g1 = unwrap_grant(eng.acquire("res-1", "A", LeaseMode::Exclusive, 1_000, 100));
    assert_eq!(g1.fencing_token, FencingToken(1));
    assert_eq!(g1.mode, LeaseMode::Exclusive);
    assert_eq!(g1.acquired_at_ms, 100);
    assert_eq!(g1.expires_at_ms, 1_100);
    assert_eq!(g1.reentrant_depth, 1);

    // Same holder re-acquiring Exclusive (or Reentrant/Shared) MUST contend.
    for mode in [
        LeaseMode::Exclusive,
        LeaseMode::Reentrant,
        LeaseMode::Shared,
    ] {
        assert_eq!(
            eng.acquire("res-1", "A", mode, 1_000, 200).unwrap(),
            AcquireOutcome::Contended {
                current_token: FencingToken(1),
                expires_at_ms: 1_100,
                holders: vec!["A".into()],
            }
        );
    }

    // Distinct holder B contends right up to `expires_at_ms - 1`.
    assert_eq!(
        eng.acquire("res-1", "B", LeaseMode::Exclusive, 1_000, 1_099)
            .unwrap(),
        AcquireOutcome::Contended {
            current_token: FencingToken(1),
            expires_at_ms: 1_100,
            holders: vec!["A".into()],
        }
    );

    // Check succeeds at 1_099.
    let ok = eng.check("res-1", "A", g1.fencing_token, 1_099).unwrap();
    assert_eq!(ok.grant, g1);
    assert!(!ok.recall_pending);

    // Renew extends expiry to 1_099 + 2_000 = 3_099.
    let g1_renewed = eng
        .renew("res-1", "A", g1.fencing_token, 2_000, 1_099)
        .unwrap();
    assert_eq!(g1_renewed.fencing_token, FencingToken(1));
    assert_eq!(g1_renewed.expires_at_ms, 3_099);

    // At exactly 3_099 (without tick!), lazy expiry allows B to acquire token 2 immediately.
    let g2 = unwrap_grant(eng.acquire("res-1", "B", LeaseMode::Exclusive, 500, 3_099));
    assert_eq!(g2.fencing_token, FencingToken(2));
    assert_eq!(g2.acquired_at_ms, 3_099);
    assert_eq!(g2.expires_at_ms, 3_599);

    // Clean release of B -> C acquires token 3.
    let rel = eng.release("res-1", "B", g2.fencing_token, 3_200).unwrap();
    assert_eq!(rel.remaining_depth, 0);
    assert!(rel.fully_released);

    let g3 = unwrap_grant(eng.acquire("res-1", "C", LeaseMode::Exclusive, 500, 3_200));
    assert_eq!(g3.fencing_token, FencingToken(3));
}

// ---------------------------------------------------------------------------
// 3. Hazards 1 & 2: Expired vs Taken vs NotHeld + Stale Token Protection
// ---------------------------------------------------------------------------

#[test]
fn hazard1_and_hazard2_expired_vs_taken_vs_not_held() {
    let mut eng = LeaseEngine::new(cfg_default());

    // Unknown resource -> NotHeld.
    assert_eq!(
        eng.check("missing", "A", FencingToken(1), 0),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        eng.renew("missing", "A", FencingToken(1), 100, 0),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        eng.release("missing", "A", FencingToken(1), 0),
        Err(LeaseCheckError::NotHeld)
    );

    // Holder A acquires token 1, expires at t=100.
    let g_a = unwrap_grant(eng.acquire("res", "A", LeaseMode::Exclusive, 100, 0));
    assert_eq!(g_a.fencing_token, FencingToken(1));
    assert_eq!(g_a.expires_at_ms, 100);

    // Invalid zero/future tokens and wrong holder while A is active -> NotHeld.
    assert_eq!(
        eng.check("res", "A", FencingToken::ZERO, 50),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        eng.check("res", "A", FencingToken(99), 50),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        eng.check("res", "B", FencingToken(1), 50),
        Err(LeaseCheckError::NotHeld)
    );

    // At t=105 (NO tick yet!): A expired with NO newer token -> Expired { 100, 1 }.
    assert_eq!(
        eng.check("res", "A", FencingToken(1), 105),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 100,
            last_token: FencingToken(1),
        })
    );
    // Wrong holder checking A's expired token -> NotHeld.
    assert_eq!(
        eng.check("res", "B", FencingToken(1), 105),
        Err(LeaseCheckError::NotHeld)
    );
    // After tick(105), A still gets the exact same Expired { 100, 1 }.
    let revoked = eng.tick(105);
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].holder, "A");
    assert_eq!(revoked[0].fencing_token, FencingToken(1));
    assert_eq!(revoked[0].reason, RevokeReason::Expired);
    assert_eq!(
        eng.check("res", "A", FencingToken(1), 105),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 100,
            last_token: FencingToken(1),
        })
    );
    assert_eq!(
        eng.renew("res", "A", FencingToken(1), 100, 105),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 100,
            last_token: FencingToken(1),
        })
    );
    assert_eq!(
        eng.release("res", "A", FencingToken(1), 105),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 100,
            last_token: FencingToken(1),
        })
    );

    // Holder B acquires token 2 at t=110.
    let g_b = unwrap_grant(eng.acquire("res", "B", LeaseMode::Exclusive, 100, 110));
    assert_eq!(g_b.fencing_token, FencingToken(2));

    // Hazard 2: A with stale token 1 MUST NOT release or renew B's token 2!
    let expected_taken = LeaseCheckError::Taken {
        current_token: FencingToken(2),
        current_holder: "B".into(),
    };
    assert_eq!(
        eng.check("res", "A", FencingToken(1), 115),
        Err(expected_taken.clone())
    );
    assert_eq!(
        eng.renew("res", "A", FencingToken(1), 1_000, 115),
        Err(expected_taken.clone())
    );
    assert_eq!(
        eng.release("res", "A", FencingToken(1), 115),
        Err(expected_taken.clone())
    );
    // B's lease is completely intact!
    assert_eq!(
        eng.check("res", "B", FencingToken(2), 115).unwrap().grant,
        g_b
    );

    // Holder B cleanly releases token 2 at t=120.
    assert!(
        eng.release("res", "B", FencingToken(2), 120)
            .unwrap()
            .fully_released
    );

    // Hazard 1: At t=125 (AFTER B released!), A(token=1) MUST still get Taken { 2, "B" }!
    assert_eq!(
        eng.check("res", "A", FencingToken(1), 125),
        Err(expected_taken.clone())
    );
    // Meanwhile B(token=2), who cleanly released with no subsequent grant, gets NotHeld!
    assert_eq!(
        eng.check("res", "B", FencingToken(2), 125),
        Err(LeaseCheckError::NotHeld)
    );

    // Verify snapshot round-trip preserves Expired/Taken/NotHeld history!
    let snap = eng.encode_snapshot().unwrap();
    let restored = LeaseEngine::decode_snapshot(&snap).unwrap();
    assert_eq!(restored, eng);
    assert_eq!(
        restored.check("res", "A", FencingToken(1), 125),
        Err(expected_taken)
    );
    assert_eq!(
        restored.check("res", "B", FencingToken(2), 125),
        Err(LeaseCheckError::NotHeld)
    );

    // Same holder A re-acquiring gets token 3; stale token 1/2 still rejected as Taken { 3, "A" }.
    let g_a3 = unwrap_grant(eng.acquire("res", "A", LeaseMode::Exclusive, 100, 130));
    assert_eq!(g_a3.fencing_token, FencingToken(3));
    assert_eq!(
        eng.release("res", "A", FencingToken(1), 135),
        Err(LeaseCheckError::Taken {
            current_token: FencingToken(3),
            current_holder: "A".into(),
        })
    );
    assert_eq!(
        eng.check("res", "A", FencingToken(3), 135).unwrap().grant,
        g_a3
    );
}

// ---------------------------------------------------------------------------
// 4. Reentrant Lock (RLock)
// ---------------------------------------------------------------------------

#[test]
fn reentrant_lock_depth_ttl_refresh_and_limits() {
    let mut eng = LeaseEngine::new(cfg_default()); // max_reentrant_depth = 4

    let g1 = unwrap_grant(eng.acquire("rlock", "A", LeaseMode::Reentrant, 1_000, 100));
    assert_eq!(g1.fencing_token, FencingToken(1));
    assert_eq!(g1.reentrant_depth, 1);
    assert_eq!(g1.expires_at_ms, 1_100);

    // Reenter with shorter TTL (200ms at t=200 -> 400 < 1_100) must NOT shrink existing expiry.
    let g2 = unwrap_grant(eng.acquire("rlock", "A", LeaseMode::Reentrant, 200, 200));
    assert_eq!(g2.fencing_token, FencingToken(1));
    assert_eq!(g2.reentrant_depth, 2);
    assert_eq!(g2.acquired_at_ms, 100);
    assert_eq!(g2.expires_at_ms, 1_100);

    // Reenter with longer TTL refreshes expiry to 500 + 2_000 = 2_500.
    let g3 = unwrap_grant(eng.acquire("rlock", "A", LeaseMode::Reentrant, 2_000, 500));
    assert_eq!(g3.fencing_token, FencingToken(1));
    assert_eq!(g3.reentrant_depth, 3);
    assert_eq!(g3.expires_at_ms, 2_500);

    let g4 = unwrap_grant(eng.acquire("rlock", "A", LeaseMode::Reentrant, 2_000, 600));
    assert_eq!(g4.reentrant_depth, 4);
    assert_eq!(g4.expires_at_ms, 2_600);

    // Depth 5 exceeds max_reentrant_depth (4).
    assert_eq!(
        eng.acquire("rlock", "A", LeaseMode::Reentrant, 1_000, 600),
        Err(LeaseError::MaxReentrantDepthExceeded { max: 4 })
    );

    // Same holder trying Exclusive or Shared while holding Reentrant -> Contended.
    assert!(matches!(
        eng.acquire("rlock", "A", LeaseMode::Exclusive, 1_000, 600)
            .unwrap(),
        AcquireOutcome::Contended { .. }
    ));
    assert!(matches!(
        eng.acquire("rlock", "A", LeaseMode::Shared, 1_000, 600)
            .unwrap(),
        AcquireOutcome::Contended { .. }
    ));
    // Other holder B -> Contended.
    assert!(matches!(
        eng.acquire("rlock", "B", LeaseMode::Reentrant, 1_000, 600)
            .unwrap(),
        AcquireOutcome::Contended { .. }
    ));

    // Unwind depth 4 -> 3 -> 2 -> 1 -> 0.
    for expected_rem in [3, 2, 1] {
        let out = eng.release("rlock", "A", FencingToken(1), 700).unwrap();
        assert_eq!(out.remaining_depth, expected_rem);
        assert!(!out.fully_released);
        // B still contends while depth > 0.
        assert!(matches!(
            eng.acquire("rlock", "B", LeaseMode::Reentrant, 1_000, 700)
                .unwrap(),
            AcquireOutcome::Contended { .. }
        ));
    }
    let final_rel = eng.release("rlock", "A", FencingToken(1), 700).unwrap();
    assert_eq!(final_rel.remaining_depth, 0);
    assert!(final_rel.fully_released);

    // Now B acquires token 2 cleanly.
    let gb = unwrap_grant(eng.acquire("rlock", "B", LeaseMode::Reentrant, 1_000, 700));
    assert_eq!(gb.fencing_token, FencingToken(2));
    assert_eq!(gb.reentrant_depth, 1);

    // Expiry resets nested depth back to 1 with a strictly newer token!
    let gb2 = unwrap_grant(eng.acquire("rlock", "B", LeaseMode::Reentrant, 1_000, 750));
    assert_eq!(gb2.reentrant_depth, 2);
    assert_eq!(gb2.expires_at_ms, 1_750);
    let gb_after_exp = unwrap_grant(eng.acquire("rlock", "B", LeaseMode::Reentrant, 500, 1_750));
    assert_eq!(gb_after_exp.fencing_token, FencingToken(3));
    assert_eq!(gb_after_exp.reentrant_depth, 1);

    // max_reentrant_depth == 0 rejects initial Reentrant acquire.
    let mut zero_cfg = cfg_default();
    zero_cfg.max_reentrant_depth = 0;
    let mut eng0 = LeaseEngine::new(zero_cfg);
    assert_eq!(
        eng0.acquire("r", "A", LeaseMode::Reentrant, 1_000, 0),
        Err(LeaseError::MaxReentrantDepthExceeded { max: 0 })
    );
}

// ---------------------------------------------------------------------------
// 5. Shared Lock (RWLock)
// ---------------------------------------------------------------------------

#[test]
fn shared_rwlock_concurrent_readers_independent_ttls_and_writer_exclusion() {
    let mut eng = LeaseEngine::new(cfg_default());

    let mut grants = Vec::new();
    for i in 0..16u64 {
        let holder = format!("reader-{i:02}");
        let ttl = 1_000 + i * 100;
        let g = unwrap_grant(eng.acquire("rw", &holder, LeaseMode::Shared, ttl, 100));
        assert_eq!(g.fencing_token, FencingToken(i + 1));
        assert_eq!(g.expires_at_ms, 100 + ttl);
        grants.push((holder, g));
    }
    assert_eq!(eng.active_lease_count(), 16);

    // Same reader re-acquiring Shared tracks depth and keeps same token.
    let r0_nested = unwrap_grant(eng.acquire("rw", "reader-00", LeaseMode::Shared, 500, 200));
    assert_eq!(r0_nested.fencing_token, FencingToken(1));
    assert_eq!(r0_nested.reentrant_depth, 2);
    assert_eq!(r0_nested.expires_at_ms, 1_100); // preserved longer outer expiry

    // Writer (Exclusive or Reentrant) contends against all 16 sorted readers.
    let contended = eng
        .acquire("rw", "writer", LeaseMode::Exclusive, 1_000, 200)
        .unwrap();
    match contended {
        AcquireOutcome::Contended {
            current_token,
            expires_at_ms,
            holders,
        } => {
            assert_eq!(current_token, FencingToken(16));
            assert_eq!(expires_at_ms, 100 + 1_000 + 15 * 100);
            assert_eq!(holders.len(), 16);
            let mut sorted = holders.clone();
            sorted.sort();
            assert_eq!(holders, sorted);
        }
        other => panic!("expected Contended, got {other:?}"),
    }

    // Reader 0 releases once -> still held (depth 1); releases again -> fully released.
    assert!(
        !eng.release("rw", "reader-00", FencingToken(1), 300)
            .unwrap()
            .fully_released
    );
    assert!(
        eng.release("rw", "reader-00", FencingToken(1), 300)
            .unwrap()
            .fully_released
    );
    assert_eq!(eng.active_lease_count(), 15);

    // Advance time to t=2_000: readers 1..=9 (expires 1_200..=2_000) expire lazily; 10..=15 remain!
    let contended_mid = eng
        .acquire("rw", "writer", LeaseMode::Exclusive, 1_000, 2_000)
        .unwrap();
    match contended_mid {
        AcquireOutcome::Contended { holders, .. } => {
            assert_eq!(holders.len(), 6);
            assert_eq!(holders[0], "reader-10");
            assert_eq!(holders[5], "reader-15");
        }
        other => panic!("expected Contended, got {other:?}"),
    }

    // Advance to t=2_600 (last reader expires at 2_600): writer immediately acquires token 17!
    let gw = unwrap_grant(eng.acquire("rw", "writer", LeaseMode::Exclusive, 1_000, 2_600));
    assert_eq!(gw.fencing_token, FencingToken(17));
    assert_eq!(eng.active_lease_count(), 1);

    // New reader now contends against the writer!
    assert_eq!(
        eng.acquire("rw", "reader-new", LeaseMode::Shared, 1_000, 2_700)
            .unwrap(),
        AcquireOutcome::Contended {
            current_token: FencingToken(17),
            expires_at_ms: 3_600,
            holders: vec!["writer".into()],
        }
    );
}

// ---------------------------------------------------------------------------
// 6. Recall Silence, Progress, Pause, and Leader-Change Grace
// ---------------------------------------------------------------------------

#[test]
fn recall_silence_progress_pause_and_leader_grace() {
    let mut cfg = cfg_default();
    cfg.default_ttl_ms = 100_000;
    cfg.max_ttl_ms = 100_000;
    cfg.recall_silence_ms = 5_000;
    cfg.leader_grace_ms = 10_000;
    let mut eng = LeaseEngine::new(cfg);

    // Case 1: Silent holder revoked after recall_silence_ms (5s); retries do NOT extend deadline.
    let g_dead = unwrap_grant(eng.acquire("dead", "A", LeaseMode::Exclusive, 100_000, 1_000));
    let notices = eng.request_recall("dead", 2, 1_000);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].holder, "A");
    assert_eq!(notices[0].fencing_token, g_dead.fencing_token);
    assert_eq!(notices[0].reason, 2);
    assert_eq!(notices[0].silence_deadline_ms, 6_000);

    // Check shows recall_pending = true; renew MUST NOT clear recall or extend silence deadline!
    let ck = eng.check("dead", "A", g_dead.fencing_token, 4_000).unwrap();
    assert!(ck.recall_pending);
    let _ = eng
        .renew("dead", "A", g_dead.fencing_token, 100_000, 4_000)
        .unwrap();
    assert!(
        eng.check("dead", "A", g_dead.fencing_token, 4_000)
            .unwrap()
            .recall_pending
    );

    // Repeated recall at t=5_999 emits no duplicate notice and does NOT extend deadline.
    assert!(eng.request_recall("dead", 2, 5_999).is_empty());
    assert!(eng.check("dead", "A", g_dead.fencing_token, 5_999).is_ok());

    // At t=6_000: revoked on recall silence timeout!
    assert_eq!(
        eng.check("dead", "A", g_dead.fencing_token, 6_000),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 6_000,
            last_token: g_dead.fencing_token,
        })
    );
    let rev = eng.tick(6_000);
    assert_eq!(rev.len(), 1);
    assert_eq!(rev[0].resource, "dead");
    assert_eq!(rev[0].reason, RevokeReason::RecallTimeout);

    // Case 2: Forward progress extends silence deadline past initial recall_silence_ms.
    let g_prog = unwrap_grant(eng.acquire("huge", "A", LeaseMode::Exclusive, 100_000, 10_000));
    assert_eq!(eng.request_recall("huge", 1, 10_000).len(), 1);

    // Report 2 GiB remaining at t=14_000 -> silence deadline becomes 19_000.
    assert!(eng.report_recall_progress(
        "huge",
        "A",
        g_prog.fencing_token,
        2 * 1024 * 1024 * 1024,
        14_000
    ));
    // Non-decreasing progress (still 2 GiB) at t=16_000 returns false & does NOT extend!
    assert!(!eng.report_recall_progress(
        "huge",
        "A",
        g_prog.fencing_token,
        2 * 1024 * 1024 * 1024,
        16_000
    ));
    // Larger bytes_remaining also rejected.
    assert!(!eng.report_recall_progress(
        "huge",
        "A",
        g_prog.fencing_token,
        3 * 1024 * 1024 * 1024,
        17_000
    ));
    // Still alive at t=18_999.
    assert!(eng.check("huge", "A", g_prog.fencing_token, 18_999).is_ok());
    // Decreasing progress at t=18_500 -> extends to 23_500!
    assert!(eng.report_recall_progress(
        "huge",
        "A",
        g_prog.fencing_token,
        512 * 1024 * 1024,
        18_500
    ));
    assert!(eng.check("huge", "A", g_prog.fencing_token, 23_000).is_ok());
    // Decreasing to 0 counts as forward progress ONCE -> extends to 28_000!
    assert!(eng.report_recall_progress("huge", "A", g_prog.fencing_token, 0, 23_000));
    // Repeated 0 is NOT forward progress -> rejected!
    assert!(!eng.report_recall_progress("huge", "A", g_prog.fencing_token, 0, 24_000));
    assert!(eng.check("huge", "A", g_prog.fencing_token, 27_999).is_ok());
    assert!(
        eng.release("huge", "A", g_prog.fencing_token, 24_000)
            .unwrap()
            .fully_released
    );

    // Case 3: Planned pause (`announce_pause`) excuses silence & TTL until pause_until, revokes on overrun!
    let g_pause = unwrap_grant(eng.acquire("paused", "A", LeaseMode::Exclusive, 5_000, 30_000));
    eng.announce_pause("A", 50_000, 30_000);
    // Smaller pause announcement MUST NOT shrink existing pause.
    eng.announce_pause("A", 40_000, 30_500);
    assert_eq!(eng.request_recall("paused", 5, 31_000).len(), 1);
    // Normal TTL was 35_000, normal recall silence was 36_000; pause excuses until 50_000!
    assert!(eng.tick(49_999).is_empty());
    let ck_p = eng
        .check("paused", "A", g_pause.fencing_token, 49_999)
        .unwrap();
    assert_eq!(ck_p.grant.expires_at_ms, 50_000);
    assert!(ck_p.recall_pending);
    // Overrun at t=50_000 -> revoked!
    let rev_p = eng.tick(50_000);
    assert_eq!(rev_p.len(), 1);
    assert_eq!(rev_p[0].resource, "paused");
    assert_eq!(rev_p[0].reason, RevokeReason::RecallTimeout);

    // Case 4: Leader change grace (`on_leader_change`) extends active lease and recall deadlines!
    let g_lead = unwrap_grant(eng.acquire("leader", "A", LeaseMode::Exclusive, 100_000, 60_000));
    assert_eq!(eng.request_recall("leader", 1, 60_000).len(), 1); // silence deadline = 65_000
    let grace_until = eng.on_leader_change(LeaderTerm(2), 64_000);
    assert_eq!(grace_until, 74_000);
    assert_eq!(eng.leader_term(), LeaderTerm(2));
    assert_eq!(eng.leader_grace_until_ms(), 74_000);

    assert!(eng.tick(73_999).is_empty());
    assert!(
        eng.check("leader", "A", g_lead.fencing_token, 73_999)
            .is_ok()
    );

    let rev_l = eng.tick(74_000);
    assert_eq!(rev_l.len(), 1);
    assert_eq!(rev_l[0].resource, "leader");
    assert_eq!(rev_l[0].reason, RevokeReason::RecallTimeout);
}

#[test]
fn hazard3_effective_deadline_all_orderings_of_base_pause_and_grace() {
    // Verify `effective_deadline = base_deadline.max(pause_until).max(leader_grace_until_ms)`
    // across all 6 strict orderings of (base, pause, grace).
    let cases = [
        (30_000u64, 20_000u64, 10_000u64, 30_000u64),
        (30_000, 10_000, 20_000, 30_000),
        (20_000, 30_000, 10_000, 30_000),
        (10_000, 30_000, 20_000, 30_000),
        (20_000, 10_000, 30_000, 30_000),
        (10_000, 20_000, 30_000, 30_000),
    ];

    for (i, (base_exp, pause_until, grace_until, expected)) in cases.into_iter().enumerate() {
        let cfg = LeaseConfig {
            default_ttl_ms: 1_000,
            max_ttl_ms: 100_000,
            recall_silence_ms: 5_000,
            leader_grace_ms: grace_until,
            max_reentrant_depth: 8,
        };
        let mut eng = LeaseEngine::new(cfg);
        let g = unwrap_grant(eng.acquire("r", "H", LeaseMode::Exclusive, base_exp, 0));
        eng.announce_pause("H", pause_until, 0);
        assert_eq!(eng.on_leader_change(LeaderTerm(1), 0), grace_until);

        // Alive at expected - 1.
        let ok = eng
            .check("r", "H", g.fencing_token, expected - 1)
            .unwrap_or_else(|e| panic!("case {i}: should be alive at {}: {e}", expected - 1));
        assert_eq!(ok.grant.expires_at_ms, expected);
        assert!(eng.tick(expected - 1).is_empty());

        // Expired at exact expected deadline.
        assert_eq!(
            eng.check("r", "H", g.fencing_token, expected),
            Err(LeaseCheckError::Expired {
                expired_at_ms: expected,
                last_token: g.fencing_token,
            })
        );
        let rev = eng.tick(expected);
        assert_eq!(rev.len(), 1, "case {i}");
    }
}

#[test]
fn renew_shorter_ttl_reschedules_tick_accurately() {
    let mut eng = LeaseEngine::new(cfg_default());
    let g = unwrap_grant(eng.acquire("r", "A", LeaseMode::Exclusive, 10_000, 0));
    assert_eq!(g.expires_at_ms, 10_000);

    // Renew with a shorter TTL (500ms at t=100 -> 600ms < 10_000ms).
    let g2 = eng.renew("r", "A", g.fencing_token, 500, 100).unwrap();
    assert_eq!(g2.expires_at_ms, 600);

    assert!(eng.tick(599).is_empty());
    let rev = eng.tick(600);
    assert_eq!(rev.len(), 1);
    assert_eq!(rev[0].fencing_token, g.fencing_token);
    assert_eq!(rev[0].reason, RevokeReason::Expired);
}

#[test]
fn request_recall_except_and_pending_recalls_query() {
    let mut eng = LeaseEngine::new(cfg_default());
    let g1 = unwrap_grant(eng.acquire("f", "A", LeaseMode::Shared, 10_000, 100));
    let g2 = unwrap_grant(eng.acquire("f", "B", LeaseMode::Shared, 10_000, 100));
    let g3 = unwrap_grant(eng.acquire("f", "C", LeaseMode::Shared, 10_000, 100));

    // B requests recall of everyone else (A and C).
    let notices = eng.request_recall_except("f", "B", 7, 200);
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0].holder, "A");
    assert_eq!(notices[0].fencing_token, g1.fencing_token);
    assert_eq!(notices[1].holder, "C");
    assert_eq!(notices[1].fencing_token, g3.fencing_token);

    assert!(
        eng.check("f", "A", g1.fencing_token, 200)
            .unwrap()
            .recall_pending
    );
    assert!(
        !eng.check("f", "B", g2.fencing_token, 200)
            .unwrap()
            .recall_pending
    );
    assert!(
        eng.check("f", "C", g3.fencing_token, 200)
            .unwrap()
            .recall_pending
    );

    let pending = eng.pending_recalls("f", 200);
    assert_eq!(pending, notices);
    assert!(eng.recall_state("f", "A", 200).is_some());
    assert!(eng.recall_state("f", "B", 200).is_none());
}

// ---------------------------------------------------------------------------
// 7. Hazard 4: Validation & Integer Overflow Safety
// ---------------------------------------------------------------------------

#[test]
fn hazard4_validation_ttl_clamping_and_overflow_safety() {
    let mut eng = LeaseEngine::new(cfg_default()); // default=1_000, max=10_000

    assert_eq!(
        eng.acquire("", "A", LeaseMode::Exclusive, 100, 0),
        Err(LeaseError::EmptyResource)
    );
    assert_eq!(
        eng.acquire("r", "", LeaseMode::Exclusive, 100, 0),
        Err(LeaseError::EmptyHolder)
    );
    let too_long = "x".repeat(MAX_KEY_LEN + 1);
    assert_eq!(
        eng.acquire(&too_long, "A", LeaseMode::Exclusive, 100, 0),
        Err(LeaseError::KeyTooLong {
            field: "resource",
            len: MAX_KEY_LEN + 1,
            max: MAX_KEY_LEN,
        })
    );
    assert_eq!(
        eng.acquire("r", &too_long, LeaseMode::Exclusive, 100, 0),
        Err(LeaseError::KeyTooLong {
            field: "holder",
            len: MAX_KEY_LEN + 1,
            max: MAX_KEY_LEN,
        })
    );

    // ttl_ms == 0 maps to config.default_ttl_ms (1_000).
    let g_def = unwrap_grant(eng.acquire("r-def", "A", LeaseMode::Exclusive, 0, 50));
    assert_eq!(g_def.expires_at_ms, 1_050);

    // ttl_ms > max_ttl_ms clamps to max_ttl_ms (10_000).
    let g_max = unwrap_grant(eng.acquire("r-max", "A", LeaseMode::Exclusive, 999_999, 50));
    assert_eq!(g_max.expires_at_ms, 10_050);

    // Overflow on `now_ms + ttl_ms` and `on_leader_change` saturates cleanly at `u64::MAX`.
    let g_sat = unwrap_grant(eng.acquire("r-sat", "A", LeaseMode::Exclusive, 5_000, u64::MAX - 10));
    assert_eq!(g_sat.expires_at_ms, u64::MAX);
    assert_eq!(eng.on_leader_change(LeaderTerm(9), u64::MAX - 10), u64::MAX);

    // Zero default_ttl_ms rejects ttl_ms == 0.
    let mut eng_zero = LeaseEngine::new(LeaseConfig {
        default_ttl_ms: 0,
        max_ttl_ms: 10_000,
        ..LeaseConfig::default()
    });
    assert_eq!(
        eng_zero.acquire("r", "A", LeaseMode::Exclusive, 0, 0),
        Err(LeaseError::InvalidTtl(0))
    );
}
