use super::*;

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
