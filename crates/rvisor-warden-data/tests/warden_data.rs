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

use rvisor_ring::{RingConfig, RingEndpoint, RingPair, RingPairConfig};
use rvisor_warden_data::{
    DATA_SNAPSHOT_MAGIC, DataSessionSnapshot, DeadlineBreachEvent, FencingToken, HeldLeaseRecord,
    LeaseGuardian, LeaseKind, LocalLeaseStatus, RestoreMode, SeekTarget, SnapshotQueueClaim,
    SnapshotRingCursor, WARDEN_DATA_SNAPSHOT_VERSION, WardenDataClient, WardenDataError,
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
    let server_deadline = t0 + Duration::from_millis(220);
    let safety_margin = Duration::from_millis(140); // safe stop at t0 + 80 ms!
    guardian
        .register_lease(HeldLeaseRecord::new(
            99,
            "watchdog-lock",
            LeaseKind::Lock,
            FencingToken(1),
            server_deadline,
            220,
            safety_margin,
        ))
        .unwrap();

    let wait_until = Instant::now() + Duration::from_secs(2);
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

    let snap = DataSessionSnapshot::capture(777, cursors.clone(), &parent_guardian, claims.clone());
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
    assert_eq!(resumed.sandbox_id, 777);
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

    let clone_a = decoded.restore_clone(888, &clone_guardian_a);
    let clone_guardian_b = LeaseGuardian::new();
    let clone_b = decoded.restore_clone(889, &clone_guardian_b);

    for (clone_sess, g, expected_id) in [
        (&clone_a, &clone_guardian_a, 888u64),
        (&clone_b, &clone_guardian_b, 889u64),
    ] {
        assert_eq!(clone_sess.mode, RestoreMode::Clone);
        assert_eq!(clone_sess.sandbox_id, expected_id);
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
        DataSessionSnapshot::decode(b"XXXX\x01\x00"),
        Err(WardenDataError::Snapshot(_))
    ));
    let mut bad_ver = Vec::new();
    bad_ver.extend_from_slice(&DATA_SNAPSHOT_MAGIC);
    bad_ver.extend_from_slice(&99u16.to_le_bytes());
    bad_ver.extend_from_slice(&0u64.to_le_bytes());
    assert!(matches!(
        DataSessionSnapshot::decode(&bad_ver),
        Err(WardenDataError::UnsupportedVersion { found: 99, .. })
    ));

    let valid = DataSessionSnapshot::capture(1, Vec::new(), &LeaseGuardian::new(), Vec::new())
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
    out.extend_from_slice(&1u16.to_le_bytes());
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
            .recv_blocking(&mut rx, Some(Duration::from_secs(2)))
            .is_ok()
        {
            let op = rx[7];
            let req_id = u64::from_le_bytes(rx[8..16].try_into().unwrap());
            match op {
                0x01 => {
                    // Hello -> HelloAck(ver=1, max_msg=16384)
                    let mut body = Vec::new();
                    body.extend_from_slice(&1u16.to_le_bytes());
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
                .send_blocking(&tx, Some(Duration::from_secs(2)))
                .unwrap();
        }
    });

    let mut client = WardenDataClient::connect_endpoint(client_ep, 123).unwrap();
    assert_eq!(client.negotiated_version(), 1);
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
