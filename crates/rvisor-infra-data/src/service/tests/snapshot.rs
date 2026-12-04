use super::*;

/// One failed sync: the batch is cut off the log and reported not applied. Two (the cut
/// fails too): reported unknown, and a restart does replay it.
#[test]
fn failed_durable_write_is_reported_truly_and_never_applied_twice() {
    for (fails, unknown, after_restart) in [(1, false, 7), (2, true, 47)] {
        let dir = fresh_dir("single");
        let mut node = start(dir.path());
        assert_eq!(node.client.counter_add(node.counter, 7, true).unwrap(), 7);
        node.log.fail_next_syncs(fails);

        let failed = node.client.counter_add(node.counter, 40, true).unwrap_err();
        assert_eq!(failed.outcome_unknown(), unknown, "{failed:?}");
        let refused = node
            .client
            .counter_add(node.counter, 100, true)
            .unwrap_err();
        assert_eq!(
            refused.status_code(),
            StatusCode::InternalError,
            "{refused:?}"
        );
        assert!(!refused.outcome_unknown());
        assert_eq!(node.counter(), 7);

        assert_eq!(node.counter_after_restart(dir.path()), after_restart);
    }
}

#[test]
fn failed_pipelined_durable_burst_is_reported_truly_and_never_applied_twice() {
    for (fails, status, after_restart) in [
        (1, StatusCode::InternalError, 7),
        (2, StatusCode::Timeout, 47),
    ] {
        let dir = fresh_dir("burst");
        let mut node = start(dir.path());
        let before = node.log.sync_count();
        assert_eq!(node.pipelined_adds(&[3, 4]), [StatusCode::Ok; 2]);
        assert_eq!(node.log.sync_count() - before, 1, "one burst, one sync");
        node.log.fail_next_syncs(fails);

        assert_eq!(node.pipelined_adds(&[10; 4]), [status; 4]);
        assert_eq!(
            node.pipelined_adds(&[100; 2]),
            [StatusCode::InternalError; 2]
        );
        assert_eq!(node.counter(), 7);

        assert_eq!(node.counter_after_restart(dir.path()), after_restart);
    }
}

#[test]
fn effective_raft_compact_bytes_never_clamps_configured_threshold_down() {
    let max_snap = rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES as u64; // 31.75 MiB
    // Default 64 MiB exceeds 2 * 31.75 MiB (63.5 MiB) and must never be clamped downward.
    assert_eq!(
        effective_raft_compact_bytes(DEFAULT_RAFT_COMPACT_BYTES, 16 * 1024 * 1024, max_snap),
        DEFAULT_RAFT_COMPACT_BYTES
    );
    // Larger operator threshold (128 MiB) must also stay intact.
    assert_eq!(
        effective_raft_compact_bytes(128 * 1024 * 1024, 30 * 1024 * 1024, max_snap),
        128 * 1024 * 1024
    );
    // Smaller >= 1 MiB threshold scales up to 2 * last_snapshot_bytes, capped at 2 * max_snap.
    assert_eq!(
        effective_raft_compact_bytes(4 * 1024 * 1024, 10 * 1024 * 1024, max_snap),
        20 * 1024 * 1024
    );
    assert_eq!(
        effective_raft_compact_bytes(4 * 1024 * 1024, 40 * 1024 * 1024, max_snap),
        max_snap.saturating_mul(2)
    );
    // With DEFAULT_RAFT_MAX_SNAPSHOT_BYTES (128 MiB), 40 MiB snapshot scales up to 80 MiB.
    assert_eq!(
        effective_raft_compact_bytes(
            DEFAULT_RAFT_COMPACT_BYTES,
            40 * 1024 * 1024,
            DEFAULT_RAFT_MAX_SNAPSHOT_BYTES,
        ),
        80 * 1024 * 1024
    );
    assert_eq!(
        effective_raft_compact_bytes(
            DEFAULT_RAFT_COMPACT_BYTES,
            200 * 1024 * 1024,
            DEFAULT_RAFT_MAX_SNAPSHOT_BYTES,
        ),
        DEFAULT_RAFT_MAX_SNAPSHOT_BYTES.saturating_mul(2)
    );
    // Sub-1 MiB test thresholds remain exact.
    assert_eq!(
        effective_raft_compact_bytes(64 * 1024, 10 * 1024 * 1024, max_snap),
        64 * 1024
    );
}

#[test]
fn estimated_snapshot_bytes_matches_encoded_snapshot_with_fenced_sessions_and_held_locks() {
    use crate::catalog::session_holder_id;

    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("start server")
        .spawn();
    let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

    let job_a = JobId {
        shard: 3,
        sequence: 101,
    };
    let job_b = JobId {
        shard: 7,
        sequence: 202,
    };

    // Open fenced sessions across multiple jobs, plus one plain session and one closed fenced
    // session so highest_placement_epochs has more entries than active fenced_sessions.
    let (sid_plain, _) = cli.open_session(60_000, "plain-session").unwrap();
    let (sid_a1, _) = cli.session_open_fenced(60_000, job_a, 1, 1).unwrap();
    let (sid_a2, _) = cli.session_open_fenced(60_000, job_a, 1, 2).unwrap();
    let (sid_b1, _) = cli.session_open_fenced(60_000, job_b, 1, 5).unwrap();
    cli.close_session(sid_b1).unwrap();
    let _ = (sid_plain, sid_a1);

    // 1. With fenced sessions and placement epochs (no LockObject bodies yet),
    // `estimated_snapshot_bytes()` must match `encode_snapshot()` byte-for-byte.
    let est_sessions_only = svc.estimated_snapshot_bytes();
    let encoded_sessions_only = svc
        .encode_snapshot(18, LeaderTerm(4))
        .expect("encode RVDS v4 snapshot with fenced sessions");
    assert_eq!(
        est_sessions_only,
        encoded_sessions_only.len(),
        "estimated_snapshot_bytes ({est_sessions_only}) must exactly match encoded RVDS v4 snapshot ({}) with fenced sessions and placement epochs",
        encoded_sessions_only.len()
    );

    // 2. Acquire two session-bound locks on different lock objects so `held_locks` is also
    // populated in the RVDS v4 trailing section.
    let lock1 = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "est-v2", "l1"))
        .unwrap();
    let lock2 = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "est-v2", "l2"))
        .unwrap();
    let holder_a2 = session_holder_id(sid_a2);
    cli.lock_acquire(lock1.object_id, &holder_a2, LockMode::Exclusive, 60_000, 0)
        .unwrap();
    cli.lock_acquire(lock2.object_id, &holder_a2, LockMode::Exclusive, 60_000, 0)
        .unwrap();

    let est = svc.estimated_snapshot_bytes();
    let encoded = svc
        .encode_snapshot(19, LeaderTerm(4))
        .expect("encode RVDS v4 snapshot");

    // `LockObject::estimated_snapshot_bytes()` is an upper-bound formula over `LeaseEngine`;
    // subtract only that known per-lock-body slack and assert exact byte-for-byte equality
    // for everything else (header, catalog, sessions, fenced_sessions, placement_epochs, and
    // held_locks).
    let lock_body_slack: usize = {
        let cat = svc.catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.by_id
            .values()
            .filter_map(|entry| match &entry.body {
                PrimitiveBody::Lock(lock) => {
                    let est_body = lock.estimated_snapshot_bytes();
                    let actual_body = lock.encode_snapshot().unwrap().len();
                    Some(est_body - actual_body)
                }
                _ => None,
            })
            .sum()
    };
    assert_eq!(
        est - lock_body_slack,
        encoded.len(),
        "estimated_snapshot_bytes minus LockObject body slack must exactly match encoded RVDS v4 snapshot ({}) with fenced sessions, placement epochs, and held locks",
        encoded.len()
    );

    let restored = DataService::in_memory();
    let (idx, term) = restored.restore_snapshot(&encoded).expect("restore");
    assert_eq!(idx, 19);
    assert_eq!(term, LeaderTerm(4));
    assert_eq!(restored.estimated_snapshot_bytes(), est);

    drop(cli);
    drop(server);
}

#[test]
fn effective_raft_snapshot_ceiling_handles_small_and_large_limits() {
    assert_eq!(effective_raft_snapshot_ceiling(0), 0);
    // Valid small ceilings (<= 64 KiB) must not underflow to 0 and disable compaction.
    assert_eq!(effective_raft_snapshot_ceiling(4 * 1024), 4 * 1024 - 256);
    assert_eq!(
        effective_raft_snapshot_ceiling(64 * 1024),
        64 * 1024 - 4 * 1024
    );
    // >= 1 MiB applies the full 64 KiB safety margin.
    assert_eq!(
        effective_raft_snapshot_ceiling(1024 * 1024),
        1024 * 1024 - RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES
    );
    assert_eq!(
        effective_raft_snapshot_ceiling(DEFAULT_RAFT_MAX_SNAPSHOT_BYTES),
        DEFAULT_RAFT_MAX_SNAPSHOT_BYTES - RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES
    );
}

#[test]
fn estimated_snapshot_bytes_matches_when_only_one_v2_trailing_table_is_non_empty() {
    use crate::catalog::session_holder_id;

    // Case A: ONLY `highest_placement_epochs` is non-empty (fenced session opened then closed;
    // `fenced_sessions` and `held_locks` are both empty).
    {
        let svc = Arc::new(DataService::in_memory());
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("start server")
            .spawn();
        let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

        let job = JobId {
            shard: 2,
            sequence: 77,
        };
        let (sid, _) = cli.session_open_fenced(60_000, job, 1, 9).unwrap();
        cli.close_session(sid).unwrap();

        let est = svc.estimated_snapshot_bytes();
        let encoded = svc.encode_snapshot(5, LeaderTerm(2)).expect("encode");
        assert_eq!(
            est,
            encoded.len(),
            "estimated_snapshot_bytes must match exact RVDS v4 size when only highest_placement_epochs is non-empty"
        );

        drop(cli);
        drop(server);
    }

    // Case B: ONLY `held_locks` is non-empty (plain unfenced session holds a session-bound lock;
    // `fenced_sessions` and `highest_placement_epochs` are both empty).
    {
        let svc = Arc::new(DataService::in_memory());
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("start server")
            .spawn();
        let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

        let (sid_plain, _) = cli.open_session(60_000, "plain-lock-holder").unwrap();
        let lock = cli
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Lock,
                "est-v2-only-locks",
                "l1",
            ))
            .unwrap();
        let holder = session_holder_id(sid_plain);
        cli.lock_acquire(lock.object_id, &holder, LockMode::Exclusive, 60_000, 0)
            .unwrap();

        let est = svc.estimated_snapshot_bytes();
        let encoded = svc.encode_snapshot(6, LeaderTerm(2)).expect("encode");
        let lock_body_slack: usize = {
            let cat = svc.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter_map(|entry| match &entry.body {
                    PrimitiveBody::Lock(l) => {
                        Some(l.estimated_snapshot_bytes() - l.encode_snapshot().unwrap().len())
                    }
                    _ => None,
                })
                .sum()
        };
        assert_eq!(
            est - lock_body_slack,
            encoded.len(),
            "estimated_snapshot_bytes minus LockObject body slack must match exact RVDS v4 size when only held_locks is non-empty"
        );

        drop(cli);
        drop(server);
    }
}

#[test]
fn frozen_snapshot_point_in_time_isolation_and_byte_identity() {
    use crate::catalog::session_holder_id;

    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("start server")
        .spawn();
    let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

    // Open a regular session + a fenced session.
    let (sid_plain, _) = cli.open_session(60_000, "plain-sess").unwrap();
    let job = JobId {
        shard: 3,
        sequence: 42,
    };
    let (sid_fenced, _) = cli.session_open_fenced(60_000, job, 1, 1).unwrap();

    // Populate all 7 primitive types + an ephemeral object + an extra object to delete later.
    let ring = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "iso", "r"))
        .unwrap();
    cli.ring_append_batch(ring.object_id, &[b"r0", b"r1", b"r2", b"r3"], true)
        .unwrap();
    let fetched = cli
        .ring_fetch(ring.object_id, "reader-a", 0, 2, 1024, 0)
        .unwrap();
    assert_eq!(fetched.items.len(), 2);

    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "iso", "q"))
        .unwrap();
    cli.queue_put_batch(queue.object_id, &[b"q0", b"q1", b"q2"], true)
        .unwrap();
    let in_flight = cli
        .queue_get(queue.object_id, "worker-a", 1, 0, 30_000, false)
        .unwrap();
    assert_eq!(in_flight.len(), 1);

    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "iso", "d"))
        .unwrap();
    cli.dict_put(
        dict.object_id,
        &[
            (b"k1".to_vec(), b"v1".to_vec()),
            (b"k2".to_vec(), b"v2".to_vec()),
            (b"k_del".to_vec(), b"gone".to_vec()),
        ],
        true,
    )
    .unwrap();
    cli.dict_delete(dict.object_id, &[b"k_del"], true).unwrap();

    let eph_dict = cli
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "iso",
            sid_plain,
        ))
        .unwrap();
    cli.dict_put(
        eph_dict.object_id,
        &[(b"ek".to_vec(), b"ev".to_vec())],
        true,
    )
    .unwrap();

    let to_delete = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "iso", "doomed"))
        .unwrap();
    cli.dict_put(
        to_delete.object_id,
        &[(b"stay".to_vec(), b"yes".to_vec())],
        true,
    )
    .unwrap();

    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "iso", "c"))
        .unwrap();
    assert_eq!(cli.counter_add(counter.object_id, 42, true).unwrap(), 42);

    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "iso", "l"))
        .unwrap();
    let fenced_holder = session_holder_id(sid_fenced);
    let lock_grant = cli
        .lock_acquire(
            lock.object_id,
            &fenced_holder,
            LockMode::Exclusive,
            30_000,
            0,
        )
        .unwrap();

    let rlock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::RLock, "iso", "rl"))
        .unwrap();
    let rlock_g1 = cli
        .lock_acquire(rlock.object_id, "rh", LockMode::Exclusive, 30_000, 0)
        .unwrap();
    let _rlock_g2 = cli
        .lock_acquire(rlock.object_id, "rh", LockMode::Exclusive, 30_000, 0)
        .unwrap();

    let rwlock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::RWLock, "iso", "rwl"))
        .unwrap();
    let rw_g1 = cli
        .lock_acquire(rwlock.object_id, "sh1", LockMode::Shared, 30_000, 0)
        .unwrap();
    let _rw_g2 = cli
        .lock_acquire(rwlock.object_id, "sh2", LockMode::Shared, 30_000, 0)
        .unwrap();

    let fut_resolved = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "iso", "f-res"))
        .unwrap();
    cli.future_resolve(
        fut_resolved.object_id,
        fut_resolved.write_token,
        false,
        0,
        b"done-val",
    )
    .unwrap();
    let sub = cli
        .future_subscribe(fut_resolved.object_id, fut_resolved.read_token, "sub-1", 0)
        .unwrap();
    assert!(sub.delivered);
    assert!(
        cli.future_ack_notification(fut_resolved.object_id, sub.delivery_id)
            .unwrap()
    );

    let fut_pending = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "iso", "f-pend"))
        .unwrap();

    // Capture point-in-time frozen snapshot AND synchronous baseline BEFORE mutations.
    let frozen = svc
        .capture_frozen_snapshot(77, LeaderTerm(5))
        .expect("capture frozen snapshot");
    let expected_bytes = svc
        .encode_snapshot(77, LeaderTerm(5))
        .expect("encode baseline snapshot");

    // Mutate EVERY primitive, catalog, and session AFTER capture.
    cli.ring_append_batch(ring.object_id, &[b"r4-post", b"r5-post"], true)
        .unwrap();
    let _ = cli
        .ring_fetch(ring.object_id, "reader-a", 2, 4, 1024, 0)
        .unwrap();
    cli.queue_put_batch(queue.object_id, &[b"q3-post"], true)
        .unwrap();
    assert_eq!(
        cli.queue_ack(queue.object_id, &[in_flight[0].delivery_id], true)
            .unwrap(),
        1
    );
    cli.dict_put(
        dict.object_id,
        &[
            (b"k1".to_vec(), b"v1-mutated".to_vec()),
            (b"k_new".to_vec(), b"post".to_vec()),
        ],
        true,
    )
    .unwrap();
    cli.dict_delete(dict.object_id, &[b"k2"], true).unwrap();
    assert_eq!(cli.counter_add(counter.object_id, 100, true).unwrap(), 142);
    cli.lock_release(lock.object_id, &fenced_holder, lock_grant.fencing_token)
        .unwrap();
    cli.lock_acquire(
        lock.object_id,
        "other-holder",
        LockMode::Exclusive,
        30_000,
        0,
    )
    .unwrap();
    cli.lock_release(rlock.object_id, "rh", rlock_g1.fencing_token)
        .unwrap();
    cli.lock_release(rwlock.object_id, "sh1", rw_g1.fencing_token)
        .unwrap();
    cli.future_resolve(
        fut_pending.object_id,
        fut_pending.write_token,
        false,
        0,
        b"late-resolution",
    )
    .unwrap();
    let _ = cli
        .future_subscribe(
            fut_resolved.object_id,
            fut_resolved.read_token,
            "sub-post",
            0,
        )
        .unwrap();
    let _post_obj = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "iso",
            "post-only",
        ))
        .unwrap();
    cli.delete_object(to_delete.object_id).unwrap();
    cli.close_session(sid_plain).unwrap();
    let _ = cli.open_session(60_000, "post-sess").unwrap();
    let _ = cli.session_open_fenced(60_000, job, 1, 2).unwrap();

    // Encode frozen snapshot AFTER all post-capture mutations and verify byte-for-byte identity.
    let frozen_bytes = frozen.encode().expect("encode frozen snapshot");
    assert_eq!(
        frozen_bytes, expected_bytes,
        "frozen snapshot bytes must be byte-for-byte identical to pre-mutation encode_snapshot"
    );

    // Restore frozen snapshot into a fresh DataService and verify zero mutation leakage.
    let restored_svc = Arc::new(DataService::in_memory());
    let (r_idx, r_term) = restored_svc
        .restore_snapshot(&frozen_bytes)
        .expect("restore frozen snapshot");
    assert_eq!(r_idx, 77);
    assert_eq!(r_term, LeaderTerm(5));

    let restored_srv = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&restored_svc),
    )
    .expect("start restored server")
    .spawn();
    let mut rcli = DataClient::connect(restored_srv.bound_addr()).expect("connect restored");

    // Ring: 4 items (r0..r3), no r4-post/r5-post.
    let r_stats = rcli.ring_stats(ring.object_id).unwrap();
    assert_eq!(r_stats.len, 4);
    let r_items = rcli
        .ring_fetch(ring.object_id, "verify", 0, 10, 4096, 0)
        .unwrap();
    let payloads: Vec<&[u8]> = r_items.items.iter().map(|i| i.payload.as_slice()).collect();
    assert_eq!(payloads, vec![b"r0".as_slice(), b"r1", b"r2", b"r3"]);

    // Queue: 3 items (q0..q2, with q0 folded back from in-flight), no q3-post.
    let q_stats = rcli.queue_stats(queue.object_id).unwrap();
    assert_eq!(q_stats.queued, 3);
    assert_eq!(q_stats.total_acked, 0);

    // Dict: k1=v1, k2=v2, no k_new, no k_del.
    let got = rcli
        .dict_get(
            dict.object_id,
            &[b"k1".as_slice(), b"k2", b"k_new", b"k_del"],
            false,
        )
        .unwrap();
    assert_eq!(
        got[0].as_ref().map(|x| x.value.as_slice()),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        got[1].as_ref().map(|x| x.value.as_slice()),
        Some(b"v2".as_slice())
    );
    assert!(got[2].is_none());
    assert!(got[3].is_none());

    // Ephemeral dict + doomed dict still exist; post-only counter does not.
    let eph_got = rcli.dict_get(eph_dict.object_id, &[b"ek"], false).unwrap();
    assert_eq!(
        eph_got[0].as_ref().map(|x| x.value.as_slice()),
        Some(b"ev".as_slice())
    );
    let doomed_got = rcli
        .dict_get(to_delete.object_id, &[b"stay"], false)
        .unwrap();
    assert_eq!(
        doomed_got[0].as_ref().map(|x| x.value.as_slice()),
        Some(b"yes".as_slice())
    );

    // Counter: 42 (not 142).
    assert_eq!(rcli.counter_get(counter.object_id, false).unwrap(), 42);

    // Lock: still held by fenced_holder at original fencing token.
    let chk = rcli
        .lock_check(lock.object_id, &fenced_holder, lock_grant.fencing_token)
        .unwrap();
    assert_eq!(chk.fencing_token, lock_grant.fencing_token);

    // Futures: fut_resolved is resolved with "done-val"; fut_pending is still unresolved.
    let aw_res = rcli
        .future_await(fut_resolved.object_id, fut_resolved.read_token, 0)
        .unwrap();
    assert!(aw_res.resolved);
    assert_eq!(aw_res.payload, b"done-val");
    let aw_pend = rcli
        .future_await(fut_pending.object_id, fut_pending.read_token, 0)
        .unwrap();
    assert!(!aw_pend.resolved);

    // Plain session is still active in restored service.
    rcli.heartbeat_session(sid_plain, 60_000).unwrap();

    drop(rcli);
    drop(restored_srv);
    drop(cli);
    drop(server);
}

#[test]
fn canonical_v4_snapshot_always_encodes_trailing_counts_and_rejects_omitted_counts() {
    let svc = DataService::in_memory();
    let est = svc.estimated_snapshot_bytes();
    let encoded = svc.encode_snapshot(1, LeaderTerm(1)).expect("encode empty");
    assert_eq!(
        est,
        encoded.len(),
        "estimated_snapshot_bytes must match canonical empty RVDS v4 snapshot"
    );

    // The 12 bytes immediately preceding the 4-byte CRC32C trailer are the three zero u32 counts.
    let payload_end = encoded.len() - 4;
    assert_eq!(&encoded[payload_end - 12..payload_end], &[0u8; 12]);

    // Strip the 12 trailing zero-count bytes and recompute CRC32C: restore_snapshot must reject it.
    let mut truncated = encoded[..payload_end - 12].to_vec();
    let crc = crc32c(&truncated);
    truncated.extend_from_slice(&crc.to_le_bytes());

    let restored = DataService::in_memory();
    let err = restored
        .restore_snapshot(&truncated)
        .expect_err("RVDS v4 snapshot missing trailing counts must be rejected");
    assert!(
        matches!(err, DataError::InvalidFrame(_)),
        "expected InvalidFrame error for truncated RVDS v4 snapshot, got {err:?}"
    );
}
