#![forbid(unsafe_code)]

//! Comprehensive tests for `rvisor-warden-data`:
//! - `LeaseGuardian`: monotonic `Instant` deadline enforcement strictly BEFORE server TTL expiry,
//!   `safety_margin`, renewal, `RLock` reentrancy, `RWLock`, fencing-token regression guards,
//!   `rvisor-warden-control::LeaseFence` integration seam, and background watchdog thread.
//! - `DataSessionSnapshot`: versioned binary encode/decode, `restore_resume` (preserves cursors
//!   and marks leases `NeedsVerification`), and `restore_clone` (strips 100% of leases and
//!   in-flight queue claims while preserving read-only Ring cursors).
//! - `WardenDataClient`: end-to-end `RVDR` shared-memory IPC over `rvisor_ring::RingPair`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_ring::{RingConfig, RingEndpoint, RingPair, RingPairConfig};
use rvisor_warden_data::{
    DATA_SNAPSHOT_MAGIC, DataSessionSnapshot, DeadlineBreachEvent, FencingToken, HeldLeaseRecord,
    LeaseGuardian, LeaseKind, LocalLeaseStatus, RestoreMode, SeekTarget, SnapshotQueueClaim,
    SnapshotRingCursor, WARDEN_DATA_SNAPSHOT_VERSION, WORKER_DATA_PROTO_VERSION, WardenDataClient,
    WardenDataError,
};

// ===========================================================================
// 1. LeaseGuardian Monotonic Deadline & Split-Brain Prevention Tests
// ===========================================================================

#[test]
fn lease_guardian_triggers_stop_strictly_before_server_ttl_expiry() {
    let fired = Arc::new(Mutex::new(Vec::<DeadlineBreachEvent>::new()));
    let fired_cb = Arc::clone(&fired);
    let guardian = LeaseGuardian::with_breach_callback(Arc::new(move |ev| {
        fired_cb.lock().unwrap().push(ev.clone());
    }));

    let t0 = Instant::now();
    let server_ttl = Duration::from_secs(5);
    let safety_margin = Duration::from_millis(500);
    let server_deadline = t0 + server_ttl;

    guardian
        .register_lease(HeldLeaseRecord::new(
            10,
            "locks/billing",
            LeaseKind::Lock,
            FencingToken(42),
            server_deadline,
            1_800_000_005_000,
            safety_margin,
        ))
        .unwrap();

    // 1 ms before safe stop deadline (501 ms before server expiry): still valid!
    let t_just_safe = t0 + Duration::from_millis(4_499);
    assert_eq!(
        guardian.check_local_at(10, "locks/billing", t_just_safe),
        LocalLeaseStatus::Valid {
            fencing_token: FencingToken(42),
            remaining_safe: Duration::from_millis(1),
            remaining_until_server_expiry: Duration::from_millis(501),
        }
    );
    assert!(!guardian.any_breached_at(t_just_safe));
    assert!(guardian.poll_deadlines_at(t_just_safe).is_empty());
    assert!(!guardian.is_frozen());
    assert!(fired.lock().unwrap().is_empty());

    // Exactly at `monotonic_deadline - safety_margin` (500 ms STRICTLY BEFORE server TTL!):
    // breach MUST fire now so stalled guest is frozen before server can grant to another holder!
    let t_breach = t0 + Duration::from_millis(4_500);
    assert_eq!(
        guardian.check_local_at(10, "locks/billing", t_breach),
        LocalLeaseStatus::Expired {
            fencing_token: FencingToken(42),
        }
    );
    assert!(guardian.any_breached_at(t_breach));
    let events = guardian.poll_deadlines_at(t_breach);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].object_id, 10);
    assert_eq!(events[0].resource, "locks/billing");
    assert_eq!(events[0].fencing_token, FencingToken(42));
    assert!(events[0].detected_at < events[0].monotonic_deadline);
    assert!(guardian.is_frozen());
    assert_eq!(fired.lock().unwrap().len(), 1);

    // Subsequent polls MUST NOT double-fire for the same lease generation.
    assert!(
        guardian
            .poll_deadlines_at(t_breach + Duration::from_millis(100))
            .is_empty()
    );
    assert_eq!(fired.lock().unwrap().len(), 1);
}

#[test]
fn lease_guardian_renewal_advances_deadline_and_rearms_monitoring() {
    let fire_count = Arc::new(AtomicUsize::new(0));
    let fc = Arc::clone(&fire_count);
    let guardian = LeaseGuardian::with_breach_callback(Arc::new(move |_| {
        fc.fetch_add(1, Ordering::Relaxed);
    }));

    let t0 = Instant::now();
    let dl1 = t0 + Duration::from_secs(2);
    let margin = Duration::from_millis(300);

    guardian
        .register_lease(HeldLeaseRecord::new(
            1,
            "res",
            LeaseKind::RWLockWrite,
            FencingToken(7),
            dl1,
            1000,
            margin,
        ))
        .unwrap();

    assert_eq!(guardian.earliest_deadline(), Some(dl1));
    assert_eq!(
        guardian.earliest_safe_stop_deadline_at(t0),
        Some(dl1 - margin)
    );

    // Renew with a stale token MUST be rejected.
    assert!(matches!(
        guardian.renew_lease(
            1,
            "res",
            FencingToken(6),
            t0 + Duration::from_secs(10),
            9000,
            None
        ),
        Err(WardenDataError::StaleFencingToken {
            expected: FencingToken(7),
            got: FencingToken(6),
            ..
        })
    ));

    // Renew with matching token extends deadline well past dl1!
    let dl2 = t0 + Duration::from_secs(10);
    guardian
        .renew_lease(1, "res", FencingToken(7), dl2, 10_000, None)
        .unwrap();

    assert_eq!(guardian.earliest_deadline(), Some(dl2));
    assert_eq!(
        guardian.earliest_safe_stop_deadline_at(t0),
        Some(dl2 - margin)
    );

    // Past the old deadline (t0 + 5s), lease is still strictly valid and no breach fired!
    let t_mid = t0 + Duration::from_secs(5);
    assert!(guardian.check_local_at(1, "res", t_mid).is_valid());
    assert!(guardian.poll_deadlines_at(t_mid).is_empty());
    assert_eq!(fire_count.load(Ordering::Relaxed), 0);

    // At new safe stop deadline (t0 + 9.7s), breach fires once!
    let events = guardian.poll_deadlines_at(t0 + Duration::from_millis(9_700));
    assert_eq!(events.len(), 1);
    assert_eq!(fire_count.load(Ordering::Relaxed), 1);
}

#[test]
fn lease_guardian_rlock_reentrancy_and_lease_fence_seam() {
    let guardian = LeaseGuardian::new();
    let t0 = Instant::now();

    // Register RLock twice with same fencing token => reentrant_depth == 2.
    let dl_a = t0 + Duration::from_secs(10);
    guardian
        .register_lease(HeldLeaseRecord::new(
            20,
            "reentrant",
            LeaseKind::RLock,
            FencingToken(3),
            dl_a,
            10_000,
            Duration::from_secs(1),
        ))
        .unwrap();
    guardian
        .register_lease(HeldLeaseRecord::new(
            20,
            "reentrant",
            LeaseKind::RLock,
            FencingToken(3),
            dl_a + Duration::from_secs(2),
            12_000,
            Duration::from_secs(1),
        ))
        .unwrap();

    // Register a second lease with an earlier safe stop deadline.
    let dl_b = t0 + Duration::from_secs(4);
    guardian
        .register_lease(HeldLeaseRecord::new(
            20,
            "short",
            LeaseKind::RWLockRead,
            FencingToken(5),
            dl_b,
            4_000,
            Duration::from_millis(500),
        ))
        .unwrap();

    // `effective_fence_deadline` picks the earlier of sandbox LeaseFence and earliest safe stop!
    let sandbox_fence_later = t0 + Duration::from_secs(20);
    let expected_stop_b = dl_b - Duration::from_millis(500); // t0 + 3.5s
    assert_eq!(
        guardian.effective_fence_deadline_at(Some(sandbox_fence_later), t0),
        Some(expected_stop_b)
    );
    assert_eq!(guardian.fence_remaining_ms_at(t0), Some(3_500));

    let sandbox_fence_earlier = t0 + Duration::from_secs(2);
    assert_eq!(
        guardian.effective_fence_deadline_at(Some(sandbox_fence_earlier), t0),
        Some(sandbox_fence_earlier)
    );

    // Release "short" => earliest safe stop advances to "reentrant" (t0 + 11s).
    assert!(
        guardian
            .release_lease(20, "short", Some(FencingToken(5)))
            .unwrap()
    );
    assert_eq!(
        guardian.earliest_safe_stop_deadline_at(t0),
        Some(dl_a + Duration::from_secs(2) - Duration::from_secs(1))
    );

    // First release of RLock decrements depth 2 -> 1 (still held!).
    assert!(
        !guardian
            .release_lease(20, "reentrant", Some(FencingToken(3)))
            .unwrap()
    );
    assert!(guardian.check_local_at(20, "reentrant", t0).is_valid());
    // Second release removes it completely.
    assert!(
        guardian
            .release_lease(20, "reentrant", Some(FencingToken(3)))
            .unwrap()
    );
    assert_eq!(
        guardian.check_local_at(20, "reentrant", t0),
        LocalLeaseStatus::NotHeld
    );
    assert_eq!(guardian.earliest_safe_stop_deadline_at(t0), None);
}

#[test]
fn lease_guardian_rejects_fencing_token_regression() {
    let guardian = LeaseGuardian::new();
    let t0 = Instant::now();
    guardian
        .register_lease(HeldLeaseRecord::new(
            5,
            "k",
            LeaseKind::Lock,
            FencingToken(10),
            t0 + Duration::from_secs(10),
            10_000,
            Duration::from_millis(100),
        ))
        .unwrap();

    let err = guardian
        .register_lease(HeldLeaseRecord::new(
            5,
            "k",
            LeaseKind::Lock,
            FencingToken(9),
            t0 + Duration::from_secs(20),
            20_000,
            Duration::from_millis(100),
        ))
        .unwrap_err();
    assert!(matches!(
        err,
        WardenDataError::StaleFencingToken {
            expected: FencingToken(10),
            got: FencingToken(9),
            ..
        }
    ));
}

#[test]
fn lease_guardian_multiple_resources_under_same_object_id() {
    let guardian = LeaseGuardian::new();
    let t0 = Instant::now();
    let margin = Duration::from_millis(200);

    for (res, ttl_secs, tok) in [("r1", 10u64, 1u64), ("r2", 3, 2), ("r3", 7, 3)] {
        guardian
            .register_lease(HeldLeaseRecord::new(
                42,
                res,
                LeaseKind::Lock,
                FencingToken(tok),
                t0 + Duration::from_secs(ttl_secs),
                ttl_secs * 1000,
                margin,
            ))
            .unwrap();
    }
    assert_eq!(guardian.active_lease_count(), 3);
    assert_eq!(
        guardian.earliest_safe_stop_deadline_at(t0),
        Some(t0 + Duration::from_secs(3) - margin)
    );

    // Renew r2 past r3 => earliest advances to r3 (7s - 200ms).
    guardian
        .renew_lease(
            42,
            "r2",
            FencingToken(2),
            t0 + Duration::from_secs(20),
            20_000,
            None,
        )
        .unwrap();
    assert_eq!(
        guardian.earliest_safe_stop_deadline_at(t0),
        Some(t0 + Duration::from_secs(7) - margin)
    );

    // Drop r3 => earliest advances to r1 (10s - 200ms).
    assert!(guardian.drop_lease(42, "r3").is_some());
    assert_eq!(
        guardian.check_local_at(42, "r3", t0),
        LocalLeaseStatus::NotHeld
    );
    assert!(guardian.check_local_at(42, "r1", t0).is_valid());
    assert!(guardian.check_local_at(42, "r2", t0).is_valid());
    assert_eq!(
        guardian.earliest_safe_stop_deadline_at(t0),
        Some(t0 + Duration::from_secs(10) - margin)
    );

    // Release remaining two => empty.
    assert!(guardian.release_lease(42, "r1", None).unwrap());
    assert!(guardian.release_lease(42, "r2", None).unwrap());
    assert_eq!(guardian.active_lease_count(), 0);
    assert_eq!(guardian.earliest_safe_stop_deadline_at(t0), None);
}

#[test]
fn lease_guardian_background_watchdog_fires_before_server_expiry() {
    let breached_at = Arc::new(Mutex::new(None::<Instant>));
    let b_cb = Arc::clone(&breached_at);
    let guardian = LeaseGuardian::with_breach_callback(Arc::new(move |ev| {
        *b_cb.lock().unwrap() = Some(ev.detected_at);
    }));

    let watchdog = guardian
        .spawn_watchdog(Duration::from_millis(50))
        .expect("spawn watchdog");

    let t0 = Instant::now();
    let server_deadline = t0 + Duration::from_millis(20_080);
    let safety_margin = Duration::from_secs(20); // safe stop at t0 + 80 ms!
    guardian
        .register_lease(HeldLeaseRecord::new(
            99,
            "watchdog-lock",
            LeaseKind::Lock,
            FencingToken(1),
            server_deadline,
            20_080,
            safety_margin,
        ))
        .unwrap();

    let wait_until = Instant::now() + Duration::from_secs(30);
    while breached_at.lock().unwrap().is_none() && Instant::now() < wait_until {
        thread::sleep(Duration::from_millis(5));
    }
    let detected = breached_at
        .lock()
        .unwrap()
        .expect("watchdog should have fired breach callback");
    assert!(
        detected < server_deadline,
        "watchdog fired at {detected:?} which is NOT strictly before server deadline {server_deadline:?}"
    );
    assert!(guardian.is_frozen());

    // Dropping watchdog stops and joins cleanly.
    drop(watchdog);
}

#[test]
fn lease_guardian_safety_margin_exceeding_ttl_is_immediately_breached_without_panic() {
    let guardian = LeaseGuardian::new();
    let t0 = Instant::now();
    guardian
        .register_lease(HeldLeaseRecord::new(
            7,
            "tight",
            LeaseKind::Lock,
            FencingToken(1),
            t0 + Duration::from_millis(50),
            50,
            Duration::from_secs(3600),
        ))
        .unwrap();

    assert!(matches!(
        guardian.check_local_at(7, "tight", t0),
        LocalLeaseStatus::Expired {
            fencing_token: FencingToken(1)
        }
    ));
    let events = guardian.poll_deadlines_at(t0);
    assert_eq!(events.len(), 1);
}

// ===========================================================================
// 2. DataSessionSnapshot: Binary Codec, Resume Verification, Clone Isolation
// ===========================================================================

#[test]
fn snapshot_encode_decode_resume_verification_and_clone_strips_all_locks_and_claims() {
    let parent_guardian = LeaseGuardian::new();
    let t0 = Instant::now();

    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            1,
            "exclusive-lock",
            LeaseKind::Lock,
            FencingToken(11),
            t0 + Duration::from_secs(30),
            1_800_000_030_000,
            Duration::from_millis(500),
        ))
        .unwrap();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            2,
            "reentrant-lock",
            LeaseKind::RLock,
            FencingToken(22),
            t0 + Duration::from_secs(60),
            1_800_000_060_000,
            Duration::from_millis(250),
        ))
        .unwrap();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            2,
            "reentrant-lock",
            LeaseKind::RLock,
            FencingToken(22),
            t0 + Duration::from_secs(60),
            1_800_000_060_000,
            Duration::from_millis(250),
        ))
        .unwrap();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            3,
            "rw-writer",
            LeaseKind::RWLockWrite,
            FencingToken(33),
            t0 + Duration::from_secs(45),
            1_800_000_045_000,
            Duration::from_millis(400),
        ))
        .unwrap();

    let cursors = vec![
        SnapshotRingCursor {
            ring_name: "stream/a".into(),
            reader_id: 1,
            cursor: 1234,
        },
        SnapshotRingCursor {
            ring_name: "stream/b".into(),
            reader_id: 2,
            cursor: 5678,
        },
    ];
    let claims = vec![
        SnapshotQueueClaim {
            queue_name: "jobs".into(),
            delivery_id: 9001,
            seq: 10,
        },
        SnapshotQueueClaim {
            queue_name: "jobs".into(),
            delivery_id: 9002,
            seq: 11,
        },
    ];

    let snap = DataSessionSnapshot::capture(
        JobId::new(0, 777),
        cursors.clone(),
        &parent_guardian,
        claims.clone(),
    );
    assert_eq!(snap.version, WARDEN_DATA_SNAPSHOT_VERSION);
    assert_eq!(snap.held_leases.len(), 3);
    assert_eq!(snap.in_flight_claims.len(), 2);

    // Deterministic binary round-trip.
    let bytes = snap.encode().unwrap();
    assert_eq!(&bytes[0..4], &DATA_SNAPSHOT_MAGIC);
    let decoded = DataSessionSnapshot::decode(&bytes).unwrap();
    assert_eq!(decoded, snap);

    // --- Arm A: RESUME ---
    // Preserves Ring cursors AND marks ALL leases as `NeedsVerification` before guest resumes!
    let resume_guardian = LeaseGuardian::new();
    let t_resume = Instant::now();
    let resumed = decoded.restore_resume(&resume_guardian, t_resume).unwrap();
    assert_eq!(resumed.mode, RestoreMode::Resume);
    assert_eq!(resumed.job_id, JobId::new(0, 777));
    assert_eq!(resumed.ring_cursors, cursors);
    assert_eq!(resumed.leases_requiring_verification.len(), 3);
    assert_eq!(resumed.in_flight_claims, claims);
    assert!(resume_guardian.has_unverified_leases());
    assert_eq!(resume_guardian.unverified_leases().len(), 3);

    // Local fast check MUST return `NeedsVerification` (NEVER `Valid`) until server verifies!
    assert_eq!(
        resume_guardian.check_local_at(1, "exclusive-lock", t_resume),
        LocalLeaseStatus::NeedsVerification {
            fencing_token: FencingToken(11)
        }
    );
    assert_eq!(
        resume_guardian.check_local_at(2, "reentrant-lock", t_resume),
        LocalLeaseStatus::NeedsVerification {
            fencing_token: FencingToken(22)
        }
    );

    // After server re-verification succeeds, leases become locally valid with fresh deadlines!
    let fresh_dl = t_resume + Duration::from_secs(25);
    resume_guardian
        .mark_verified(
            1,
            "exclusive-lock",
            FencingToken(11),
            fresh_dl,
            1_800_000_080_000,
        )
        .unwrap();
    resume_guardian
        .mark_verified(
            2,
            "reentrant-lock",
            FencingToken(22),
            fresh_dl,
            1_800_000_080_000,
        )
        .unwrap();
    resume_guardian
        .mark_verified(
            3,
            "rw-writer",
            FencingToken(33),
            fresh_dl,
            1_800_000_080_000,
        )
        .unwrap();
    assert!(!resume_guardian.has_unverified_leases());
    assert!(
        resume_guardian
            .check_local_at(1, "exclusive-lock", t_resume)
            .is_valid()
    );

    // --- Arm B: CLONE ---
    // MUST strip 100% of held leases AND 100% of in-flight queue claims, while preserving
    // read-only Ring cursors! Pre-seed clone_guardian with a stale lease to verify full wipe too.
    let clone_guardian_a = LeaseGuardian::new();
    clone_guardian_a
        .register_lease(HeldLeaseRecord::new(
            999,
            "stale",
            LeaseKind::Lock,
            FencingToken(1),
            t0 + Duration::from_secs(10),
            10_000,
            Duration::from_millis(100),
        ))
        .unwrap();

    let clone_a = decoded.restore_clone(JobId::new(0, 888), &clone_guardian_a);
    let clone_guardian_b = LeaseGuardian::new();
    let clone_b = decoded.restore_clone(JobId::new(0, 889), &clone_guardian_b);

    for (clone_sess, g, expected_id) in [
        (&clone_a, &clone_guardian_a, JobId::new(0, 888)),
        (&clone_b, &clone_guardian_b, JobId::new(0, 889)),
    ] {
        assert_eq!(clone_sess.mode, RestoreMode::Clone);
        assert_eq!(clone_sess.job_id, expected_id);
        assert_eq!(clone_sess.ring_cursors, cursors);
        assert!(clone_sess.leases_requiring_verification.is_empty());
        assert!(clone_sess.in_flight_claims.is_empty());
        assert_eq!(g.active_lease_count(), 0);
        assert!(g.held_leases().is_empty());
        assert!(!g.has_unverified_leases());
        assert_eq!(
            g.check_local(1, "exclusive-lock"),
            LocalLeaseStatus::NotHeld
        );
        assert_eq!(
            g.check_local(2, "reentrant-lock"),
            LocalLeaseStatus::NotHeld
        );
        assert_eq!(g.check_local(3, "rw-writer"), LocalLeaseStatus::NotHeld);
        assert_eq!(g.check_local(999, "stale"), LocalLeaseStatus::NotHeld);
    }
}

#[test]
fn snapshot_decode_rejects_corrupt_magic_version_and_truncation() {
    assert!(matches!(
        DataSessionSnapshot::decode(b"XXXX\x02\x00"),
        Err(WardenDataError::Snapshot(_))
    ));
    for unsupported_ver in [1u16, 99u16] {
        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(&DATA_SNAPSHOT_MAGIC);
        bad_ver.extend_from_slice(&unsupported_ver.to_le_bytes());
        bad_ver.extend_from_slice(&JobId::new(0, 1).to_le_bytes());
        assert!(matches!(
            DataSessionSnapshot::decode(&bad_ver),
            Err(WardenDataError::UnsupportedVersion { found, .. }) if found == unsupported_ver
        ));
    }

    // Zero JobId is rejected in both encode and decode.
    let zero_snap =
        DataSessionSnapshot::capture(JobId::ZERO, Vec::new(), &LeaseGuardian::new(), Vec::new());
    assert!(matches!(
        zero_snap.encode(),
        Err(WardenDataError::Snapshot(_))
    ));
    let mut raw_zero_id = Vec::new();
    raw_zero_id.extend_from_slice(&DATA_SNAPSHOT_MAGIC);
    raw_zero_id.extend_from_slice(&WARDEN_DATA_SNAPSHOT_VERSION.to_le_bytes());
    raw_zero_id.extend_from_slice(&JobId::ZERO.to_le_bytes());
    raw_zero_id.extend_from_slice(&0u32.to_le_bytes());
    raw_zero_id.extend_from_slice(&0u32.to_le_bytes());
    raw_zero_id.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        DataSessionSnapshot::decode(&raw_zero_id),
        Err(WardenDataError::Snapshot(_))
    ));

    let valid = DataSessionSnapshot::capture(
        JobId::new(0, 1),
        Vec::new(),
        &LeaseGuardian::new(),
        Vec::new(),
    )
    .encode()
    .unwrap();
    assert!(matches!(
        DataSessionSnapshot::decode(&valid[..valid.len() - 1]),
        Err(WardenDataError::Snapshot(_))
    ));
    let mut with_trailing = valid;
    with_trailing.push(0xFF);
    assert!(matches!(
        DataSessionSnapshot::decode(&with_trailing),
        Err(WardenDataError::Snapshot(_))
    ));
}

// ===========================================================================
// 3. Standalone WardenDataClient RingPair Framing Test
// ===========================================================================

fn write_rvdr_resp(out: &mut Vec<u8>, op: u8, req_id: u64, body: &[u8]) {
    out.clear();
    out.extend_from_slice(b"RVDR");
    out.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
    out.push(2); // response
    out.push(op);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
}

#[test]
fn warden_client_rvdr_framing_over_ringpair() {
    let cfg = RingPairConfig::symmetric(RingConfig::new(64 * 1024, 16 * 1024).unwrap());
    let (client_ep, mut server_ep): (RingEndpoint, RingEndpoint) = RingPair::create(cfg).unwrap();

    let server = thread::spawn(move || {
        let mut rx = Vec::with_capacity(4096);
        let mut tx = Vec::with_capacity(4096);
        while server_ep
            .recv_blocking(&mut rx, Some(Duration::from_secs(30)))
            .is_ok()
        {
            let op = rx[7];
            let req_id = u64::from_le_bytes(rx[8..16].try_into().unwrap());
            match op {
                0x01 => {
                    // Hello -> HelloAck(ver=WORKER_DATA_PROTO_VERSION, max_msg=16384)
                    let mut body = Vec::new();
                    body.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
                    body.extend_from_slice(&16_384u32.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x81, req_id, &body);
                }
                0x02 => {
                    // Ping -> Pong
                    write_rvdr_resp(&mut tx, 0x82, req_id, &[]);
                }
                0x10 => {
                    // RingCreateOrOpen -> RingOpened(id=7, earliest=0, tail=0, cap=64)
                    let mut body = Vec::new();
                    body.extend_from_slice(&7u64.to_le_bytes());
                    body.extend_from_slice(&0u64.to_le_bytes());
                    body.extend_from_slice(&0u64.to_le_bytes());
                    body.extend_from_slice(&64u32.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x83, req_id, &body);
                }
                0x13 => {
                    // RingSeek -> RingSeeked(cursor=12, earliest=0, tail=20)
                    let mut body = Vec::new();
                    body.extend_from_slice(&12u64.to_le_bytes());
                    body.extend_from_slice(&0u64.to_le_bytes());
                    body.extend_from_slice(&20u64.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x87, req_id, &body);
                }
                _ => break,
            }
            server_ep
                .send_blocking(&tx, Some(Duration::from_secs(30)))
                .unwrap();
        }
    });

    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 123)).unwrap();
    assert_eq!(client.negotiated_version(), WORKER_DATA_PROTO_VERSION);
    assert_eq!(client.worker_max_msg_len(), 16_384);
    client.ping().unwrap();

    let ring = client.ring_create_or_open("demo", 64).unwrap();
    assert_eq!(ring.ring_id, 7);
    let seek = client
        .ring_seek(ring.ring_id, 9, SeekTarget::Exact(12))
        .unwrap();
    assert_eq!(seek.cursor, 12);

    let cursors = client.ring_cursors_snapshot();
    assert_eq!(
        cursors,
        vec![SnapshotRingCursor {
            ring_name: "demo".into(),
            reader_id: 9,
            cursor: 12,
        }]
    );

    client.close();
    server.join().unwrap();
}

// ===========================================================================
// 4. Regression & Adversarial Tests (B3, B6, M3, M5, m2, m6, m7)
// ===========================================================================

fn write_rvdr_resp_ver(out: &mut Vec<u8>, version: u16, op: u8, req_id: u64, body: &[u8]) {
    out.clear();
    out.extend_from_slice(b"RVDR");
    out.extend_from_slice(&version.to_le_bytes());
    out.push(2); // response
    out.push(op);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
}

#[test]
fn b3_watchdog_no_lost_wakeup_with_long_max_poll_interval() {
    // Use a huge `max_poll_interval` (60s) so any lost wakeup would stall far past the deadline!
    let breached_at = Arc::new(Mutex::new(None::<Instant>));
    let b_cb = Arc::clone(&breached_at);
    let guardian = LeaseGuardian::with_breach_callback(Arc::new(move |ev| {
        *b_cb.lock().unwrap() = Some(ev.detected_at);
    }));
    let watchdog = guardian
        .spawn_watchdog(Duration::from_secs(60))
        .expect("spawn watchdog");

    // Let watchdog enter `wait_timeout`.
    thread::sleep(Duration::from_millis(20));

    let t0 = Instant::now();
    let server_deadline = t0 + Duration::from_millis(20_060);
    let safety_margin = Duration::from_secs(20); // safe stop at t0 + 60 ms
    guardian
        .register_lease(HeldLeaseRecord::new(
            1,
            "short-lease",
            LeaseKind::Lock,
            FencingToken(1),
            server_deadline,
            20_060,
            safety_margin,
        ))
        .unwrap();

    // Well inside the 60 s a lost wakeup would sleep.
    let wait_until = Instant::now() + Duration::from_secs(30);
    while breached_at.lock().unwrap().is_none() && Instant::now() < wait_until {
        thread::sleep(Duration::from_millis(5));
    }
    let detected = breached_at
        .lock()
        .unwrap()
        .expect("watchdog must wake immediately without losing notification");
    assert!(
        detected < server_deadline,
        "detected at {detected:?} was not strictly before server deadline {server_deadline:?}"
    );
    drop(watchdog);

    // Also stress rapid register immediately after spawn across multiple iterations to catch
    // interleaving races between `earliest_safe_stop_deadline` and `wake_lock`.
    for iter in 0..10u64 {
        let fired = Arc::new(AtomicUsize::new(0));
        let f_cb = Arc::clone(&fired);
        let g = LeaseGuardian::with_breach_callback(Arc::new(move |_| {
            f_cb.fetch_add(1, Ordering::Release);
        }));
        let wd = g.spawn_watchdog(Duration::from_secs(30)).unwrap();
        let now = Instant::now();
        g.register_lease(HeldLeaseRecord::new(
            iter + 1,
            "race",
            LeaseKind::Lock,
            FencingToken(1),
            now + Duration::from_millis(60),
            60,
            Duration::from_millis(40),
        ))
        .unwrap();
        let dl = Instant::now() + Duration::from_secs(10);
        while fired.load(Ordering::Acquire) == 0 && Instant::now() < dl {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            fired.load(Ordering::Acquire),
            1,
            "lost wakeup on iteration {iter}"
        );
        wd.shutdown();
    }
}

#[test]
fn b6_client_in_flight_claims_isolated_across_queues_with_colliding_delivery_ids() {
    let cfg = RingPairConfig::symmetric(RingConfig::new(64 * 1024, 16 * 1024).unwrap());
    let (client_ep, mut server_ep) = RingPair::create(cfg).unwrap();

    // Mock server deliberately returns colliding `delivery_id = 1` for BOTH queue 10 and queue 20!
    let server = thread::spawn(move || {
        let mut rx = Vec::with_capacity(4096);
        let mut tx = Vec::with_capacity(4096);
        while server_ep
            .recv_blocking(&mut rx, Some(Duration::from_secs(30)))
            .is_ok()
        {
            let op = rx[7];
            let req_id = u64::from_le_bytes(rx[8..16].try_into().unwrap());
            let body = &rx[20..];
            match op {
                0x01 => {
                    let mut b = Vec::new();
                    b.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
                    b.extend_from_slice(&16_384u32.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x81, req_id, &b);
                }
                0x20 => {
                    // QueueCreateOrOpen: return queue_id 10 for "alpha", 20 for "beta".
                    let name_len = u32::from_le_bytes(body[12..16].try_into().unwrap()) as usize;
                    let name = std::str::from_utf8(&body[16..16 + name_len]).unwrap();
                    let qid = if name == "alpha" { 10u64 } else { 20u64 };
                    let mut b = Vec::new();
                    b.extend_from_slice(&qid.to_le_bytes());
                    b.extend_from_slice(&1u32.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x88, req_id, &b);
                }
                0x22 => {
                    // QueueGet: ALWAYS return colliding delivery_id = 1, seq = queue_id!
                    let qid = u64::from_le_bytes(body[0..8].try_into().unwrap());
                    let mut b = Vec::new();
                    b.extend_from_slice(&1u32.to_le_bytes()); // count=1
                    b.extend_from_slice(&1u64.to_le_bytes()); // colliding delivery_id=1!
                    b.extend_from_slice(&qid.to_le_bytes()); // seq = qid
                    b.extend_from_slice(&1u32.to_le_bytes()); // attempts=1
                    b.extend_from_slice(&2u32.to_le_bytes()); // payload len=2
                    b.extend_from_slice(b"ok");
                    write_rvdr_resp(&mut tx, 0x8A, req_id, &b);
                }
                0x23 => {
                    write_rvdr_resp(&mut tx, 0x8B, req_id, &1u32.to_le_bytes());
                }
                0x24 => {
                    write_rvdr_resp(&mut tx, 0x8C, req_id, &1u32.to_le_bytes());
                }
                _ => break,
            }
            server_ep
                .send_blocking(&tx, Some(Duration::from_secs(30)))
                .unwrap();
        }
    });

    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 5)).unwrap();
    let qa = client
        .queue_create_or_open("alpha", 8, Duration::from_secs(5))
        .unwrap();
    let qb = client
        .queue_create_or_open("beta", 8, Duration::from_secs(5))
        .unwrap();
    let da = client
        .queue_get(qa.queue_id, 1, 1, Duration::from_secs(5))
        .unwrap();
    let db = client
        .queue_get(qb.queue_id, 1, 1, Duration::from_secs(5))
        .unwrap();
    assert_eq!(da[0].delivery_id, 1);
    assert_eq!(db[0].delivery_id, 1);

    // Client MUST retain BOTH claims keyed by `(queue_id, delivery_id)`.
    assert_eq!(
        client.in_flight_claims_snapshot(),
        vec![
            SnapshotQueueClaim {
                queue_name: "alpha".into(),
                delivery_id: 1,
                seq: 10,
            },
            SnapshotQueueClaim {
                queue_name: "beta".into(),
                delivery_id: 1,
                seq: 20,
            },
        ]
    );

    // Acking queue alpha's delivery 1 MUST NOT drop queue beta's delivery 1!
    assert_eq!(client.queue_ack(qa.queue_id, &[1]).unwrap(), 1);
    assert_eq!(
        client.in_flight_claims_snapshot(),
        vec![SnapshotQueueClaim {
            queue_name: "beta".into(),
            delivery_id: 1,
            seq: 20,
        }]
    );

    // Nacking queue beta's delivery 1 clears the remaining claim.
    assert_eq!(client.queue_nack(qb.queue_id, &[1]).unwrap(), 1);
    assert!(client.in_flight_claims_snapshot().is_empty());

    client.close();
    server.join().unwrap();
}

#[test]
fn m3_client_wire_validation_version_pong_eof_and_atomic_batch_decode() {
    let cfg = RingPairConfig::symmetric(RingConfig::new(64 * 1024, 16 * 1024).unwrap());
    let (client_ep, mut server_ep) = RingPair::create(cfg).unwrap();

    let server = thread::spawn(move || {
        let mut rx = Vec::with_capacity(4096);
        let mut tx = Vec::with_capacity(4096);
        let mut ping_n = 0u32;
        let mut fetch_n = 0u32;
        let mut get_n = 0u32;

        while server_ep
            .recv_blocking(&mut rx, Some(Duration::from_secs(30)))
            .is_ok()
        {
            let op = rx[7];
            let req_id = u64::from_le_bytes(rx[8..16].try_into().unwrap());
            match op {
                0x01 => {
                    let mut b = Vec::new();
                    b.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
                    b.extend_from_slice(&16_384u32.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x81, req_id, &b);
                }
                0x02 => {
                    ping_n += 1;
                    if ping_n == 1 {
                        // Ping #1: OP_PONG with 1 trailing garbage byte.
                        write_rvdr_resp(&mut tx, 0x82, req_id, &[0xFF]);
                    } else {
                        // Ping #2: unsupported header version 99.
                        write_rvdr_resp_ver(&mut tx, 99, 0x82, req_id, &[]);
                    }
                }
                0x12 => {
                    fetch_n += 1;
                    let mut b = Vec::new();
                    b.extend_from_slice(&0u64.to_le_bytes()); // start_seq
                    b.extend_from_slice(&2u64.to_le_bytes()); // next_seq
                    b.extend_from_slice(&2u64.to_le_bytes()); // tail_seq
                    b.extend_from_slice(&2u32.to_le_bytes()); // count=2
                    b.extend_from_slice(&2u32.to_le_bytes()); // item 0 valid
                    b.extend_from_slice(b"ok");
                    if fetch_n == 1 {
                        // Fetch #1: item 1 truncated.
                        b.extend_from_slice(&50u32.to_le_bytes());
                        b.extend_from_slice(b"short");
                    } else {
                        // Fetch #2: item 1 valid + 1 trailing garbage byte.
                        b.extend_from_slice(&2u32.to_le_bytes());
                        b.extend_from_slice(b"hi");
                        b.push(0xAA);
                    }
                    write_rvdr_resp(&mut tx, 0x85, req_id, &b);
                }
                0x22 => {
                    get_n += 1;
                    let mut b = Vec::new();
                    if get_n == 1 {
                        // Get #1: inflated count=50_000 with empty body.
                        b.extend_from_slice(&50_000u32.to_le_bytes());
                    } else {
                        // Get #2: 1 valid delivery + 1 trailing byte => must NOT mutate claims!
                        b.extend_from_slice(&1u32.to_le_bytes());
                        b.extend_from_slice(&77u64.to_le_bytes());
                        b.extend_from_slice(&0u64.to_le_bytes());
                        b.extend_from_slice(&1u32.to_le_bytes());
                        b.extend_from_slice(&2u32.to_le_bytes());
                        b.extend_from_slice(b"ok");
                        b.push(0xEE);
                    }
                    write_rvdr_resp(&mut tx, 0x8A, req_id, &b);
                }
                _ => break,
            }
            server_ep
                .send_blocking(&tx, Some(Duration::from_secs(30)))
                .unwrap();
        }
    });

    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 1)).unwrap();

    // 1) OP_PONG trailing byte rejected.
    assert!(matches!(client.ping(), Err(WardenDataError::Protocol(_))));
    // 2) Unsupported response header version rejected.
    assert!(matches!(
        client.ping(),
        Err(WardenDataError::UnsupportedVersion { found: 99, .. })
    ));
    // 3) Truncated & trailing-byte OP_RING_FETCHED never invoke `on_item` and never update cursor!
    for _ in 0..2 {
        let mut called = 0usize;
        assert!(matches!(
            client.ring_fetch_slices(1, 1, 2, 0, |_, _| called += 1),
            Err(WardenDataError::Protocol(_))
        ));
        assert_eq!(called, 0, "on_item must not be invoked on malformed batch");
        assert!(client.ring_cursors_snapshot().is_empty());
    }
    // 4) Inflated count and trailing-byte OP_QUEUE_DELIVERIES never mutate in_flight_claims!
    assert!(matches!(
        client.queue_get(1, 1, 10, Duration::from_secs(5)),
        Err(WardenDataError::Protocol(_))
    ));
    assert!(client.in_flight_claims_snapshot().is_empty());
    assert!(matches!(
        client.queue_get(1, 1, 10, Duration::from_secs(5)),
        Err(WardenDataError::Protocol(_))
    ));
    assert!(
        client.in_flight_claims_snapshot().is_empty(),
        "in_flight_claims must remain untouched when OP_QUEUE_DELIVERIES fails EOF validation"
    );

    client.close();
    server.join().unwrap();
}

#[test]
fn a_failed_call_says_whether_its_answer_was_lost() {
    let cfg = RingPairConfig::symmetric(RingConfig::new(64 * 1024, 16 * 1024).unwrap());
    let (client_ep, mut server_ep) = RingPair::create(cfg).unwrap();

    let server = thread::spawn(move || {
        let mut rx = Vec::with_capacity(4096);
        let mut tx = Vec::with_capacity(4096);
        let mut pings = 0u32;
        while server_ep
            .recv_blocking(&mut rx, Some(Duration::from_secs(30)))
            .is_ok()
        {
            let req_id = u64::from_le_bytes(rx[8..16].try_into().unwrap());
            if rx[7] == 0x01 {
                let mut b = Vec::new();
                b.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
                b.extend_from_slice(&16_384u32.to_le_bytes());
                write_rvdr_resp(&mut tx, 0x81, req_id, &b);
            } else {
                pings += 1;
                match pings {
                    // The daemon refuses: status 2 (not found) and a message.
                    1..=4 => {
                        let code = if pings == 4 { 12u16 } else { 2 };
                        let id = match pings {
                            2 => req_id + 17,
                            3 => 0,
                            _ => req_id,
                        };
                        let mut b = code.to_le_bytes().to_vec();
                        b.extend_from_slice(&4u32.to_le_bytes());
                        b.extend_from_slice(b"nope");
                        write_rvdr_resp(&mut tx, 0xFF, id, &b);
                    }
                    // A pong with a byte too many.
                    5 => write_rvdr_resp(&mut tx, 0x82, req_id, &[0xFF]),
                    // The daemon takes the request and goes away.
                    _ => return,
                }
            }
            server_ep
                .send_blocking(&tx, Some(Duration::from_secs(30)))
                .unwrap();
        }
    });

    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 1)).unwrap();

    assert!(matches!(client.ping(), Err(WardenDataError::NotFound(_))));
    assert!(!client.answer_lost(), "the daemon's refusal is its answer");

    for cause in ["another request", "request zero", "undefined RVDR status"] {
        assert!(
            matches!(client.ping(), Err(WardenDataError::Protocol(_))),
            "{cause}"
        );
        assert!(client.answer_lost(), "{cause}");
    }

    assert!(matches!(client.ping(), Err(WardenDataError::Protocol(_))));
    assert!(client.answer_lost(), "an answer that cannot be read");

    assert!(client.ping().is_err());
    assert!(
        client.answer_lost(),
        "the daemon went away with the request"
    );
    server.join().unwrap();

    assert!(matches!(client.ping(), Err(WardenDataError::Closed)));
    assert!(!client.answer_lost(), "nothing was put on a closed ring");

    client.close();
}

#[test]
fn m5_lease_guardian_snapshot_and_sub_ms_duration_safety() {
    use rvisor_warden_data::SnapshotHeldLease;

    let guardian = LeaseGuardian::new();
    let t0 = Instant::now();

    // 1) safety_margin == Duration::ZERO rejected in register_lease and renew_lease.
    assert!(matches!(
        guardian.register_lease(HeldLeaseRecord::new(
            1,
            "zero",
            LeaseKind::Lock,
            FencingToken(1),
            t0 + Duration::from_secs(10),
            10_000,
            Duration::ZERO,
        )),
        Err(WardenDataError::InvalidRequest(_))
    ));

    guardian
        .register_lease(HeldLeaseRecord::new(
            1,
            "exclusive",
            LeaseKind::Lock,
            FencingToken(5),
            t0 + Duration::from_secs(10),
            10_000,
            Duration::from_micros(250), // sub-ms non-zero margin
        ))
        .unwrap();

    assert!(matches!(
        guardian.renew_lease(
            1,
            "exclusive",
            FencingToken(5),
            t0 + Duration::from_secs(20),
            20_000,
            Some(Duration::ZERO),
        ),
        Err(WardenDataError::InvalidRequest(_))
    ));

    // 2) Backwards deadline rejected in renew_lease.
    assert!(matches!(
        guardian.renew_lease(
            1,
            "exclusive",
            FencingToken(5),
            t0 + Duration::from_secs(5),
            5_000,
            None,
        ),
        Err(WardenDataError::InvalidRequest(_))
    ));

    // 3) Equal-token overwrites rejected for non-reentrant Lock, RWLockRead, RWLockWrite.
    for (obj, kind) in [
        (10u64, LeaseKind::Lock),
        (11, LeaseKind::RWLockRead),
        (12, LeaseKind::RWLockWrite),
    ] {
        guardian
            .register_lease(HeldLeaseRecord::new(
                obj,
                "r",
                kind,
                FencingToken(3),
                t0 + Duration::from_secs(10),
                10_000,
                Duration::from_millis(100),
            ))
            .unwrap();
        assert!(matches!(
            guardian.register_lease(HeldLeaseRecord::new(
                obj,
                "r",
                kind,
                FencingToken(3),
                t0 + Duration::from_secs(20),
                20_000,
                Duration::from_millis(100),
            )),
            Err(WardenDataError::StaleFencingToken {
                expected: FencingToken(3),
                got: FencingToken(3),
                ..
            })
        ));
    }

    // Equal-token kind mismatch (RLock vs Lock) also rejected!
    guardian
        .register_lease(HeldLeaseRecord::new(
            13,
            "r",
            LeaseKind::RLock,
            FencingToken(4),
            t0 + Duration::from_secs(10),
            10_000,
            Duration::from_millis(100),
        ))
        .unwrap();
    assert!(matches!(
        guardian.register_lease(HeldLeaseRecord::new(
            13,
            "r",
            LeaseKind::Lock,
            FencingToken(4),
            t0 + Duration::from_secs(20),
            20_000,
            Duration::from_millis(100),
        )),
        Err(WardenDataError::StaleFencingToken { .. })
    ));

    // 4) Sub-ms non-zero safety_margin ceils to 1 ms on snapshot serialization!
    let snap = DataSessionSnapshot::capture(JobId::new(0, 1), Vec::new(), &guardian, Vec::new());
    let sub_ms = snap
        .held_leases
        .iter()
        .find(|l| l.object_id == 1 && l.resource == "exclusive")
        .unwrap();
    assert_eq!(sub_ms.safety_margin_ms, 1);
    let encoded = snap.encode().unwrap();
    let decoded = DataSessionSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snap);

    // 5) Snapshot rejects safety_margin_ms == 0 and duplicate (object_id, resource) in encode,
    //    decode, AND atomically in restore_resume without wiping existing leases!
    let bad_zero_snap = DataSessionSnapshot {
        version: WARDEN_DATA_SNAPSHOT_VERSION,
        job_id: JobId::new(0, 1),
        ring_cursors: Vec::new(),
        held_leases: vec![SnapshotHeldLease {
            object_id: 1,
            resource: "z".into(),
            kind: LeaseKind::Lock,
            fencing_token: FencingToken(1),
            wall_deadline_ms: 1000,
            safety_margin_ms: 0,
            reentrant_depth: 1,
        }],
        in_flight_claims: Vec::new(),
    };
    assert!(matches!(
        bad_zero_snap.encode(),
        Err(WardenDataError::Snapshot(_))
    ));
    let before_count = guardian.active_lease_count();
    assert!(matches!(
        bad_zero_snap.restore_resume(&guardian, t0),
        Err(WardenDataError::Snapshot(_))
    ));
    assert_eq!(
        guardian.active_lease_count(),
        before_count,
        "failed restore_resume must not clear existing leases"
    );

    let dup_snap = DataSessionSnapshot {
        version: WARDEN_DATA_SNAPSHOT_VERSION,
        job_id: JobId::new(0, 1),
        ring_cursors: Vec::new(),
        held_leases: vec![
            SnapshotHeldLease {
                object_id: 2,
                resource: "dup".into(),
                kind: LeaseKind::RLock,
                fencing_token: FencingToken(7),
                wall_deadline_ms: 1000,
                safety_margin_ms: 100,
                reentrant_depth: 1,
            },
            SnapshotHeldLease {
                object_id: 2,
                resource: "dup".into(),
                kind: LeaseKind::RLock,
                fencing_token: FencingToken(7),
                wall_deadline_ms: 1000,
                safety_margin_ms: 100,
                reentrant_depth: 1,
            },
        ],
        in_flight_claims: Vec::new(),
    };
    assert!(matches!(
        dup_snap.encode(),
        Err(WardenDataError::Snapshot(_))
    ));
    assert!(matches!(
        dup_snap.restore_resume(&guardian, t0),
        Err(WardenDataError::Snapshot(_))
    ));
    assert_eq!(guardian.active_lease_count(), before_count);

    // Also craft raw wire bytes for both zero safety_margin_ms and duplicate lease to test decode!
    let mut raw_zero = Vec::new();
    raw_zero.extend_from_slice(&DATA_SNAPSHOT_MAGIC);
    raw_zero.extend_from_slice(&WARDEN_DATA_SNAPSHOT_VERSION.to_le_bytes());
    raw_zero.extend_from_slice(&JobId::new(0, 1).to_le_bytes()); // job_id
    raw_zero.extend_from_slice(&0u32.to_le_bytes()); // 0 ring cursors
    raw_zero.extend_from_slice(&1u32.to_le_bytes()); // 1 held lease
    raw_zero.extend_from_slice(&1u64.to_le_bytes()); // object_id
    raw_zero.extend_from_slice(&1u32.to_le_bytes()); // resource len
    raw_zero.push(b'a');
    raw_zero.push(1); // Lock
    raw_zero.extend_from_slice(&1u64.to_le_bytes()); // token
    raw_zero.extend_from_slice(&1000u64.to_le_bytes()); // wall_deadline_ms
    raw_zero.extend_from_slice(&0u64.to_le_bytes()); // safety_margin_ms = 0!
    raw_zero.extend_from_slice(&1u32.to_le_bytes()); // depth
    raw_zero.extend_from_slice(&0u32.to_le_bytes()); // 0 claims
    assert!(matches!(
        DataSessionSnapshot::decode(&raw_zero),
        Err(WardenDataError::Snapshot(_))
    ));

    let mut raw_dup = Vec::new();
    raw_dup.extend_from_slice(&DATA_SNAPSHOT_MAGIC);
    raw_dup.extend_from_slice(&WARDEN_DATA_SNAPSHOT_VERSION.to_le_bytes());
    raw_dup.extend_from_slice(&JobId::new(0, 1).to_le_bytes());
    raw_dup.extend_from_slice(&0u32.to_le_bytes()); // 0 ring cursors
    raw_dup.extend_from_slice(&2u32.to_le_bytes()); // 2 duplicate leases
    for _ in 0..2 {
        raw_dup.extend_from_slice(&2u64.to_le_bytes());
        raw_dup.extend_from_slice(&3u32.to_le_bytes());
        raw_dup.extend_from_slice(b"dup");
        raw_dup.push(2); // RLock
        raw_dup.extend_from_slice(&7u64.to_le_bytes());
        raw_dup.extend_from_slice(&1000u64.to_le_bytes());
        raw_dup.extend_from_slice(&100u64.to_le_bytes());
        raw_dup.extend_from_slice(&1u32.to_le_bytes());
    }
    raw_dup.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        DataSessionSnapshot::decode(&raw_dup),
        Err(WardenDataError::Snapshot(_))
    ));

    // 6) Sub-ms non-zero visibility_timeout ceils to 1 ms on wire in WardenDataClient!
    let cfg = RingPairConfig::symmetric(RingConfig::new(64 * 1024, 16 * 1024).unwrap());
    let (client_ep, mut server_ep) = RingPair::create(cfg).unwrap();
    let seen_vis = Arc::new(Mutex::new(Vec::<u64>::new()));
    let seen_vis_srv = Arc::clone(&seen_vis);
    let server = thread::spawn(move || {
        let mut rx = Vec::new();
        let mut tx = Vec::new();
        while server_ep
            .recv_blocking(&mut rx, Some(Duration::from_secs(2)))
            .is_ok()
        {
            let op = rx[7];
            let req_id = u64::from_le_bytes(rx[8..16].try_into().unwrap());
            let body = &rx[20..];
            match op {
                0x01 => {
                    let mut b = Vec::new();
                    b.extend_from_slice(&WORKER_DATA_PROTO_VERSION.to_le_bytes());
                    b.extend_from_slice(&16_384u32.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x81, req_id, &b);
                }
                0x20 => {
                    let vis_ms = u64::from_le_bytes(body[4..12].try_into().unwrap());
                    seen_vis_srv.lock().unwrap().push(vis_ms);
                    let mut b = Vec::new();
                    b.extend_from_slice(&1u64.to_le_bytes());
                    b.extend_from_slice(&0u32.to_le_bytes());
                    write_rvdr_resp(&mut tx, 0x88, req_id, &b);
                }
                0x22 => {
                    let vis_ms = u64::from_le_bytes(body[20..28].try_into().unwrap());
                    seen_vis_srv.lock().unwrap().push(vis_ms);
                    write_rvdr_resp(&mut tx, 0x8A, req_id, &0u32.to_le_bytes());
                }
                _ => break,
            }
            server_ep
                .send_blocking(&tx, Some(Duration::from_secs(2)))
                .unwrap();
        }
    });
    let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 1)).unwrap();
    let q = client
        .queue_create_or_open("subms", 8, Duration::from_micros(500))
        .unwrap();
    let _ = client
        .queue_get(q.queue_id, 1, 1, Duration::from_nanos(1))
        .unwrap();
    let _ = client.queue_get(q.queue_id, 1, 1, Duration::ZERO).unwrap();
    client.close();
    server.join().unwrap();
    assert_eq!(*seen_vis.lock().unwrap(), vec![1, 1, 0]);
}

#[test]
fn m2_from_remote_maps_all_status_codes_cleanly() {
    assert!(matches!(
        WardenDataError::from_remote(1, "bad".into()),
        WardenDataError::InvalidRequest(m) if m == "bad"
    ));
    assert!(matches!(
        WardenDataError::from_remote(2, "missing".into()),
        WardenDataError::NotFound(m) if m == "missing"
    ));
    assert!(matches!(
        WardenDataError::from_remote(3, "full".into()),
        WardenDataError::QueueFull
    ));
    assert!(matches!(
        WardenDataError::from_remote(4, "delivery 42 not found or expired".into()),
        WardenDataError::DeliveryNotFound(42)
    ));
    assert!(matches!(
        WardenDataError::from_remote(5, "unsupported RVDR version 9 (supported 1..=2)".into()),
        WardenDataError::UnsupportedVersion {
            found: 9,
            min: 1,
            max: 2
        }
    ));
    assert!(matches!(
        WardenDataError::from_remote(6, "bad frame".into()),
        WardenDataError::Protocol(m) if m == "bad frame"
    ));
    assert!(matches!(
        WardenDataError::from_remote(7, "denied".into()),
        WardenDataError::Unauthorized(m) if m == "denied"
    ));
    assert!(matches!(
        WardenDataError::from_remote(8, "no upstream".into()),
        WardenDataError::UpstreamUnavailable(m) if m == "no upstream"
    ));
    assert!(matches!(
        WardenDataError::from_remote(9, "message length 9000 exceeds max 4096".into()),
        WardenDataError::MessageTooLarge {
            len: 9000,
            max: 4096
        }
    ));
    assert!(matches!(
        WardenDataError::from_remote(10, "boom".into()),
        WardenDataError::RemoteInternal(m) if m == "boom"
    ));
    assert!(matches!(
        WardenDataError::from_remote(99, "future".into()),
        WardenDataError::RemoteError { code: 99, message } if message == "future"
    ));
}

#[test]
fn m6_effective_fence_deadline_fails_closed_when_unverified_leases_exist() {
    let parent = LeaseGuardian::new();
    let t0 = Instant::now();
    parent
        .register_lease(HeldLeaseRecord::new(
            1,
            "res",
            LeaseKind::Lock,
            FencingToken(7),
            t0 + Duration::from_secs(30),
            30_000,
            Duration::from_millis(500),
        ))
        .unwrap();
    let snap = DataSessionSnapshot::capture(JobId::new(0, 1), Vec::new(), &parent, Vec::new());

    let resumed = LeaseGuardian::new();
    let t_res = Instant::now();
    snap.restore_resume(&resumed, t_res).unwrap();
    assert!(resumed.has_unverified_leases());

    // Fail-closed: both effective_fence_deadline_at and fence_remaining_ms_at force immediate stop!
    assert_eq!(
        resumed.effective_fence_deadline_at(Some(t_res + Duration::from_secs(60)), t_res),
        Some(t_res)
    );
    assert_eq!(
        resumed.effective_fence_deadline_at(None, t_res),
        Some(t_res)
    );
    assert_eq!(resumed.fence_remaining_ms_at(t_res), Some(0));

    // Once verified, fence opens to the verified safe stop deadline!
    let verified_dl = t_res + Duration::from_secs(10);
    resumed
        .mark_verified(1, "res", FencingToken(7), verified_dl, 40_000)
        .unwrap();
    assert!(!resumed.has_unverified_leases());
    assert_eq!(
        resumed.effective_fence_deadline_at(Some(t_res + Duration::from_secs(60)), t_res),
        Some(verified_dl - Duration::from_millis(500))
    );
    assert_eq!(resumed.fence_remaining_ms_at(t_res), Some(9_500));
}

#[test]
fn m7_on_deadline_breach_callback_reentering_guardian_never_deadlocks() {
    let guardian = LeaseGuardian::new();
    let g_cb = guardian.clone();
    let reentered = Arc::new(AtomicUsize::new(0));
    let r_cb = Arc::clone(&reentered);

    guardian.set_breach_callback(Arc::new(move |ev| {
        assert!(g_cb.is_frozen());
        let _ = g_cb.check_local(ev.object_id, &ev.resource);
        let _ = g_cb.active_lease_count();
        let dropped = g_cb.drop_lease(ev.object_id, &ev.resource);
        assert!(dropped.is_some());
        // Even registering a fresh replacement lease inside the callback must not deadlock!
        g_cb.register_lease(HeldLeaseRecord::new(
            ev.object_id + 100,
            "replacement",
            LeaseKind::Lock,
            FencingToken(ev.fencing_token.0 + 1),
            ev.detected_at + Duration::from_secs(30),
            30_000,
            Duration::from_millis(500),
        ))
        .unwrap();
        r_cb.fetch_add(1, Ordering::Release);
    }));

    let t0 = Instant::now();
    guardian
        .register_lease(HeldLeaseRecord::new(
            5,
            "reenter",
            LeaseKind::Lock,
            FencingToken(1),
            t0 + Duration::from_secs(2),
            2_000,
            Duration::from_millis(500),
        ))
        .unwrap();

    let events = guardian.poll_deadlines_at(t0 + Duration::from_millis(1_500));
    assert_eq!(events.len(), 1);
    assert_eq!(reentered.load(Ordering::Acquire), 1);
    assert_eq!(
        guardian.check_local_at(5, "reenter", t0 + Duration::from_millis(1_500)),
        LocalLeaseStatus::NotHeld
    );
    assert!(
        guardian
            .check_local_at(105, "replacement", t0 + Duration::from_millis(1_500))
            .is_valid()
    );
}

#[test]
fn data_session_snapshot_v2_carries_the_whole_job_id_in_ten_bytes() {
    let job = JobId::new(0x1234, 0x0123_4567_89ab_cdef);
    let guardian = LeaseGuardian::new();
    let snap = DataSessionSnapshot::capture(job, Vec::new(), &guardian, Vec::new());
    let bytes = snap.encode().unwrap();
    #[rustfmt::skip]
    let want: [u8; 28] = [
        b'R', b'V', b'W', b'D',
        0x02, 0x00,
        0x34, 0x12, 0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01,
        0, 0, 0, 0,
        0, 0, 0, 0,
        0, 0, 0, 0,
    ];
    assert_eq!(bytes, want);

    let decoded = DataSessionSnapshot::decode(&bytes).unwrap();
    assert_eq!(decoded.job_id, job);
    let resumed = decoded
        .restore_resume(&LeaseGuardian::new(), Instant::now())
        .unwrap();
    assert_eq!(resumed.job_id, job);

    let mut zero = decoded.clone();
    zero.job_id = JobId::ZERO;
    assert!(matches!(
        zero.restore_resume(&LeaseGuardian::new(), Instant::now()),
        Err(WardenDataError::Snapshot(_))
    ));
    assert!(matches!(
        zero.restore_handover(&LeaseGuardian::new(), Instant::now(), 0),
        Err(WardenDataError::Snapshot(_))
    ));
}

#[test]
fn rvdr_hello_v3_bytes_are_pinned_and_decoded_by_the_worker() {
    use rvisor_worker_data::RequestView;

    let job = JobId::new(0x1234, 0x0123_4567_89ab_cdef);
    let mut frame = Vec::new();
    rvisor_warden_data::proto::encode_hello_into(&mut frame, 0x0807_0605_0403_0201, 3, 3, job)
        .unwrap();
    #[rustfmt::skip]
    let want: [u8; 34] = [
        b'R', b'V', b'D', b'R',
        0x03, 0x00,
        0x01,
        0x01,
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
        14, 0, 0, 0,
        0x03, 0x00,
        0x03, 0x00,
        0x34, 0x12, 0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01,
    ];
    assert_eq!(frame, want);

    let view = rvisor_worker_data::proto::decode_request_view(&want).unwrap();
    assert_eq!(view.header.req_id, 0x0807_0605_0403_0201);
    match view.request {
        RequestView::Hello {
            min_version,
            max_version,
            job_id,
        } => assert_eq!((min_version, max_version, job_id), (3, 3, job)),
        other => panic!("not a Hello: {other:?}"),
    }
}

#[test]
fn data_session_snapshot_uses_rvwd_magic_and_rejects_rvds() {
    assert_eq!(
        DATA_SNAPSHOT_MAGIC,
        rvisor_protocol::magic::WARDEN_DATA_SNAPSHOT_MAGIC
    );
    assert_eq!(DATA_SNAPSHOT_MAGIC, *b"RVWD");
    let snap = DataSessionSnapshot::capture(
        JobId::new(0, 42),
        Vec::new(),
        &LeaseGuardian::new(),
        Vec::new(),
    );
    let mut bytes = snap.encode().expect("encode DataSessionSnapshot");
    assert_eq!(&bytes[0..4], b"RVWD");
    assert_eq!(DataSessionSnapshot::decode(&bytes).unwrap(), snap);

    // Explicitly reject `rvisor-infra-data`'s `"RVDS"` magic.
    bytes[0..4].copy_from_slice(b"RVDS");
    let err = DataSessionSnapshot::decode(&bytes).expect_err("RVDS magic must be rejected");
    assert!(
        matches!(err, WardenDataError::Snapshot(ref msg) if msg.contains("magic")),
        "unexpected error for RVDS magic: {err:?}"
    );
}
