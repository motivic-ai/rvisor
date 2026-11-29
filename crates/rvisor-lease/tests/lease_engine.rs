#![forbid(unsafe_code)]

//! Comprehensive unit, edge-case, codec-fuzz, and randomized invariant tests for `rvisor-lease`.

use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_lease::{
    AcquireOutcome, CODEC_VERSION, COMMAND_MAGIC, Clock, FencingToken, JobId, LeaderTerm,
    LeaseCheckError, LeaseCheckOk, LeaseCommand, LeaseConfig, LeaseEngine, LeaseError, LeaseEvent,
    LeaseGrant, LeaseMode, MAX_KEY_LEN, ManualClock, RevokeReason, SNAPSHOT_MAGIC, SystemClock,
    VolumeLeaseAdapter, VolumeResourceKey, WireError, decode_command, decode_snapshot,
    encode_command, encode_snapshot, is_supported_codec_version,
};

fn cfg_default() -> LeaseConfig {
    LeaseConfig {
        default_ttl_ms: 1_000,
        max_ttl_ms: 10_000,
        recall_silence_ms: 5_000,
        leader_grace_ms: 10_000,
        max_reentrant_depth: 4,
    }
}

fn unwrap_grant(res: Result<AcquireOutcome, LeaseError>) -> LeaseGrant {
    match res.expect("acquire must succeed") {
        AcquireOutcome::Granted(g) => g,
        other => panic!("expected Granted, got {other:?}"),
    }
}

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
    assert_eq!(manual.now(), 100);
    assert_eq!(manual.now_unix_ms(), 100);
    assert_eq!(manual.advance_ms(250), 350);
    assert_eq!(manual.now(), 350);
    manual.set(9_999);
    assert_eq!(manual.now(), 9_999);
    manual.set_ms(12_345);
    assert_eq!(manual.now(), 12_345);

    // Works via dyn Clock + Arc<ManualClock>.
    let dyn_clock: Arc<dyn Clock> = manual.clone();
    assert_eq!(dyn_clock.now_unix_ms(), 12_345);

    // Saturation on overflow: never wraps around.
    manual.set(u64::MAX - 5);
    assert_eq!(manual.advance_ms(100), u64::MAX);
    assert_eq!(manual.now(), u64::MAX);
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

// ---------------------------------------------------------------------------
// 8. Binary Codec, Corruption Fuzzing, and Canonical Snapshots
// ---------------------------------------------------------------------------

#[test]
fn codec_command_roundtrip_and_corruption_guards() {
    assert!(is_supported_codec_version(CODEC_VERSION));
    assert!(!is_supported_codec_version(0));
    assert!(!is_supported_codec_version(CODEC_VERSION + 1));

    let commands = vec![
        LeaseCommand::Acquire {
            resource: "res/alpha".into(),
            holder: "job-1".into(),
            mode: LeaseMode::Exclusive,
            ttl_ms: 30_000,
            now_ms: 1_000,
        },
        LeaseCommand::Acquire {
            resource: "res/beta".into(),
            holder: "job-2".into(),
            mode: LeaseMode::Reentrant,
            ttl_ms: 5_000,
            now_ms: 2_000,
        },
        LeaseCommand::Acquire {
            resource: "res/gamma".into(),
            holder: "job-3".into(),
            mode: LeaseMode::Shared,
            ttl_ms: 0,
            now_ms: 3_000,
        },
        LeaseCommand::Renew {
            resource: "res/alpha".into(),
            holder: "job-1".into(),
            fencing_token: FencingToken(42),
            ttl_ms: 15_000,
            now_ms: 4_000,
        },
        LeaseCommand::Release {
            resource: "res/alpha".into(),
            holder: "job-1".into(),
            fencing_token: FencingToken(42),
            now_ms: 5_000,
        },
        LeaseCommand::RequestRecall {
            resource: "res/beta".into(),
            reason: 5,
            now_ms: 6_000,
        },
        LeaseCommand::RequestRecallExcept {
            resource: "res/gamma".into(),
            exclude_holder: "job-3".into(),
            reason: 2,
            now_ms: 7_000,
        },
        LeaseCommand::ReportRecallProgress {
            resource: "res/beta".into(),
            holder: "job-2".into(),
            fencing_token: FencingToken(7),
            bytes_remaining: 4096,
            now_ms: 8_000,
        },
        LeaseCommand::AnnouncePause {
            holder: "job-2".into(),
            pause_until_ms: 99_000,
            now_ms: 8_500,
        },
        LeaseCommand::LeaderChange {
            new_term: LeaderTerm(7),
            now_ms: 9_000,
        },
        LeaseCommand::Tick { now_ms: 10_000 },
    ];

    for cmd in &commands {
        let bytes = encode_command(cmd).unwrap();
        assert_eq!(&bytes[..4], &COMMAND_MAGIC);
        assert_eq!(decode_command(&bytes).unwrap(), *cmd);
        assert_eq!(LeaseCommand::decode(&cmd.encode().unwrap()).unwrap(), *cmd);

        // Every truncated prefix MUST fail with BufferTooShort.
        for cut in 0..bytes.len() {
            assert!(
                matches!(
                    decode_command(&bytes[..cut]),
                    Err(WireError::BufferTooShort { .. })
                ),
                "truncated command at {cut} bytes should fail"
            );
        }

        // Appending trailing byte MUST fail with TrailingBytes(1).
        let mut with_trailing = bytes.clone();
        with_trailing.push(0xAA);
        assert_eq!(
            decode_command(&with_trailing),
            Err(WireError::TrailingBytes(1))
        );
    }

    // Bad magic / bad version / bad discriminant.
    let mut bad_magic = encode_command(&LeaseCommand::Tick { now_ms: 1 }).unwrap();
    bad_magic[0] = b'X';
    assert!(matches!(
        decode_command(&bad_magic),
        Err(WireError::InvalidMagic(_))
    ));

    let mut bad_ver = encode_command(&LeaseCommand::Tick { now_ms: 1 }).unwrap();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert_eq!(
        decode_command(&bad_ver),
        Err(WireError::UnsupportedVersion(99))
    );

    let mut bad_tag = encode_command(&LeaseCommand::Tick { now_ms: 1 }).unwrap();
    bad_tag[6] = 250;
    assert_eq!(
        decode_command(&bad_tag),
        Err(WireError::InvalidDiscriminant {
            field: "lease_command",
            value: 250,
        })
    );
}

#[test]
fn snapshot_canonical_determinism_and_corruption_guards() {
    // Build two logically identical engines inserting resources and readers in opposite order.
    let mut e1 = LeaseEngine::new(cfg_default());
    let mut e2 = LeaseEngine::new(cfg_default());

    for (r, h) in [("z-res", "h1"), ("a-res", "h2"), ("m-res", "h3")] {
        e1.acquire(r, h, LeaseMode::Exclusive, 5_000, 100).unwrap();
    }
    for (r, h) in [("m-res", "h3"), ("z-res", "h1"), ("a-res", "h2")] {
        e2.acquire(r, h, LeaseMode::Exclusive, 5_000, 100).unwrap();
    }
    e1.announce_pause("p2", 9_000, 100);
    e1.announce_pause("p1", 8_000, 100);
    e2.announce_pause("p1", 8_000, 100);
    e2.announce_pause("p2", 9_000, 100);

    let s1 = encode_snapshot(&e1).unwrap();
    let s2 = encode_snapshot(&e2).unwrap();
    assert_eq!(&s1[..4], &SNAPSHOT_MAGIC);
    assert_eq!(s1, s2, "canonical snapshot bytes must be order-independent");

    let decoded = decode_snapshot(&s1).unwrap();
    assert_eq!(decoded, e1);

    // Every truncated snapshot prefix fails cleanly without panicking.
    for cut in 0..s1.len() {
        assert!(decode_snapshot(&s1[..cut]).is_err());
    }

    // Trailing byte fails.
    let mut trail = s1.clone();
    trail.push(0);
    assert_eq!(decode_snapshot(&trail), Err(WireError::TrailingBytes(1)));

    // Crafted huge count header fails immediately with BufferTooShort (no OOM!).
    let mut crafted = Vec::new();
    crafted.extend_from_slice(&SNAPSHOT_MAGIC);
    crafted.extend_from_slice(&CODEC_VERSION.to_le_bytes());
    crafted.extend_from_slice(&[0u8; 36 + 16]); // config (36B) + leader state (16B)
    crafted.extend_from_slice(&u32::MAX.to_le_bytes()); // pauses len = u32::MAX
    assert!(matches!(
        decode_snapshot(&crafted),
        Err(WireError::InvalidField(_) | WireError::BufferTooShort { .. })
    ));
}

#[test]
fn heap_compaction_stress_without_tick() {
    let mut eng = LeaseEngine::new(cfg_default());
    for i in 0..20_000u64 {
        let g = unwrap_grant(eng.acquire("hot", "A", LeaseMode::Exclusive, 1_000, i));
        assert_eq!(g.fencing_token, FencingToken(i + 1));
        assert!(
            eng.release("hot", "A", g.fencing_token, i)
                .unwrap()
                .fully_released
        );
    }
    assert_eq!(eng.active_lease_count(), 0);
    assert!(eng.tick(100_000).is_empty());

    // Now acquire a live lease and verify tick reaps it right on time after compaction.
    let g = unwrap_grant(eng.acquire("hot", "B", LeaseMode::Exclusive, 1_000, 100_000));
    assert_eq!(g.fencing_token, FencingToken(20_001));
    assert!(eng.tick(100_999).is_empty());
    let rev = eng.tick(101_000);
    assert_eq!(rev.len(), 1);
    assert_eq!(rev[0].fencing_token, FencingToken(20_001));
}

// ---------------------------------------------------------------------------
// 9. VolumeLeaseAdapter
// ---------------------------------------------------------------------------

#[test]
fn volume_lease_adapter_file_dir_recall_pause_and_leader_grace() {
    let mut vol = VolumeLeaseAdapter::new(5_000, 10_000);
    let job_a = JobId::new(3, 42);
    let job_b = JobId::new(3, 99);

    // Key encoding & round-trip parsing.
    let fkey = VolumeLeaseAdapter::file_resource_key(7, 123);
    assert_eq!(
        VolumeLeaseAdapter::parse_resource_key(&fkey),
        Some(VolumeResourceKey::File {
            volume_id: 7,
            inode: 123,
        })
    );
    let dkey = VolumeLeaseAdapter::dir_resource_key(7, 1);
    assert_eq!(
        VolumeLeaseAdapter::parse_resource_key(&dkey),
        Some(VolumeResourceKey::Dir {
            volume_id: 7,
            dir_inode: 1,
        })
    );
    let hkey = VolumeLeaseAdapter::job_holder_key(job_a);
    assert_eq!(VolumeLeaseAdapter::parse_job_holder_key(&hkey), Some(job_a));

    // Acquire exclusive file lease + directory lease.
    let gf = unwrap_grant(vol.acquire_file_lease(7, 123, job_a, false, 1_000));
    let gd = unwrap_grant(vol.acquire_dir_lease(7, 1, job_a, 1_000));
    assert_eq!(gf.expires_at_ms, u64::MAX);
    assert_eq!(gd.expires_at_ms, u64::MAX);

    // Job B contends on file 123 -> recall excluding B notifies A.
    assert!(matches!(
        vol.acquire_file_lease(7, 123, job_b, false, 2_000).unwrap(),
        AcquireOutcome::Contended { .. }
    ));
    let notices = vol.recall_file(7, 123, Some(job_b), 2, 2_000);
    assert_eq!(notices.len(), 1);
    assert_eq!(
        VolumeLeaseAdapter::parse_job_holder_key(&notices[0].holder),
        Some(job_a)
    );

    // Progress with wrong token fails; progress with right token succeeds!
    assert!(!vol.report_file_recall_progress(7, 123, job_a, FencingToken(999), 1024, 6_000));
    assert!(vol.report_file_recall_progress(7, 123, job_a, gf.fencing_token, 1024, 6_000));
    assert!(vol.tick(10_999).is_empty());

    // Pause protects job A across both file & dir recalls until 25_000.
    vol.announce_job_pause(job_a, 25_000, 10_000);
    assert_eq!(vol.recall_dir(7, 1, Some(job_b), 3, 12_000).len(), 1);
    assert!(vol.tick(24_999).is_empty());

    // Leader change at 24_000 extends grace to 34_000.
    assert_eq!(vol.on_leader_change(LeaderTerm(2), 24_000), 34_000);
    assert!(vol.tick(33_999).is_empty());

    // At 34_000 both file & dir leases are revoked on recall timeout.
    let revoked = vol.tick(34_000);
    assert_eq!(revoked.len(), 2);
    assert!(
        revoked
            .iter()
            .all(|r| r.reason == RevokeReason::RecallTimeout)
    );

    // Now B acquires file 123 cleanly; stale check from A reports Taken!
    let gf_b = unwrap_grant(vol.acquire_file_lease(7, 123, job_b, false, 34_000));
    assert_eq!(gf_b.fencing_token, FencingToken(2));
    assert!(matches!(
        vol.check_file_lease(7, 123, job_a, gf.fencing_token, 34_000),
        Err(LeaseCheckError::Taken {
            current_token: FencingToken(2),
            ..
        })
    ));

    // Clean dir lease acquire + release.
    let gd_b = unwrap_grant(vol.acquire_dir_lease(7, 1, job_b, 34_000));
    assert!(
        vol.check_dir_lease(7, 1, job_b, gd_b.fencing_token, 35_000)
            .is_ok()
    );
    assert!(
        vol.release_dir_lease(7, 1, job_b, gd_b.fencing_token, 35_000)
            .unwrap()
            .fully_released
    );
}

// ---------------------------------------------------------------------------
// 10. Randomized Property / Invariant + WAL Replay + Snapshot Equivalence
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

#[test]
fn randomized_property_invariants_wal_replay_and_snapshot_equivalence() {
    let resources = ["r0", "r1", "r2", "r3"];
    let holders = ["h0", "h1", "h2", "h3", "h4"];

    for seed in 1..=25u64 {
        let mut rng = Rng::new(seed);
        let cfg = LeaseConfig {
            default_ttl_ms: 400,
            max_ttl_ms: 2_000,
            recall_silence_ms: 250,
            leader_grace_ms: 300,
            max_reentrant_depth: 3,
        };
        let mut eng = LeaseEngine::new(cfg.clone());
        let mut wal: Vec<(Vec<u8>, LeaseEvent)> = Vec::new();

        // Track observed fencing tokens and currently known grants for invariant checks.
        let mut max_token_seen: BTreeMap<String, FencingToken> = BTreeMap::new();
        let mut issued_tokens: BTreeMap<String, Vec<(String, FencingToken)>> = BTreeMap::new();
        let mut now_ms: u64 = 1_000;
        let mut term: u64 = 1;

        // Snapshot taken mid-run to verify snapshot + tail WAL replay == full WAL replay!
        let snapshot_step = 150;
        let mut mid_snapshot: Option<(Vec<u8>, usize)> = None;

        for step in 0..400usize {
            // Monotonic clock advance (0..=150 ms).
            now_ms += rng.next_u64() % 151;
            let res = resources[rng.range(resources.len())].to_owned();
            let holder = holders[rng.range(holders.len())].to_owned();

            let cmd = match rng.range(100) {
                0..=35 => {
                    let mode = match rng.range(3) {
                        0 => LeaseMode::Exclusive,
                        1 => LeaseMode::Reentrant,
                        _ => LeaseMode::Shared,
                    };
                    let ttl_ms = match rng.range(5) {
                        0 => 0, // default TTL
                        1 => 100,
                        2 => 350,
                        3 => 900,
                        _ => 5_000, // exceeds max_ttl_ms -> clamped
                    };
                    LeaseCommand::Acquire {
                        resource: res.clone(),
                        holder: holder.clone(),
                        mode,
                        ttl_ms,
                        now_ms,
                    }
                }
                36..=52 => {
                    let tok = pick_token(&mut rng, issued_tokens.get(&res));
                    LeaseCommand::Renew {
                        resource: res.clone(),
                        holder: holder.clone(),
                        fencing_token: tok,
                        ttl_ms: 50 + (rng.next_u64() % 1_000),
                        now_ms,
                    }
                }
                53..=69 => {
                    let tok = pick_token(&mut rng, issued_tokens.get(&res));
                    LeaseCommand::Release {
                        resource: res.clone(),
                        holder: holder.clone(),
                        fencing_token: tok,
                        now_ms,
                    }
                }
                70..=76 => LeaseCommand::RequestRecall {
                    resource: res.clone(),
                    reason: (rng.next_u64() % 8) as u8,
                    now_ms,
                },
                77..=81 => LeaseCommand::RequestRecallExcept {
                    resource: res.clone(),
                    exclude_holder: holder.clone(),
                    reason: (rng.next_u64() % 8) as u8,
                    now_ms,
                },
                82..=87 => {
                    let tok = pick_token(&mut rng, issued_tokens.get(&res));
                    LeaseCommand::ReportRecallProgress {
                        resource: res.clone(),
                        holder: holder.clone(),
                        fencing_token: tok,
                        bytes_remaining: rng.next_u64() % 5,
                        now_ms,
                    }
                }
                88..=91 => LeaseCommand::AnnouncePause {
                    holder: holder.clone(),
                    pause_until_ms: now_ms + (rng.next_u64() % 500),
                    now_ms,
                },
                92..=94 => {
                    let next_term = match rng.range(4) {
                        0 => term,                   // duplicate term (idempotent)
                        1 => term.saturating_sub(1), // stale term (idempotent)
                        _ => {
                            term += 1;
                            term
                        }
                    };
                    LeaseCommand::LeaderChange {
                        new_term: LeaderTerm(next_term),
                        now_ms,
                    }
                }
                _ => LeaseCommand::Tick { now_ms },
            };

            let encoded = cmd.encode().expect("command encode");
            let decoded = LeaseCommand::decode(&encoded).expect("command decode");
            assert_eq!(decoded, cmd);

            let event = eng.apply(decoded);

            // Invariant 1: Fencing token monotonicity per resource on new grants.
            if let LeaseEvent::Acquire(Ok(AcquireOutcome::Granted(grant))) = &event
                && let LeaseCommand::Acquire {
                    resource, holder, ..
                } = &cmd
            {
                let prev_max = max_token_seen
                    .get(resource)
                    .copied()
                    .unwrap_or(FencingToken::ZERO);
                if grant.reentrant_depth == 1 {
                    assert!(
                        grant.fencing_token > prev_max,
                        "seed {seed} step {step}: token {} not > prev {}",
                        grant.fencing_token,
                        prev_max
                    );
                    max_token_seen.insert(resource.clone(), grant.fencing_token);
                    issued_tokens
                        .entry(resource.clone())
                        .or_default()
                        .push((holder.clone(), grant.fencing_token));
                } else {
                    assert!(grant.fencing_token <= prev_max);
                }
                assert!(grant.expires_at_ms > now_ms);
            }

            // Invariant 2: Mutual exclusion & check consistency across all resources/holders.
            for &r in &resources {
                let mut active_modes = Vec::new();
                for (h, tok) in issued_tokens.get(r).into_iter().flatten() {
                    if let Ok(LeaseCheckOk { grant, .. }) = eng.check(r, h, *tok, now_ms) {
                        assert_eq!(grant.fencing_token, *tok);
                        assert!(grant.expires_at_ms > now_ms);
                        active_modes.push((h.as_str(), grant.mode, *tok));
                    }
                }
                // Deduplicate identical (holder, tok) pairs if any (none expected, sanity check).
                if active_modes.len() > 1 {
                    assert!(
                        active_modes.iter().all(|(_, m, _)| *m == LeaseMode::Shared),
                        "seed {seed} step {step} res {r}: mutual exclusion violated: {active_modes:?}"
                    );
                }
                // Stale token check invariant: any non-active token `< max_seen` MUST return Taken!
                if let Some(&max_tok) = max_token_seen.get(r) {
                    for (h, tok) in issued_tokens.get(r).into_iter().flatten() {
                        if *tok < max_tok {
                            match eng.check(r, h, *tok, now_ms) {
                                Ok(_) => {
                                    // Valid only if this is an older still-active Shared reader!
                                    assert!(
                                        active_modes.iter().any(|(ah, am, at)| *ah == h.as_str()
                                            && *am == LeaseMode::Shared
                                            && *at == *tok),
                                        "seed {seed} step {step}: non-Shared older token stayed active"
                                    );
                                }
                                Err(LeaseCheckError::Taken { current_token, .. }) => {
                                    assert_eq!(current_token, max_tok);
                                }
                                Err(other) => {
                                    panic!(
                                        "seed {seed} step {step} res {r}: stale token {tok} (< {max_tok}) returned {other:?} instead of Taken"
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // Invariant 3: `check` read-only view MUST agree identically with post-`tick(now_ms)` on a cloned engine!
            if step % 20 == 0 {
                let mut ticked_clone = eng.clone();
                let _ = ticked_clone.tick(now_ms);
                for &r in &resources {
                    for &check_holder in &holders {
                        for (_, tok) in issued_tokens.get(r).into_iter().flatten() {
                            assert_eq!(
                                eng.check(r, check_holder, *tok, now_ms),
                                ticked_clone.check(r, check_holder, *tok, now_ms),
                                "seed {seed} step {step}: check diverged before vs after tick({now_ms}) on ({r}, {check_holder}, {tok})"
                            );
                        }
                    }
                }
                // After tick(now_ms), no active lease should have an effective deadline <= now_ms
                // (verified by a second tick at the same timestamp returning empty!).
                assert!(
                    ticked_clone.tick(now_ms).is_empty(),
                    "seed {seed} step {step}: second tick({now_ms}) should reap nothing"
                );
            }

            wal.push((encoded, event));

            if step == snapshot_step {
                mid_snapshot = Some((eng.encode_snapshot().unwrap(), wal.len()));
            }
        }

        let final_snapshot = eng.encode_snapshot().unwrap();

        // Invariant 4: Full WAL replay on fresh engine yields identical events & byte-identical snapshot.
        let mut replayed = LeaseEngine::new(cfg);
        for (bytes, expected_event) in &wal {
            let cmd = LeaseCommand::decode(bytes).unwrap();
            let ev = replayed.apply(cmd);
            assert_eq!(
                &ev, expected_event,
                "seed {seed}: WAL replay event mismatch"
            );
        }
        assert_eq!(replayed, eng);
        assert_eq!(
            replayed.encode_snapshot().unwrap(),
            final_snapshot,
            "seed {seed}: WAL replay snapshot bytes diverged"
        );

        // Invariant 5: Snapshot restore at mid-point + tail WAL replay yields identical events & snapshot.
        let (snap_bytes, resume_idx) = mid_snapshot.expect("mid snapshot taken");
        let mut from_snap = LeaseEngine::decode_snapshot(&snap_bytes).unwrap();
        for (bytes, expected_event) in &wal[resume_idx..] {
            let cmd = LeaseCommand::decode(bytes).unwrap();
            let ev = from_snap.apply(cmd);
            assert_eq!(
                &ev, expected_event,
                "seed {seed}: snapshot+tail replay event mismatch"
            );
        }
        assert_eq!(from_snap, eng);
        assert_eq!(
            from_snap.encode_snapshot().unwrap(),
            final_snapshot,
            "seed {seed}: snapshot+tail final snapshot bytes diverged"
        );
    }
}

fn pick_token(rng: &mut Rng, hist: Option<&Vec<(String, FencingToken)>>) -> FencingToken {
    if let Some(list) = hist
        && !list.is_empty()
        && rng.range(5) != 0
    {
        return list[rng.range(list.len())].1;
    }
    FencingToken(rng.next_u64() % 5)
}

#[test]
fn shared_partial_expiry_and_recall_vs_ttl_reason_tiebreak() {
    let mut eng = LeaseEngine::new(cfg_default());

    // Reader A expires at t=2_000, Reader B expires at t=1_000 (token 2 == last_token).
    let ga = unwrap_grant(eng.acquire("rw", "A", LeaseMode::Shared, 2_000, 0));
    let gb = unwrap_grant(eng.acquire("rw", "B", LeaseMode::Shared, 1_000, 0));
    assert_eq!(ga.fencing_token, FencingToken(1));
    assert_eq!(gb.fencing_token, FencingToken(2));

    // At t=1_500 (no tick yet): B is Expired { 1_000, 2 }, while A is still Ok.
    assert_eq!(
        eng.check("rw", "B", gb.fencing_token, 1_500),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 1_000,
            last_token: FencingToken(2),
        })
    );
    assert!(eng.check("rw", "A", ga.fencing_token, 1_500).is_ok());

    // tick(1_500) reaps ONLY B, leaving A active.
    let rev = eng.tick(1_500);
    assert_eq!(rev.len(), 1);
    assert_eq!(rev[0].holder, "B");
    assert_eq!(rev[0].fencing_token, FencingToken(2));
    assert_eq!(rev[0].reason, RevokeReason::Expired);
    assert_eq!(eng.active_lease_count(), 1);

    // B re-acquires Shared -> receives strictly newer token 3.
    let gb2 = unwrap_grant(eng.acquire("rw", "B", LeaseMode::Shared, 1_000, 1_500));
    assert_eq!(gb2.fencing_token, FencingToken(3));
    assert_eq!(eng.active_lease_count(), 2);

    // TTL expiring strictly BEFORE recall silence deadline reports RevokeReason::Expired.
    let g_ttl = unwrap_grant(eng.acquire("ttl-first", "X", LeaseMode::Exclusive, 1_000, 0));
    // Recall silence is 5_000ms -> silence deadline = 5_100, while TTL expires at 1_000!
    assert_eq!(eng.request_recall("ttl-first", 1, 100).len(), 1);
    let rev2 = eng.tick(1_000);
    assert_eq!(rev2.len(), 1);
    assert_eq!(rev2[0].resource, "ttl-first");
    assert_eq!(rev2[0].fencing_token, g_ttl.fencing_token);
    assert_eq!(rev2[0].reason, RevokeReason::Expired);
    assert_eq!(
        eng.check("ttl-first", "X", g_ttl.fencing_token, 1_000),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 1_000,
            last_token: g_ttl.fencing_token,
        })
    );
}

#[test]
fn snapshot_structural_corruption_rejected() {
    let mut eng = LeaseEngine::new(cfg_default());
    let _ = eng
        .acquire("r1", "h1", LeaseMode::Exclusive, 1_000, 0)
        .unwrap();
    let valid = eng.encode_snapshot().unwrap();

    // Corrupt active lease reentrant_depth to 0.
    // Find "h1" in valid snapshot and mutate reentrant_depth (bytes after token(8)+mode(1)+acq(8)+exp(8) = 25).
    let pos_h1 = valid
        .windows(2)
        .rposition(|w| w == b"h1")
        .expect("h1 present");
    let depth_off = pos_h1 + 2 + 8 + 1 + 8 + 8;
    let mut zero_depth = valid.clone();
    zero_depth[depth_off..depth_off + 4].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        decode_snapshot(&zero_depth),
        Err(WireError::InvalidField("active lease reentrant_depth is 0"))
    );

    // Corrupt active lease fencing_token to 99 (> last_token == 1).
    let tok_off = pos_h1 + 2;
    let mut bad_tok = valid.clone();
    bad_tok[tok_off..tok_off + 8].copy_from_slice(&99u64.to_le_bytes());
    assert_eq!(
        decode_snapshot(&bad_tok),
        Err(WireError::InvalidField(
            "active lease fencing token out of range"
        ))
    );

    // Corrupt string UTF-8 bytes in resource name.
    let pos_r1 = valid
        .windows(2)
        .position(|w| w == b"r1")
        .expect("r1 present");
    let mut bad_utf8 = valid.clone();
    bad_utf8[pos_r1] = 0xFF;
    bad_utf8[pos_r1 + 1] = 0xFE;
    assert_eq!(
        decode_snapshot(&bad_utf8),
        Err(WireError::InvalidField("resource"))
    );
}

// ---------------------------------------------------------------------------
// 11. Targeted Critic Review Regression Tests (Blocking #1–#5, Major #6–#8, Minor #9–#12)
// ---------------------------------------------------------------------------

#[test]
fn regression_blocking1_recall_progress_requires_matching_fencing_token() {
    let mut eng = LeaseEngine::new(cfg_default()); // recall_silence_ms = 5_000

    // Acquire token 1, recall, release, then SAME holder A re-acquires token 2 and is recalled.
    let g1 = unwrap_grant(eng.acquire("res", "A", LeaseMode::Exclusive, 10_000, 0));
    assert_eq!(g1.fencing_token, FencingToken(1));
    assert!(
        eng.release("res", "A", g1.fencing_token, 100)
            .unwrap()
            .fully_released
    );

    let g2 = unwrap_grant(eng.acquire("res", "A", LeaseMode::Exclusive, 10_000, 200));
    assert_eq!(g2.fencing_token, FencingToken(2));
    let notices = eng.request_recall("res", 1, 200);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].silence_deadline_ms, 5_200);

    // Zero, stale (tok 1 from same holder!), and future tokens MUST be rejected and NOT extend!
    for bad_tok in [FencingToken::ZERO, g1.fencing_token, FencingToken(99)] {
        assert!(!eng.report_recall_progress("res", "A", bad_tok, 1_024, 4_000));
        let cmd = LeaseCommand::ReportRecallProgress {
            resource: "res".into(),
            holder: "A".into(),
            fencing_token: bad_tok,
            bytes_remaining: 512,
            now_ms: 4_500,
        };
        let decoded = LeaseCommand::decode(&cmd.encode().unwrap()).unwrap();
        assert_eq!(decoded, cmd);
        assert_eq!(eng.apply(decoded), LeaseEvent::RecallProgress(false));
    }
    // Silence deadline must remain 5_200 (not extended by any bad token).
    assert!(eng.check("res", "A", g2.fencing_token, 5_199).is_ok());
    assert_eq!(
        eng.check("res", "A", g2.fencing_token, 5_200),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 5_200,
            last_token: g2.fencing_token,
        })
    );

    // Matching token via WAL command succeeds and extends silence deadline.
    let g3 = unwrap_grant(eng.acquire("res", "A", LeaseMode::Exclusive, 10_000, 6_000));
    assert_eq!(g3.fencing_token, FencingToken(3));
    assert_eq!(eng.request_recall("res", 1, 6_000).len(), 1); // deadline = 11_000
    let ok_cmd = LeaseCommand::ReportRecallProgress {
        resource: "res".into(),
        holder: "A".into(),
        fencing_token: g3.fencing_token,
        bytes_remaining: 1_024,
        now_ms: 10_000,
    };
    let decoded = LeaseCommand::decode(&ok_cmd.encode().unwrap()).unwrap();
    assert_eq!(eng.apply(decoded), LeaseEvent::RecallProgress(true));
    assert!(eng.check("res", "A", g3.fencing_token, 14_999).is_ok());
    assert!(eng.check("res", "A", g3.fencing_token, 15_000).is_err());
    assert_eq!(eng.tick(15_000).len(), 1);

    // Shared mode: holder X presenting holder Y's active token MUST be rejected.
    let gx = unwrap_grant(eng.acquire("rw", "X", LeaseMode::Shared, 10_000, 20_000));
    let gy = unwrap_grant(eng.acquire("rw", "Y", LeaseMode::Shared, 10_000, 20_000));
    assert_eq!(eng.request_recall("rw", 2, 20_000).len(), 2); // deadline = 25_000
    assert!(!eng.report_recall_progress("rw", "X", gy.fencing_token, 100, 24_000));
    assert!(!eng.report_recall_progress("rw", "Y", gx.fencing_token, 100, 24_000));
    assert_eq!(eng.tick(25_000).len(), 2);
}

#[test]
fn regression_blocking2_recall_progress_no_infinite_extension_on_repeated_zero() {
    let mut cfg = cfg_default();
    cfg.default_ttl_ms = 100_000;
    cfg.max_ttl_ms = 100_000;
    cfg.recall_silence_ms = 5_000;
    let mut eng = LeaseEngine::new(cfg);

    // Case A: decreasing to 0 extends ONCE, repeated 0 reports NEVER extend again.
    let g1 = unwrap_grant(eng.acquire("r1", "A", LeaseMode::Exclusive, 100_000, 0));
    assert_eq!(eng.request_recall("r1", 1, 0).len(), 1); // deadline = 5_000
    assert!(eng.report_recall_progress("r1", "A", g1.fencing_token, 1_024, 2_000)); // deadline = 7_000
    assert!(eng.report_recall_progress("r1", "A", g1.fencing_token, 0, 6_000)); // strict decrease -> deadline = 11_000
    // Repeated 0s MUST be rejected!
    assert!(!eng.report_recall_progress("r1", "A", g1.fencing_token, 0, 8_000));
    assert!(!eng.report_recall_progress("r1", "A", g1.fencing_token, 0, 10_500));
    assert!(!eng.report_recall_progress("r1", "A", g1.fencing_token, 0, 10_999));

    assert!(eng.check("r1", "A", g1.fencing_token, 10_999).is_ok());
    let rev = eng.tick(11_000);
    assert_eq!(rev.len(), 1);
    assert_eq!(rev[0].resource, "r1");
    assert_eq!(rev[0].reason, RevokeReason::RecallTimeout);

    // Case B: first progress report is 0 -> accepted ONCE, second 0 -> rejected and times out!
    let g2 = unwrap_grant(eng.acquire("r2", "A", LeaseMode::Exclusive, 100_000, 20_000));
    assert_eq!(eng.request_recall("r2", 1, 20_000).len(), 1); // deadline = 25_000
    assert!(eng.report_recall_progress("r2", "A", g2.fencing_token, 0, 21_000)); // deadline = 26_000
    assert!(!eng.report_recall_progress("r2", "A", g2.fencing_token, 0, 24_000)); // rejected!
    assert!(eng.tick(25_999).is_empty());
    let rev2 = eng.tick(26_000);
    assert_eq!(rev2.len(), 1);
    assert_eq!(rev2[0].resource, "r2");
    assert_eq!(rev2[0].reason, RevokeReason::RecallTimeout);
}

#[test]
fn regression_blocking4_announce_pause_never_resurrects_expired_leases() {
    let mut cfg = cfg_default();
    cfg.max_ttl_ms = 100_000;
    let mut eng = LeaseEngine::new(cfg.clone());

    // Exact scenario: A expires at 1_000 -> check(5_000) is Expired ->
    // announce_pause("A", 20_000, now=5_001) -> check(5_002) MUST remain Expired!
    let g_exp = unwrap_grant(eng.acquire("r-exp", "A", LeaseMode::Exclusive, 1_000, 0));
    // Also give A a still-live lease expiring at 10_000, and B an expired lease expiring at 2_000.
    let g_live = unwrap_grant(eng.acquire("r-live", "A", LeaseMode::Exclusive, 10_000, 0));
    let g_other = unwrap_grant(eng.acquire("r-other", "B", LeaseMode::Exclusive, 2_000, 0));

    let expected_exp = Err(LeaseCheckError::Expired {
        expired_at_ms: 1_000,
        last_token: g_exp.fencing_token,
    });
    assert_eq!(
        eng.check("r-exp", "A", g_exp.fencing_token, 5_000),
        expected_exp
    );

    // Clone to verify exact pre-/post-tick equivalence for A's leases.
    let mut eng_ticked = eng.clone();
    let pre_rev = eng_ticked.tick(5_000);
    assert_eq!(pre_rev.len(), 2); // r-exp (A) and r-other (B)

    // Announce pause for A at now=5_001 until 20_000.
    eng.announce_pause("A", 20_000, 5_001);
    eng_ticked.announce_pause("A", 20_000, 5_001);

    // A's expired lease MUST remain Expired at 5_002 (never resurrected!) and match post-tick!
    assert_eq!(
        eng.check("r-exp", "A", g_exp.fencing_token, 5_002),
        expected_exp
    );
    assert_eq!(
        eng_ticked.check("r-exp", "A", g_exp.fencing_token, 5_002),
        expected_exp
    );

    // A's still-live lease IS extended to 20_000.
    let live_ok = eng
        .check("r-live", "A", g_live.fencing_token, 5_002)
        .unwrap();
    assert_eq!(live_ok.grant.expires_at_ms, 20_000);
    assert_eq!(
        eng_ticked
            .check("r-live", "A", g_live.fencing_token, 5_002)
            .unwrap(),
        live_ok
    );

    // B's expired lease was NOT silently eaten by A's announce_pause: tick(5_002) still reports B!
    assert_eq!(
        eng.check("r-other", "B", g_other.fencing_token, 5_002),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 2_000,
            last_token: g_other.fencing_token,
        })
    );
    let rev_after = eng.tick(5_002);
    assert_eq!(rev_after.len(), 1);
    assert_eq!(rev_after[0].resource, "r-other");
    assert_eq!(rev_after[0].holder, "B");
    assert_eq!(rev_after[0].reason, RevokeReason::Expired);
    assert_eq!(eng, eng_ticked);

    // Second non-overlapping pause after an earlier pause expired must preserve the earlier
    // pause's expired_at_ms (3_000) and never resurrect or shift expired_at_ms back to base (1_000).
    let mut eng2 = LeaseEngine::new(cfg.clone());
    let g_p = unwrap_grant(eng2.acquire("r-p", "A", LeaseMode::Exclusive, 1_000, 0));
    eng2.announce_pause("A", 3_000, 500);
    assert_eq!(
        eng2.check("r-p", "A", g_p.fencing_token, 4_000),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 3_000,
            last_token: g_p.fencing_token,
        })
    );
    eng2.announce_pause("A", 20_000, 4_001);
    assert_eq!(
        eng2.check("r-p", "A", g_p.fencing_token, 4_002),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 3_000,
            last_token: g_p.fencing_token,
        })
    );

    // Recalled lease that timed out before announce_pause MUST NOT be resurrected either.
    let mut eng3 = LeaseEngine::new(cfg);
    let g_rec = unwrap_grant(eng3.acquire("r-rec", "A", LeaseMode::Exclusive, 100_000, 0));
    assert_eq!(eng3.request_recall("r-rec", 1, 0).len(), 1); // silence deadline = 5_000
    assert_eq!(
        eng3.check("r-rec", "A", g_rec.fencing_token, 6_000),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 5_000,
            last_token: g_rec.fencing_token,
        })
    );
    eng3.announce_pause("A", 50_000, 6_001);
    assert_eq!(
        eng3.check("r-rec", "A", g_rec.fencing_token, 6_002),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 5_000,
            last_token: g_rec.fencing_token,
        })
    );
}

struct RawActiveLease<'a> {
    holder: &'a str,
    token: u64,
    mode: u8,
    acquired_at_ms: u64,
    expires_at_ms: u64,
    reentrant_depth: u32,
}

fn build_single_resource_snapshot(
    res_name: &str,
    last_token: u64,
    last_holder: &str,
    last_disp: (u8, Option<u64>),
    active: &[RawActiveLease<'_>],
) -> Vec<u8> {
    let mut buf = Vec::new();
    let put_str = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    };
    buf.extend_from_slice(&SNAPSHOT_MAGIC);
    buf.extend_from_slice(&CODEC_VERSION.to_le_bytes());
    // Config: default=1000, max=10000, recall=5000, grace=10000, depth=4
    buf.extend_from_slice(&1_000u64.to_le_bytes());
    buf.extend_from_slice(&10_000u64.to_le_bytes());
    buf.extend_from_slice(&5_000u64.to_le_bytes());
    buf.extend_from_slice(&10_000u64.to_le_bytes());
    buf.extend_from_slice(&4u32.to_le_bytes());
    // Leader state
    buf.extend_from_slice(&0u64.to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes());
    // 0 pauses
    buf.extend_from_slice(&0u32.to_le_bytes());
    // 1 resource
    buf.extend_from_slice(&1u32.to_le_bytes());
    put_str(&mut buf, res_name);
    buf.extend_from_slice(&last_token.to_le_bytes());
    put_str(&mut buf, last_holder);
    buf.push(last_disp.0);
    if let Some(exp) = last_disp.1 {
        buf.extend_from_slice(&exp.to_le_bytes());
    }
    buf.extend_from_slice(&(active.len() as u32).to_le_bytes());
    for lease in active {
        put_str(&mut buf, lease.holder);
        buf.extend_from_slice(&lease.token.to_le_bytes());
        buf.push(lease.mode);
        buf.extend_from_slice(&lease.acquired_at_ms.to_le_bytes());
        buf.extend_from_slice(&lease.expires_at_ms.to_le_bytes());
        buf.extend_from_slice(&lease.reentrant_depth.to_le_bytes());
        buf.push(0); // recall absent
    }
    buf
}

#[test]
fn regression_blocking5_decode_snapshot_structural_validation() {
    // 1. Exclusive lease with reentrant_depth != 1 (e.g. depth = 2) rejected.
    let excl_depth2 = build_single_resource_snapshot(
        "r1",
        1,
        "h1",
        (0, None),
        &[RawActiveLease {
            holder: "h1",
            token: 1,
            mode: LeaseMode::Exclusive.as_u8(),
            acquired_at_ms: 0,
            expires_at_ms: 1_000,
            reentrant_depth: 2,
        }],
    );
    assert_eq!(
        decode_snapshot(&excl_depth2),
        Err(WireError::InvalidField(
            "exclusive active lease reentrant_depth must be 1"
        ))
    );

    // 2. last_token == 0 with non-empty last_holder rejected.
    let zero_tok_holder = build_single_resource_snapshot("r1", 0, "ghost", (1, None), &[]);
    assert_eq!(
        decode_snapshot(&zero_tok_holder),
        Err(WireError::InvalidField(
            "zero last_token with non-empty last_holder"
        ))
    );

    // 3. last_token == 0 with Active disposition rejected.
    let zero_tok_active = build_single_resource_snapshot("r1", 0, "", (0, None), &[]);
    assert_eq!(
        decode_snapshot(&zero_tok_active),
        Err(WireError::InvalidField(
            "zero last_token must have Released disposition"
        ))
    );

    // 4. last_token == 0 with Expired disposition rejected.
    let zero_tok_expired = build_single_resource_snapshot("r1", 0, "", (2, Some(500)), &[]);
    assert_eq!(
        decode_snapshot(&zero_tok_expired),
        Err(WireError::InvalidField(
            "zero last_token must have Released disposition"
        ))
    );

    // 5. last_token present in active, but held by a DIFFERENT holder than last_holder -> rejected.
    let holder_mismatch = build_single_resource_snapshot(
        "r1",
        1,
        "other",
        (0, None),
        &[RawActiveLease {
            holder: "h1",
            token: 1,
            mode: LeaseMode::Exclusive.as_u8(),
            acquired_at_ms: 0,
            expires_at_ms: 1_000,
            reentrant_depth: 1,
        }],
    );
    assert_eq!(
        decode_snapshot(&holder_mismatch),
        Err(WireError::InvalidField(
            "active lease for last_token does not match last_holder"
        ))
    );

    // 6. last_token present in active, but last_disposition == Released -> rejected.
    let active_but_released = build_single_resource_snapshot(
        "r1",
        1,
        "h1",
        (1, None),
        &[RawActiveLease {
            holder: "h1",
            token: 1,
            mode: LeaseMode::Exclusive.as_u8(),
            acquired_at_ms: 0,
            expires_at_ms: 1_000,
            reentrant_depth: 1,
        }],
    );
    assert_eq!(
        decode_snapshot(&active_but_released),
        Err(WireError::InvalidField(
            "active last_token must have Active disposition"
        ))
    );

    // 7. last_token present in active, but last_disposition == Expired -> rejected.
    let active_but_expired = build_single_resource_snapshot(
        "r1",
        1,
        "h1",
        (2, Some(500)),
        &[RawActiveLease {
            holder: "h1",
            token: 1,
            mode: LeaseMode::Exclusive.as_u8(),
            acquired_at_ms: 0,
            expires_at_ms: 1_000,
            reentrant_depth: 1,
        }],
    );
    assert_eq!(
        decode_snapshot(&active_but_expired),
        Err(WireError::InvalidField(
            "active last_token must have Active disposition"
        ))
    );

    // 8. last_token NOT present in active (empty active), but last_disposition == Active -> rejected.
    let empty_but_active = build_single_resource_snapshot("r1", 1, "h1", (0, None), &[]);
    assert_eq!(
        decode_snapshot(&empty_but_active),
        Err(WireError::InvalidField(
            "Active disposition without active last_token"
        ))
    );

    // 9. Shared mode: older token 1 active, last_token 2 NOT active, but last_disposition == Active -> rejected.
    let shared_missing_last_but_active = build_single_resource_snapshot(
        "rw",
        2,
        "h2",
        (0, None),
        &[RawActiveLease {
            holder: "h1",
            token: 1,
            mode: LeaseMode::Shared.as_u8(),
            acquired_at_ms: 0,
            expires_at_ms: 1_000,
            reentrant_depth: 1,
        }],
    );
    assert_eq!(
        decode_snapshot(&shared_missing_last_but_active),
        Err(WireError::InvalidField(
            "Active disposition without active last_token"
        ))
    );

    // 10. Valid Shared snapshot where last_token 2 was Released while older token 1 stays active -> accepted!
    let shared_valid = build_single_resource_snapshot(
        "rw",
        2,
        "h2",
        (1, None),
        &[RawActiveLease {
            holder: "h1",
            token: 1,
            mode: LeaseMode::Shared.as_u8(),
            acquired_at_ms: 0,
            expires_at_ms: 1_000,
            reentrant_depth: 1,
        }],
    );
    let restored = decode_snapshot(&shared_valid).expect("valid shared snapshot must decode");
    assert!(restored.check("rw", "h1", FencingToken(1), 500).is_ok());
    assert_eq!(
        restored.check("rw", "h2", FencingToken(2), 500),
        Err(LeaseCheckError::NotHeld)
    );
}

#[test]
fn regression_major6_on_leader_change_idempotent_on_duplicate_and_stale_terms() {
    let mut eng = LeaseEngine::new(cfg_default()); // leader_grace_ms = 10_000
    let g = unwrap_grant(eng.acquire("r", "A", LeaseMode::Exclusive, 1_000, 0));

    // Term 0 (<= initial LeaderTerm(0)) is a no-op and must NOT extend grace.
    assert_eq!(eng.on_leader_change(LeaderTerm(0), 500), 0);
    assert_eq!(eng.leader_term(), LeaderTerm(0));
    assert_eq!(eng.leader_grace_until_ms(), 0);

    // Advance to term 3 at t=1_000 -> grace = 11_000.
    assert_eq!(eng.on_leader_change(LeaderTerm(3), 1_000), 11_000);
    assert_eq!(eng.leader_term(), LeaderTerm(3));
    assert_eq!(eng.leader_grace_until_ms(), 11_000);

    // Duplicate term 3 at t=9_000 MUST NOT extend grace to 19_000!
    assert_eq!(eng.on_leader_change(LeaderTerm(3), 9_000), 11_000);
    assert_eq!(eng.leader_term(), LeaderTerm(3));
    assert_eq!(eng.leader_grace_until_ms(), 11_000);

    // Stale term 2 at t=9_500 MUST NOT extend grace either!
    assert_eq!(eng.on_leader_change(LeaderTerm(2), 9_500), 11_000);
    assert_eq!(
        eng.apply(LeaseCommand::LeaderChange {
            new_term: LeaderTerm(3),
            now_ms: 9_999,
        }),
        LeaseEvent::LeaderChanged {
            new_term: LeaderTerm(3),
            grace_until_ms: 11_000,
        }
    );

    // Lease expires right at 11_000 (proving duplicate/stale terms did not push grace out).
    assert!(eng.check("r", "A", g.fencing_token, 10_999).is_ok());
    assert_eq!(
        eng.check("r", "A", g.fencing_token, 11_000),
        Err(LeaseCheckError::Expired {
            expired_at_ms: 11_000,
            last_token: g.fencing_token,
        })
    );

    // Strictly newer term 4 at t=10_000 extends grace to 20_000.
    assert_eq!(eng.on_leader_change(LeaderTerm(4), 10_000), 20_000);
    assert_eq!(eng.leader_term(), LeaderTerm(4));
}

#[test]
fn regression_major7_acquire_does_not_leak_phantom_resource_entry() {
    let mut cfg = cfg_default();
    cfg.max_reentrant_depth = 0;
    let mut eng = LeaseEngine::new(cfg);

    assert_eq!(
        eng.acquire("phantom-res", "A", LeaseMode::Reentrant, 1_000, 0),
        Err(LeaseError::MaxReentrantDepthExceeded { max: 0 })
    );
    assert_eq!(eng.tracked_resource_count(), 0);
    assert_eq!(eng.active_lease_count(), 0);

    // Verify snapshot round-trip also contains zero resources.
    let snap = eng.encode_snapshot().unwrap();
    let restored = LeaseEngine::decode_snapshot(&snap).unwrap();
    assert_eq!(restored.tracked_resource_count(), 0);
    assert_eq!(restored, eng);

    // Clarified semantics for Shared with max_reentrant_depth == 0:
    // Distinct holders can acquire depth 1, while same-holder nesting is forbidden.
    let ga = unwrap_grant(eng.acquire("shared-res", "A", LeaseMode::Shared, 1_000, 0));
    assert_eq!(ga.reentrant_depth, 1);
    let gb = unwrap_grant(eng.acquire("shared-res", "B", LeaseMode::Shared, 1_000, 0));
    assert_eq!(gb.reentrant_depth, 1);
    assert_eq!(
        eng.acquire("shared-res", "A", LeaseMode::Shared, 1_000, 0),
        Err(LeaseError::MaxReentrantDepthExceeded { max: 0 })
    );
}

#[test]
fn regression_major8_wrong_holder_on_active_shared_token_returns_not_held() {
    let mut eng = LeaseEngine::new(cfg_default());

    let ga = unwrap_grant(eng.acquire("rw", "A", LeaseMode::Shared, 1_000, 0));
    let gb = unwrap_grant(eng.acquire("rw", "B", LeaseMode::Shared, 2_000, 0));
    assert_eq!(ga.fencing_token, FencingToken(1));
    assert_eq!(gb.fencing_token, FencingToken(2));

    // At t=500 both A (tok 1) and B (tok 2) are active.
    // Unrelated holder C AND concurrent holder B presenting A's active tok 1 MUST get NotHeld (NOT Taken)!
    for wrong_holder in ["C", "B"] {
        assert_eq!(
            eng.check("rw", wrong_holder, ga.fencing_token, 500),
            Err(LeaseCheckError::NotHeld)
        );
        assert_eq!(
            eng.renew("rw", wrong_holder, ga.fencing_token, 1_000, 500),
            Err(LeaseCheckError::NotHeld)
        );
        assert_eq!(
            eng.release("rw", wrong_holder, ga.fencing_token, 500),
            Err(LeaseCheckError::NotHeld)
        );
    }
    // And A presenting B's active tok 2 MUST also get NotHeld!
    assert_eq!(
        eng.check("rw", "A", gb.fencing_token, 500),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        eng.renew("rw", "A", gb.fencing_token, 1_000, 500),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        eng.release("rw", "A", gb.fencing_token, 500),
        Err(LeaseCheckError::NotHeld)
    );

    // Also verify ActiveHolders::Single after B releases tok 2 and snapshot round-trip
    // (where A holds active tok 1 while last_token == 2).
    let mut eng_single = eng.clone();
    assert!(
        eng_single
            .release("rw", "B", gb.fencing_token, 500)
            .unwrap()
            .fully_released
    );
    let mut restored_single =
        LeaseEngine::decode_snapshot(&eng_single.encode_snapshot().unwrap()).unwrap();
    assert_eq!(
        restored_single.check("rw", "C", ga.fencing_token, 500),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        restored_single.renew("rw", "C", ga.fencing_token, 1_000, 500),
        Err(LeaseCheckError::NotHeld)
    );
    assert_eq!(
        restored_single.release("rw", "C", ga.fencing_token, 500),
        Err(LeaseCheckError::NotHeld)
    );

    // At t=1_500, A's tok 1 has expired while B's tok 2 is active:
    // Both BEFORE and AFTER tick(1_500), C checking expired tok 1 MUST agree (Taken { 2, "B" }).
    let expected_taken = Err(LeaseCheckError::Taken {
        current_token: FencingToken(2),
        current_holder: "B".into(),
    });
    assert_eq!(
        eng.check("rw", "C", ga.fencing_token, 1_500),
        expected_taken
    );
    let rev = eng.tick(1_500);
    assert_eq!(rev.len(), 1);
    assert_eq!(rev[0].holder, "A");
    assert_eq!(
        eng.check("rw", "C", ga.fencing_token, 1_500),
        expected_taken
    );
}

#[test]
fn regression_minor_hex_validation_randomized_determinism_and_u64_max() {
    // Minor #10: strict lowercase hex validation rejects leading `+`, uppercase hex, bad lengths.
    let valid_job = VolumeLeaseAdapter::job_holder_key(JobId::new(0x00ab, 0x0123_4567_89ab_cdef));
    assert_eq!(valid_job, "job:00ab:0123456789abcdef");
    assert_eq!(
        VolumeLeaseAdapter::parse_job_holder_key(&valid_job),
        Some(JobId::new(0x00ab, 0x0123_4567_89ab_cdef))
    );
    for bad_job in [
        "job:+0ab:0123456789abcdef",
        "job:00AB:0123456789abcdef",
        "job:00ab:+123456789abcdef",
        "job:00ab:0123456789ABCDEF",
        "job:-0ab:0123456789abcdef",
        "job:0ab:0123456789abcdef",
        "job:00ab:0123456789abcde",
        "bad:00ab:0123456789abcdef",
    ] {
        assert_eq!(
            VolumeLeaseAdapter::parse_job_holder_key(bad_job),
            None,
            "should reject invalid job holder key: {bad_job}"
        );
    }

    let valid_file =
        VolumeLeaseAdapter::file_resource_key(0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210);
    assert_eq!(
        VolumeLeaseAdapter::parse_resource_key(&valid_file),
        Some(VolumeResourceKey::File {
            volume_id: 0x0123_4567_89ab_cdef,
            inode: 0xfedc_ba98_7654_3210,
        })
    );
    for bad_res in [
        "vol:+123456789abcdef:f:fedcba9876543210",
        "vol:0123456789ABCDEF:f:fedcba9876543210",
        "vol:0123456789abcdef:f:+edcba9876543210",
        "vol:0123456789abcdef:f:FEDCBA9876543210",
        "vol:0123456789abcdef:d:FEDCBA9876543210",
        "vol:0123456789abcdef:x:fedcba9876543210",
        "vol:0123456789abcde:f:fedcba9876543210",
    ] {
        assert_eq!(
            VolumeLeaseAdapter::parse_resource_key(bad_res),
            None,
            "should reject invalid resource key: {bad_res}"
        );
    }

    // Minor #9: Two separately constructed LeaseEngines (distinct randomized FastBuildHasher seeds)
    // produce byte-identical snapshots and identically ordered outputs.
    let mut e1 = LeaseEngine::new(cfg_default());
    let mut e2 = LeaseEngine::new(cfg_default());
    let pairs: Vec<(String, String)> = (0..32)
        .map(|i| (format!("res-{i:02}"), format!("holder-{i:02}")))
        .collect();
    for (r, h) in &pairs {
        e1.acquire(r, h, LeaseMode::Shared, 2_000, 100).unwrap();
        e1.acquire("shared-all", h, LeaseMode::Shared, 2_000, 100)
            .unwrap();
    }
    for (r, h) in pairs.iter().rev() {
        e2.acquire(r, h, LeaseMode::Shared, 2_000, 100).unwrap();
    }
    // Acquire shared-all in same holder order for identical tokens, while resources are opposite.
    for (_, h) in &pairs {
        e2.acquire("shared-all", h, LeaseMode::Shared, 2_000, 100)
            .unwrap();
    }
    assert_eq!(
        e1.acquire("shared-all", "writer", LeaseMode::Exclusive, 1_000, 200)
            .unwrap(),
        e2.acquire("shared-all", "writer", LeaseMode::Exclusive, 1_000, 200)
            .unwrap()
    );
    assert_eq!(
        e1.request_recall("shared-all", 1, 200),
        e2.request_recall("shared-all", 1, 200)
    );
    assert_eq!(e1.encode_snapshot().unwrap(), e2.encode_snapshot().unwrap());
    assert_eq!(e1.tick(5_000), e2.tick(5_000));

    // Minor #12: `now_ms == u64::MAX` saturation boundary behaves cleanly without panic
    // and preserves pre-/post-tick equivalence.
    let mut eng_max = LeaseEngine::new(cfg_default());
    let g_max = unwrap_grant(eng_max.acquire("r", "A", LeaseMode::Exclusive, 1_000, u64::MAX));
    assert_eq!(g_max.expires_at_ms, u64::MAX);
    let expected_at_max = Err(LeaseCheckError::Expired {
        expired_at_ms: u64::MAX,
        last_token: g_max.fencing_token,
    });
    assert_eq!(
        eng_max.check("r", "A", g_max.fencing_token, u64::MAX),
        expected_at_max
    );
    let rev = eng_max.tick(u64::MAX);
    assert_eq!(rev.len(), 1);
    assert_eq!(
        eng_max.check("r", "A", g_max.fencing_token, u64::MAX),
        expected_at_max
    );
}
