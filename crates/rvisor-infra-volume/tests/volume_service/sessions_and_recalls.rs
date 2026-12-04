use std::sync::Arc;

use rvisor_infra_volume::{
    HeldLease, InodeId, LeaseMode, LocalWalVolumeLog, LockKind, LockResult, ManualClock,
    ROOT_INODE, RecallNotice, RecallReason, SessionId, VolumeConfig, VolumeError, VolumeMessage,
    VolumeRequest, VolumeResponse, VolumeService, VolumeServiceConfig, WireVolumeError,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};

use crate::harness::{call, job, make_service, put_extent, temp_dir};

#[test]
fn session_placement_epoch_fencing_and_sequence_idempotency() {
    let dir = temp_dir("session-fence");
    let clock = Arc::new(ManualClock::new(40_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 50;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();

    let (s1, _, _) = svc
        .open_session(vol, 0, job(9), PlacementEpoch(1), vec![])
        .unwrap();

    // Exclusive create with seq=1; retrying same (s1, seq=1) returns exact cached reply!
    let r1 = call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "once.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let r1_retry = call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "once.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    assert_eq!(r1, r1_retry);
    let ino = match r1 {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    // Acquire lease and publish with seq=3; retrying seq=3 does NOT double-increment version!
    let ep = match call(
        &svc,
        s1,
        2,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    let delta = put_extent(&*store, 0, &vec![0x55; 4096]);
    let p1 = call(
        &svc,
        s1,
        3,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![delta.clone()],
            mtime_unix_ms: 40_100,
            expected_base_versions: Some(vec![(0, 0)]),
        },
    )
    .unwrap();
    let p1_retry = call(
        &svc,
        s1,
        3,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![delta],
            mtime_unix_ms: 40_100,
            expected_base_versions: Some(vec![(0, 0)]),
        },
    )
    .unwrap();
    assert_eq!(p1, p1_retry);
    assert_eq!(
        p1,
        VolumeResponse::Publish {
            new_size: 4096,
            committed_versions: vec![(0, 1)],
        }
    );

    // Move job to new worker (PlacementEpoch(2)), re-presenting held lease + one bogus stale lease.
    let stale_held = HeldLease::File {
        inode: ino,
        mode: LeaseMode::Exclusive,
        epoch: 9999,
    };
    let valid_held = HeldLease::File {
        inode: ino,
        mode: LeaseMode::Exclusive,
        epoch: ep,
    };
    let (s2, _, revoked) = svc
        .open_session(
            vol,
            0,
            job(9),
            PlacementEpoch(2),
            vec![valid_held, stale_held],
        )
        .unwrap();
    assert_ne!(s1, s2);
    assert_eq!(revoked, vec![stale_held]);

    // Stale placement epoch cannot hijack active session!
    assert!(matches!(
        svc.open_session(vol, 0, job(9), PlacementEpoch(1), vec![]),
        Err(VolumeError::StalePlacementEpoch {
            current: PlacementEpoch(2),
            offered: PlacementEpoch(1),
        })
    ));

    // Old session s1 is immediately fenced!
    assert!(matches!(
        call(&svc, s1, 4, VolumeRequest::Getattr { inode: ino }),
        Err(VolumeError::StaleSession(sid)) if sid == s1
    ));

    // New session s2 keeps the job's lease and can publish smoothly.
    let p2 = call(
        &svc,
        s2,
        1,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 4096, &vec![0x66; 4096])],
            mtime_unix_ms: 40_200,
            expected_base_versions: None,
        },
    )
    .unwrap();
    assert_eq!(
        p2,
        VolumeResponse::Publish {
            new_size: 8192,
            committed_versions: vec![(4096, 1)],
        }
    );
}

// ---------------------------------------------------------------------------
// 6. Two-part recall timing (silence vs progress), AnnouncePause, and
//    on_leader_change() grace extension (B:F16.3, B:F14.5, Demo 11)
// ---------------------------------------------------------------------------

#[test]
fn recall_timing_silence_progress_pause_and_leader_grace() {
    let dir = temp_dir("timers");
    let clock = Arc::new(ManualClock::new(1_000));
    let cfg = VolumeServiceConfig {
        recall_silence_ms: 5_000,
        leader_grace_ms: 10_000,
        ..VolumeServiceConfig::default()
    };
    let (_store, log, svc) = make_service(&dir, clock.clone(), None, cfg);

    let vol = 60;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let mk_file = |seq: u64, name: &str| -> InodeId {
        match call(
            &svc,
            sess_a,
            seq,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: name.into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected: {other:?}"),
        }
    };

    // Case 1: Dead/silent holder revoked after recall_silence_ms (5s).
    let f_dead = mk_file(1, "dead.bin");
    let _ep_dead = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::AcquireLease {
            inode: f_dead,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    // T = 1_000: B contends -> recall deadline = 6_000.
    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: f_dead,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    clock.set_ms(5_999);
    // Retries MUST NOT extend dead holder's silence deadline!
    assert!(matches!(
        call(
            &svc,
            sess_b,
            2,
            VolumeRequest::AcquireLease {
                inode: f_dead,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    clock.set_ms(6_000);
    // Expired -> B immediately acquires Exclusive lease!
    assert!(matches!(
        call(
            &svc,
            sess_b,
            3,
            VolumeRequest::AcquireLease {
                inode: f_dead,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Case 2: Active publisher reporting progress keeps lease far past recall_silence_ms!
    let f_prog = mk_file(3, "huge.bin");
    let ep_prog = match call(
        &svc,
        sess_a,
        4,
        VolumeRequest::AcquireLease {
            inode: f_prog,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    clock.set_ms(10_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            4,
            VolumeRequest::AcquireLease {
                inode: f_prog,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    // At T=14_000, A reports 2 GiB remaining -> extends silence deadline to 19_000.
    clock.set_ms(14_000);
    call(
        &svc,
        sess_a,
        5,
        VolumeRequest::ReportRecallProgress {
            inode: f_prog,
            epoch: ep_prog,
            bytes_remaining: 2 * 1024 * 1024 * 1024,
        },
    )
    .unwrap();
    // At T=18_500 (well past initial 15_000!), A STILL holds the lease!
    clock.set_ms(18_500);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            5,
            VolumeRequest::AcquireLease {
                inode: f_prog,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // A reports progress again -> extends to 23_500, then releases gracefully at T=22_000.
    call(
        &svc,
        sess_a,
        6,
        VolumeRequest::ReportRecallProgress {
            inode: f_prog,
            epoch: ep_prog,
            bytes_remaining: 512 * 1024 * 1024,
        },
    )
    .unwrap();
    clock.set_ms(22_000);
    call(
        &svc,
        sess_a,
        7,
        VolumeRequest::ReleaseLease {
            inode: f_prog,
            epoch: ep_prog,
        },
    )
    .unwrap();
    assert!(matches!(
        call(
            &svc,
            sess_b,
            6,
            VolumeRequest::AcquireLease {
                inode: f_prog,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Case 3: Planned pause (`AnnouncePause`) excuses silence until deadline, revokes on overrun!
    let f_pause = mk_file(8, "paused.bin");
    call(
        &svc,
        sess_a,
        9,
        VolumeRequest::AcquireLease {
            inode: f_pause,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap();
    clock.set_ms(30_000);
    call(
        &svc,
        0,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job(1),
            until_unix_ms: 50_000,
        },
    )
    .unwrap();
    // Recall arrives at T=31_000 (normal silence would expire at 36_000, but pause excuses until 50_000).
    clock.set_ms(31_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            7,
            VolumeRequest::AcquireLease {
                inode: f_pause,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    clock.set_ms(49_999);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            8,
            VolumeRequest::AcquireLease {
                inode: f_pause,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // Overruns announced pause at T=50_000 -> revoked!
    clock.set_ms(50_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            9,
            VolumeRequest::AcquireLease {
                inode: f_pause,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Case 4: Leader change grace (`on_leader_change()`) extends active recall timers!
    let f_leader = mk_file(10, "leader.bin");
    call(
        &svc,
        sess_a,
        11,
        VolumeRequest::AcquireLease {
            inode: f_leader,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap();
    clock.set_ms(60_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            10,
            VolumeRequest::AcquireLease {
                inode: f_leader,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // At T=64_000 (1s before silence expiry at 65_000), leader changes -> grace extends to 74_000!
    clock.set_ms(64_000);
    let new_term = log.advance_term();
    assert_eq!(svc.on_leader_change().unwrap(), new_term);
    assert_eq!(new_term, LeaderTerm(2));

    clock.set_ms(73_999);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            11,
            VolumeRequest::AcquireLease {
                inode: f_leader,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    clock.set_ms(74_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            12,
            VolumeRequest::AcquireLease {
                inode: f_leader,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
}

// ---------------------------------------------------------------------------
// 7. Conditional compaction (V4, B:F17.3): skips concurrently modified extents
//    without clobbering writer updates
// ---------------------------------------------------------------------------

#[test]
fn open_session_enforces_volume_tenant_isolation_and_replay() {
    let dir = temp_dir("tenant-isolation");
    let clock = Arc::new(ManualClock::new(100_000));
    let vol_t7 = 700u64;
    let vol_t0 = 701u64;

    let (orig_s7, file_ino) = {
        let (_store, _log, svc) = make_service(
            &dir,
            Arc::clone(&clock),
            None,
            VolumeServiceConfig::default(),
        );

        // Capture the exact wire error reply for a missing vol_t7 BEFORE creating it.
        let missing_err = svc
            .open_session(vol_t7, 8, job(88), PlacementEpoch(1), vec![])
            .expect_err("missing volume must return NoSuchVolume");
        assert!(
            matches!(missing_err, VolumeError::NoSuchVolume(700)),
            "expected NoSuchVolume(700), got: {missing_err:?}"
        );
        let missing_wire_bytes = VolumeMessage::Response(Err(WireVolumeError::from(&missing_err)))
            .encode_frame(42)
            .unwrap();

        svc.create_volume(
            vol_t7,
            VolumeConfig {
                tenant_id: 7,
                ..VolumeConfig::default()
            },
        )
        .unwrap();
        svc.create_volume(
            vol_t0,
            VolumeConfig {
                tenant_id: 0,
                ..VolumeConfig::default()
            },
        )
        .unwrap();

        let idx_before_refusal = svc.last_applied_index();

        // Tenant 8 must be refused on tenant 7's volume with the exact same NoSuchVolume error
        // and byte-identical wire reply as a missing volume (no existence oracle), even when
        // presenting a higher placement epoch and spoofed held leases.
        let err_t8 = svc
            .open_session(
                vol_t7,
                8,
                job(88),
                PlacementEpoch(99),
                vec![HeldLease::File {
                    inode: ROOT_INODE,
                    mode: LeaseMode::Exclusive,
                    epoch: 1,
                }],
            )
            .expect_err("tenant 8 must be refused on tenant 7's volume");
        assert!(
            matches!(err_t8, VolumeError::NoSuchVolume(700)),
            "expected NoSuchVolume(700) for tenant 8, got: {err_t8:?}"
        );
        assert_eq!(err_t8.wire_code(), 1);
        let wrong_tenant_wire_bytes = VolumeMessage::Response(Err(WireVolumeError::from(&err_t8)))
            .encode_frame(42)
            .unwrap();
        assert_eq!(
            wrong_tenant_wire_bytes, missing_wire_bytes,
            "wrong-tenant and missing-volume OpenSession replies must be byte-identical"
        );

        // Tenant 0 gets no wildcard privilege on a non-zero tenant volume.
        let err_t0 = svc
            .open_session(vol_t7, 0, job(89), PlacementEpoch(1), vec![])
            .expect_err("tenant 0 must not bypass tenant 7 check");
        assert!(
            matches!(err_t0, VolumeError::NoSuchVolume(700)),
            "expected NoSuchVolume(700) for tenant 0, got: {err_t0:?}"
        );

        // Refused opens must not advance the log or create session/lease/lock/epoch state.
        assert_eq!(
            svc.last_applied_index(),
            idx_before_refusal,
            "refused OpenSession must not append to the volume log"
        );
        // If session_id 1 had been created for job(88), a lookup on session 1 would succeed.
        assert!(matches!(
            call(&svc, 1, 1, VolumeRequest::Getattr { inode: ROOT_INODE }),
            Err(VolumeError::StaleSession(1))
        ));
        assert!(svc.list_locks(vol_t7, ROOT_INODE).unwrap().is_empty());

        // Tenant 7 opens successfully at epoch 1 (proving refused epoch 99 left no state),
        // creates a file, acquires an exclusive lease and byte-range lock.
        let (s7, _, revoked) = svc
            .open_session(vol_t7, 7, job(77), PlacementEpoch(1), vec![])
            .expect("tenant 7 must be granted a session on tenant 7's volume");
        assert!(revoked.is_empty());
        let file_ino = match call(
            &svc,
            s7,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "secret.txt".into(),
                mode: 0o600,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected create response: {other:?}"),
        };
        assert!(matches!(
            call(
                &svc,
                s7,
                2,
                VolumeRequest::AcquireLease {
                    inode: file_ino,
                    mode: LeaseMode::Exclusive,
                },
            )
            .unwrap(),
            VolumeResponse::LeaseGranted { .. }
        ));
        assert!(matches!(
            call(
                &svc,
                s7,
                3,
                VolumeRequest::Lock {
                    inode: file_ino,
                    owner: 1,
                    kind: LockKind::Exclusive,
                    start: 0,
                    len: 0,
                },
            )
            .unwrap(),
            VolumeResponse::Lock {
                result: LockResult::Acquired,
                ..
            }
        ));

        // Another refused attempt by tenant 8 (even reusing job(77) at a higher epoch!)
        // must not evict tenant 7's session, lease, or lock.
        let idx_before_hijack = svc.last_applied_index();
        let hijack_err = svc
            .open_session(vol_t7, 8, job(77), PlacementEpoch(50), vec![])
            .expect_err("tenant 8 must not hijack tenant 7's job/session");
        assert!(matches!(hijack_err, VolumeError::NoSuchVolume(700)));
        assert_eq!(svc.last_applied_index(), idx_before_hijack);
        assert_eq!(svc.list_locks(vol_t7, file_ino).unwrap().len(), 1);
        assert!(matches!(
            call(&svc, s7, 4, VolumeRequest::Getattr { inode: file_ino }).unwrap(),
            VolumeResponse::Getattr { .. }
        ));

        // Tenant 0 volume is opened with tenant 0 and refuses tenant 7.
        let (s0, _, _) = svc
            .open_session(vol_t0, 0, job(10), PlacementEpoch(1), vec![])
            .expect("tenant 0 must open tenant 0 volume");
        assert!(s0 > 0);
        assert!(matches!(
            svc.open_session(vol_t0, 7, job(11), PlacementEpoch(1), vec![]),
            Err(VolumeError::NoSuchVolume(701))
        ));

        (s7, file_ino)
    };

    // Reopen from persisted WAL and verify replay preserves tenant enforcement and session state.
    let (_store2, _log2, svc2) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let err_replay_t8 = svc2
        .open_session(vol_t7, 8, job(90), PlacementEpoch(1), vec![])
        .expect_err("replayed service must refuse tenant 8 on tenant 7's volume");
    assert!(matches!(err_replay_t8, VolumeError::NoSuchVolume(700)));
    let (s7_after_replay, _, _) = svc2
        .open_session(vol_t7, 7, job(91), PlacementEpoch(1), vec![])
        .expect("replayed service must grant tenant 7 on tenant 7's volume");
    assert!(s7_after_replay > 0);
    // Original session and lock survived replay intact.
    assert_eq!(svc2.list_locks(vol_t7, file_ino).unwrap().len(), 1);
    assert!(matches!(
        call(
            &svc2,
            orig_s7,
            5,
            VolumeRequest::Getattr { inode: file_ino },
        )
        .unwrap(),
        VolumeResponse::Getattr { .. }
    ));
}

#[test]
fn open_session_preserves_applied_seqs_only_for_same_instance_and_same_epoch() {
    let store = Arc::new(rvisor_blob::MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig {
        max_session_dedup_entries: 4,
        ..VolumeServiceConfig::default()
    };
    let svc = VolumeService::open(store, log, clock, None, cfg).unwrap();

    let vol_id = 777u64;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let j = job(42);
    let inst_a = 0x1111_2222_3333_4444u64;
    let inst_b = 0x5555_6666_7777_8888u64;

    let (s1, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_a, vec![])
        .unwrap();

    // Commit Create (seq 1), Rename (seq 2), Unlink (seq 3).
    let created = match call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "a.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let renamed = match call(
        &svc,
        s1,
        2,
        VolumeRequest::Rename {
            old_parent: ROOT_INODE,
            old_name: "a.txt".into(),
            new_parent: ROOT_INODE,
            new_name: "b.txt".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(replaced_inode, None);
            attr
        }
        other => panic!("expected Renamed, got {other:?}"),
    };
    assert_eq!(renamed.inode, created.inode);
    assert_eq!(
        call(
            &svc,
            s1,
            3,
            VolumeRequest::Unlink {
                parent: ROOT_INODE,
                name: "b.txt".into(),
                is_dir: false,
            },
        )
        .unwrap(),
        VolumeResponse::Unlinked {
            deleted_inode: created.inode,
        }
    );

    // 1. Reopen with SAME client_instance and SAME placement_epoch -> keeps applied_seqs!
    let (s2, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_a, vec![])
        .unwrap();
    assert_ne!(s2, s1);
    assert_eq!(
        call(
            &svc,
            s2,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "a.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap(),
        VolumeResponse::Attr {
            attr: created.clone()
        }
    );
    assert_eq!(
        call(
            &svc,
            s2,
            2,
            VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "a.txt".into(),
                new_parent: ROOT_INODE,
                new_name: "b.txt".into(),
            },
        )
        .unwrap(),
        VolumeResponse::Renamed {
            attr: renamed.clone(),
            replaced_inode: None,
        }
    );
    assert_eq!(
        call(
            &svc,
            s2,
            3,
            VolumeRequest::Unlink {
                parent: ROOT_INODE,
                name: "b.txt".into(),
                is_dir: false,
            },
        )
        .unwrap(),
        VolumeResponse::Unlinked {
            deleted_inode: created.inode,
        }
    );

    // 2. Eviction past max_session_dedup_entries (4): push seqs 4, 5 so seq 1 is evicted
    //    while seqs 2..=5 stay cached across another same-instance same-epoch reopen.
    let f4 = match call(
        &svc,
        s2,
        4,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "keep4.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let _ = call(
        &svc,
        s2,
        5,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "keep5.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let (s3, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_a, vec![])
        .unwrap();
    // Seq 4 is still cached; seq 1 was evicted so replaying seq 1 re-executes and creates a new inode!
    assert_eq!(
        call(
            &svc,
            s3,
            4,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "keep4.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap(),
        VolumeResponse::Attr { attr: f4.clone() }
    );
    let evicted_reexec = match call(
        &svc,
        s3,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "a.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr on evicted seq re-execution, got {other:?}"),
    };
    assert_ne!(
        evicted_reexec.inode, created.inode,
        "evicted seq must execute anew rather than returning stale cached reply"
    );

    // 3. Reopen with DIFFERENT client_instance at SAME placement_epoch -> starts empty!
    let (s4, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_b, vec![])
        .unwrap();
    let err_diff_inst = call(
        &svc,
        s4,
        4,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "keep4.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err_diff_inst, VolumeError::AlreadyExists(_)),
        "different client_instance must start with empty applied_seqs, got {err_diff_inst:?}"
    );

    // 4. Reopen with SAME client_instance at NEWER placement_epoch -> starts empty!
    let _ = call(
        &svc,
        s4,
        10,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "epoch1.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let (s5, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(2), inst_b, vec![])
        .unwrap();
    let err_new_epoch = call(
        &svc,
        s5,
        10,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "epoch1.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err_new_epoch, VolumeError::AlreadyExists(_)),
        "newer placement_epoch must start with empty applied_seqs, got {err_new_epoch:?}"
    );

    // 5. Reopen with client_instance == 0 never inherits applied_seqs even at same epoch.
    let (s6, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(2), 0, vec![])
        .unwrap();
    let _ = call(
        &svc,
        s6,
        20,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "zero_inst.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let (s7, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(2), 0, vec![])
        .unwrap();
    let err_zero_inst = call(
        &svc,
        s7,
        20,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "zero_inst.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err_zero_inst, VolumeError::AlreadyExists(_)),
        "client_instance == 0 must not inherit applied_seqs, got {err_zero_inst:?}"
    );
}

#[test]
fn pause_ends_on_newer_epoch_open_session_keeps_same_epoch_and_prunes_on_tick() {
    use rvisor_infra_volume::Clock;
    let store = Arc::new(rvisor_blob::MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let svc =
        VolumeService::open(store.clone(), log.clone(), clock.clone(), None, cfg.clone()).unwrap();

    let vol_id = 778u64;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let job_a = job(101);
    let job_b = job(102);
    let job_c = job(103);
    let job_d = job(104);

    let (sess_a1, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    let f1 = match call(
        &svc,
        sess_a1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "pause_file1.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let f2 = match call(
        &svc,
        sess_a1,
        2,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "pause_file2.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };

    // Job A holds Exclusive lease on f1 and announces a 60s pause under epoch 2.
    assert!(matches!(
        call(
            &svc,
            sess_a1,
            3,
            VolumeRequest::AcquireLease {
                inode: f1.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    call(
        &svc,
        sess_a1,
        4,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: 10_000 + 60_000,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((70_000, PlacementEpoch(2))));

    // 1. OpenSession at the SAME epoch (2) MUST keep the pause.
    let (_sess_a2, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((70_000, PlacementEpoch(2))));

    // Contender Job B triggers recall on f1 at t = 10_000. Because Job A is paused until 70_000,
    // advancing past normal recall_silence_ms still does NOT revoke the lease.
    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: f1.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    clock.advance_ms(silence_ms + 100);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "active pause kept across same-epoch reopen must excuse recall past normal silence deadline"
    );

    // 2. OpenSession at a NEWER epoch (3 > 2) clears the pause AND grants the resumed job one
    //    normal recall interval from the resume time (not immediate revocation and not pause_until).
    let (sess_a3, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(3), vec![])
        .unwrap();
    assert_eq!(
        svc.pause_entry(job_a),
        None,
        "newer-epoch OpenSession must clear job_a's pause"
    );
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain pending recall at the resume tick"
    );
    clock.advance_ms(silence_ms - 1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain pending recall until resume + recall_silence_ms"
    );
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "clearing pause on resume must expire pending recall at resume + recall_silence_ms (not pause_until)"
    );

    // 3. After clearing the pause, a fresh contender recall on f2 uses the normal silence deadline
    //    (not the cleared pause deadline).
    let now_after = clock.now_unix_ms();
    assert!(matches!(
        call(
            &svc,
            sess_a3,
            1,
            VolumeRequest::AcquireLease {
                inode: f2.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    // Announce another long pause under epoch 3, then immediately resume at epoch 4.
    call(
        &svc,
        sess_a3,
        2,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: now_after + 120_000,
        },
    )
    .unwrap();
    assert_eq!(
        svc.pause_entry(job_a),
        Some((now_after + 120_000, PlacementEpoch(3)))
    );
    let (_sess_a4, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(4), vec![])
        .unwrap();
    assert_eq!(svc.pause_entry(job_a), None);

    assert!(matches!(
        call(
            &svc,
            sess_b,
            2,
            VolumeRequest::AcquireLease {
                inode: f2.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    clock.advance_ms(silence_ms - 1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "contender recall after pause cleared must expire at normal recall_silence_ms"
    );

    // 4. Expired pause entries are pruned via replicated tick command and persist across WAL replay.
    let t_base = clock.now_unix_ms();
    let (sess_c, _, _) = svc
        .open_session(vol_id, 0, job_c, PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_d, _, _) = svc
        .open_session(vol_id, 0, job_d, PlacementEpoch(2), vec![])
        .unwrap();
    call(
        &svc,
        sess_c,
        1,
        VolumeRequest::AnnouncePause {
            job_id: job_c,
            until_unix_ms: t_base + 5_000,
        },
    )
    .unwrap();
    call(
        &svc,
        sess_d,
        1,
        VolumeRequest::AnnouncePause {
            job_id: job_d,
            until_unix_ms: t_base + 20_000,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_count(), 2);

    clock.advance_ms(4_999);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    assert_eq!(svc.pause_count(), 2);

    clock.advance_ms(1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    assert_eq!(svc.pause_entry(job_c), None);
    assert_eq!(
        svc.pause_entry(job_d),
        Some((t_base + 20_000, PlacementEpoch(2)))
    );

    // Reopen from WAL: pruned job_c stays absent and job_d retains its announced_epoch.
    drop(svc);
    let reopened = VolumeService::open(store, log, clock, None, cfg).unwrap();
    assert_eq!(reopened.pause_entry(job_c), None);
    assert_eq!(
        reopened.pause_entry(job_d),
        Some((t_base + 20_000, PlacementEpoch(2)))
    );
}

#[test]
fn resumed_paused_job_gets_one_recall_interval_from_resume() {
    use rvisor_infra_volume::Clock;

    let store = Arc::new(rvisor_blob::MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let t0 = 10_000u64;
    let clock = Arc::new(ManualClock::new(t0));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let svc =
        VolumeService::open(store.clone(), log.clone(), clock.clone(), None, cfg.clone()).unwrap();

    let vol_id = 779u64;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let job_a = job(201);
    let job_b = job(202);
    let job_c = job(203);

    let (sess_a1, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    let create_file = |sess: SessionId, seq: u64, name: &str| -> InodeId {
        match call(
            &svc,
            sess,
            seq,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: name.into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        }
    };

    let f_timeout = create_file(sess_a1, 1, "resume_timeout.bin");
    let f_progress = create_file(sess_a1, 2, "resume_progress.bin");
    let f_release = create_file(sess_a1, 3, "resume_release.bin");
    let f_no_pause = create_file(sess_a1, 4, "no_pause_reopen.bin");

    let acquire_excl = |sess: SessionId, seq: u64, inode: InodeId| -> u64 {
        match call(
            &svc,
            sess,
            seq,
            VolumeRequest::AcquireLease {
                inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap()
        {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("expected LeaseGranted, got {other:?}"),
        }
    };

    let e_timeout = acquire_excl(sess_a1, 5, f_timeout);
    let e_progress = acquire_excl(sess_a1, 6, f_progress);
    let e_release = acquire_excl(sess_a1, 7, f_release);

    // At t0: Job B contends on all three leases -> recalls issued with silence_deadline = t0 + S.
    for (seq, inode) in [(1, f_timeout), (2, f_progress), (3, f_release)] {
        assert!(matches!(
            call(
                &svc,
                sess_b,
                seq,
                VolumeRequest::AcquireLease {
                    inode,
                    mode: LeaseMode::Exclusive,
                },
            )
            .unwrap(),
            VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
        ));
    }

    // Job A announces a pause until T (far later) under epoch 2.
    let pause_until = t0 + 60_000;
    call(
        &svc,
        sess_a1,
        8,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: pause_until,
        },
    )
    .unwrap();
    assert_eq!(
        svc.pause_entry(job_a),
        Some((pause_until, PlacementEpoch(2)))
    );

    // Time advances past t0 + S to t1 (still well before T).
    clock.advance_ms(silence_ms + 10_000);
    let t1 = clock.now_unix_ms();
    assert!(t1 > t0 + silence_ms);
    assert!(t1 + silence_ms < pause_until);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "pause must keep leases alive while paused past t0 + S"
    );

    // At t1, Job A opens a session at a newer epoch (3 > 2), re-presenting all three leases.
    let held = vec![
        HeldLease::File {
            inode: f_timeout,
            mode: LeaseMode::Exclusive,
            epoch: e_timeout,
        },
        HeldLease::File {
            inode: f_progress,
            mode: LeaseMode::Exclusive,
            epoch: e_progress,
        },
        HeldLease::File {
            inode: f_release,
            mode: LeaseMode::Exclusive,
            epoch: e_release,
        },
    ];
    let (sess_a2, _, revoked) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(3), held)
        .unwrap();
    assert!(
        revoked.is_empty(),
        "re-presented leases must still be valid on resume OpenSession"
    );
    assert_eq!(
        svc.pause_entry(job_a),
        None,
        "newer-epoch OpenSession must clear job_a's pause"
    );

    // Tick at t1: leases MUST still be held (not immediately revoked).
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain recalled leases at t1"
    );

    // Advance to t1 + S - 1: leases MUST still be held.
    clock.advance_ms(silence_ms - 1);
    assert_eq!(clock.now_unix_ms(), t1 + silence_ms - 1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain recalled leases at t1 + S - 1"
    );

    // Within [t1, t1 + S), ReportRecallProgress on f_progress and ReleaseLease on f_release work.
    assert_eq!(
        call(
            &svc,
            sess_a2,
            1,
            VolumeRequest::ReportRecallProgress {
                inode: f_progress,
                epoch: e_progress,
                bytes_remaining: 4096,
            },
        )
        .unwrap(),
        VolumeResponse::Unit
    );
    assert_eq!(
        call(
            &svc,
            sess_a2,
            2,
            VolumeRequest::ReleaseLease {
                inode: f_release,
                epoch: e_release,
            },
        )
        .unwrap(),
        VolumeResponse::Unit
    );
    // B can immediately acquire the released lease.
    assert!(matches!(
        call(
            &svc,
            sess_b,
            4,
            VolumeRequest::AcquireLease {
                inode: f_release,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Advance 1 ms to t1 + S (still well before T): f_timeout is revoked, f_progress is kept.
    clock.advance_ms(1);
    assert_eq!(clock.now_unix_ms(), t1 + silence_ms);
    assert!(clock.now_unix_ms() < pause_until);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "without progress or release, f_timeout must be revoked at t1 + S (not T)"
    );
    // B can now acquire f_timeout, while f_progress is still held by A (extended by progress).
    assert!(matches!(
        call(
            &svc,
            sess_b,
            5,
            VolumeRequest::AcquireLease {
                inode: f_timeout,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    assert!(matches!(
        call(
            &svc,
            sess_b,
            6,
            VolumeRequest::AcquireLease {
                inode: f_progress,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));

    // f_progress expires at (t1 + S - 1) + S = t1 + 2*S - 1.
    clock.advance_ms(silence_ms - 2);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(svc.tick_timeouts().unwrap(), 1);

    // An OpenSession for a job with NO pause must NOT extend its pending recall deadline.
    let (sess_c1, _, _) = svc
        .open_session(vol_id, 0, job_c, PlacementEpoch(1), vec![])
        .unwrap();
    let e_no_pause = acquire_excl(sess_c1, 1, f_no_pause);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            7,
            VolumeRequest::AcquireLease {
                inode: f_no_pause,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_c
    ));
    clock.advance_ms(silence_ms - 100);
    let (_sess_c2, _, revoked_c) = svc
        .open_session(
            vol_id,
            0,
            job_c,
            PlacementEpoch(2),
            vec![HeldLease::File {
                inode: f_no_pause,
                mode: LeaseMode::Exclusive,
                epoch: e_no_pause,
            }],
        )
        .unwrap();
    assert!(revoked_c.is_empty());
    clock.advance_ms(100);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "OpenSession without a pause must not extend pending recall deadlines"
    );

    // Directory lease pending recall gets the same one-interval extension when a pause ends.
    let d_resume = match call(
        &svc,
        sess_a2,
        3,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "resume_dir".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let ep_d = match call(
        &svc,
        sess_a2,
        4,
        VolumeRequest::AcquireDirLease {
            dir_inode: d_resume,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    assert!(matches!(
        call(
            &svc,
            sess_b,
            8,
            VolumeRequest::AcquireDirLease {
                dir_inode: d_resume,
                reserved_ino_count: 8,
            },
        ),
        Ok(VolumeResponse::DirLeasePendingRecall { holder_job_id }) if holder_job_id == job_a
    ));
    let dir_pause_until = clock.now_unix_ms() + 60_000;
    call(
        &svc,
        sess_a2,
        5,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: dir_pause_until,
        },
    )
    .unwrap();
    clock.advance_ms(silence_ms + 5_000);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    let (_sess_a3, _, revoked_d) = svc
        .open_session(
            vol_id,
            0,
            job_a,
            PlacementEpoch(4),
            vec![HeldLease::Dir {
                dir_inode: d_resume,
                epoch: ep_d,
            }],
        )
        .unwrap();
    assert!(revoked_d.is_empty());
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(silence_ms - 1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "dir lease recall must expire at resume + recall_silence_ms"
    );
}

struct DropAfterApplyServiceTransport {
    svc: Arc<VolumeService>,
    state: std::sync::Mutex<DropAfterApplyState>,
}

struct DropAfterApplyState {
    drop_after_apply_pause: usize,
    sent: Vec<rvisor_warden_volume::VolumeRequestEnvelope>,
}

impl DropAfterApplyServiceTransport {
    fn new(svc: Arc<VolumeService>) -> Self {
        Self {
            svc,
            state: std::sync::Mutex::new(DropAfterApplyState {
                drop_after_apply_pause: 0,
                sent: Vec::new(),
            }),
        }
    }

    fn set_drop_after_apply_pause(&self, n: usize) {
        self.state.lock().unwrap().drop_after_apply_pause = n;
    }

    fn sent_len(&self) -> usize {
        self.state.lock().unwrap().sent.len()
    }

    fn sent_since(&self, start: usize) -> Vec<rvisor_warden_volume::VolumeRequestEnvelope> {
        self.state.lock().unwrap().sent[start..].to_vec()
    }
}

impl rvisor_warden_volume::VolumeTransport for DropAfterApplyServiceTransport {
    fn send_request(
        &self,
        envelope: rvisor_warden_volume::VolumeRequestEnvelope,
    ) -> Result<rvisor_warden_volume::VolumeResponse, rvisor_warden_volume::VolumeClientError> {
        let is_pause = matches!(
            envelope.request,
            rvisor_warden_volume::VolumeRequest::AnnouncePause { .. }
        );
        self.state.lock().unwrap().sent.push(envelope.clone());

        let frame = rvisor_warden_volume::VolumeMessage::Request(envelope)
            .encode_frame(1)
            .unwrap();
        let (_, srv_msg) = VolumeMessage::decode_frame(&frame).unwrap();
        let srv_env = match srv_msg {
            VolumeMessage::Request(env) => env,
            other => panic!("expected Request, got {other:?}"),
        };
        let srv_res = self
            .svc
            .execute(srv_env)
            .map_err(|e| WireVolumeError::from(&e));

        if is_pause {
            let mut st = self.state.lock().unwrap();
            if st.drop_after_apply_pause > 0 {
                st.drop_after_apply_pause -= 1;
                return Err(rvisor_warden_volume::VolumeClientError::Disconnected(
                    "injected lost AnnouncePause reply after service apply".into(),
                ));
            }
        }

        let resp_frame = VolumeMessage::Response(srv_res).encode_frame(1).unwrap();
        let (_, cli_msg) = rvisor_warden_volume::VolumeMessage::decode_frame(&resp_frame).unwrap();
        match cli_msg {
            rvisor_warden_volume::VolumeMessage::Response(Ok(resp)) => Ok(resp),
            rvisor_warden_volume::VolumeMessage::Response(Err(err)) => Err(
                rvisor_warden_volume::VolumeClientError::from_wire_error(err),
            ),
            other => panic!("expected Response, got {other:?}"),
        }
    }
}

#[test]
fn announce_pause_lost_reply_not_replayed_on_newer_epoch_reconnect() {
    use rvisor_infra_volume::Clock;

    let dir = temp_dir("announce-pause-no-replay");
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let (_store, _log, svc) = make_service(&dir, clock.clone(), None, cfg);

    let vol_id = 401;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();

    let job_a = job(1);
    let job_b = job(2);
    let transport = Arc::new(DropAfterApplyServiceTransport::new(svc.clone()));

    let (session, revoked) = rvisor_warden_volume::VolumeSession::open_with_retries(
        vol_id,
        job_a,
        PlacementEpoch(1),
        vec![],
        Arc::clone(&transport),
        1,
    )
    .unwrap();
    assert!(revoked.is_empty());

    let (sess_b, _, _) = svc
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    // Job A creates a file and acquires an Exclusive lease; Job B triggers a recall.
    let f1 = match session
        .call(rvisor_warden_volume::VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "pause_no_replay.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: false,
        })
        .unwrap()
    {
        rvisor_warden_volume::VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let lease_epoch = match session
        .call(rvisor_warden_volume::VolumeRequest::AcquireLease {
            inode: f1,
            mode: rvisor_warden_volume::LeaseMode::Exclusive,
        })
        .unwrap()
    {
        rvisor_warden_volume::VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    session.track_file_lease(f1, rvisor_warden_volume::LeaseMode::Exclusive, lease_epoch);

    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));

    // AnnouncePause(T) is applied at epoch 1, but replies are lost until retries are exhausted.
    let t_pause = clock.now_unix_ms() + silence_ms + 60_000;
    transport.set_drop_after_apply_pause(2);
    let err = session.announce_pause(t_pause).unwrap_err();
    assert!(
        err.is_transient_disconnect(),
        "expected transient disconnect, got {err:?}"
    );
    assert_eq!(
        svc.pause_entry(job_a),
        Some((t_pause, PlacementEpoch(1))),
        "service must have applied the epoch-1 pause before the reply was lost"
    );
    assert!(
        session.pending_unacked_seqs().is_empty(),
        "failed announce_pause must not stay in pending_unacked"
    );

    // While still paused at epoch 1, silence is excused past normal recall_silence_ms.
    clock.advance_ms(silence_ms + 5_000);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);

    // Reconnect at epoch 2 opens a new session (ending the pause) and must NOT replay AnnouncePause.
    let sent_before_reconnect = transport.sent_len();
    let outcome = session.reconnect(PlacementEpoch(2)).unwrap();
    assert!(
        outcome.replayed.is_empty(),
        "reconnect(E+1) must not replay AnnouncePause: {:?}",
        outcome.replayed
    );
    let sent_after = transport.sent_since(sent_before_reconnect);
    assert!(
        !sent_after.iter().any(|env| matches!(
            env.request,
            rvisor_warden_volume::VolumeRequest::AnnouncePause { .. }
        )),
        "no AnnouncePause may be sent on the new session after reconnect: {sent_after:?}"
    );
    assert_eq!(
        svc.pause_entry(job_a),
        None,
        "service must have no pause for job_a after reconnect(E+1)"
    );

    // The recalled lease now expires at resume + recall_silence_ms, not at t_pause.
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(silence_ms - 1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "recalled lease must expire at resume + recall_silence_ms once pause is cleared"
    );
}

#[test]
fn announce_pause_lowering_deadline_reschedules_pending_recalls() {
    use rvisor_infra_volume::Clock;

    let dir = temp_dir("announce-pause-lower-deadline");
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let (_store, _log, svc) = make_service(&dir, clock.clone(), None, cfg);

    let vol1 = 501;
    let vol2 = 502;
    svc.create_volume(vol1, VolumeConfig::default()).unwrap();
    svc.create_volume(vol2, VolumeConfig::default()).unwrap();

    let job_a = job(1);
    let job_b = job(2);

    // Multi-volume resume transition: vol1 moves to epoch 2 while vol2 still has an active
    // session at epoch 1.
    let (_sess_a_v1_e1, _, _) = svc
        .open_session(vol1, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_a_v2_e1, _, _) = svc
        .open_session(vol2, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_a_v1_e2, _, _) = svc
        .open_session(vol1, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    let (sess_b_v1, _, _) = svc
        .open_session(vol1, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    // Job A acquires both a file lease and a directory lease on vol1.
    let f1 = match call(
        &svc,
        sess_a_v1_e2,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "lowered_pause.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: false,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let d1 = match call(
        &svc,
        sess_a_v1_e2,
        2,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "lowered_pause_dir".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    assert!(matches!(
        call(
            &svc,
            sess_a_v1_e2,
            3,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    assert!(matches!(
        call(
            &svc,
            sess_a_v1_e2,
            4,
            VolumeRequest::AcquireDirLease {
                dir_inode: d1,
                reserved_ino_count: 8,
            },
        )
        .unwrap(),
        VolumeResponse::DirLeaseGranted { .. }
    ));

    // Epoch-1 session on vol2 announces a long pause T_long, then Job B triggers recalls on
    // vol1 so both recall expiries enter recall_heap at T_long.
    let t0 = clock.now_unix_ms();
    let t_long = t0 + silence_ms + 60_000;
    let t_short = t0 + silence_ms + 5_000;

    call(
        &svc,
        sess_a_v2_e1,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_long,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_long, PlacementEpoch(1))));

    assert!(matches!(
        call(
            &svc,
            sess_b_v1,
            1,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    assert!(matches!(
        call(
            &svc,
            sess_b_v1,
            2,
            VolumeRequest::AcquireDirLease {
                dir_inode: d1,
                reserved_ino_count: 8,
            },
        )
        .unwrap(),
        VolumeResponse::DirLeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));

    // Past the base silence deadline, T_long excuses both recalls.
    clock.advance_ms(silence_ms + 1_000);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);

    // Epoch-2 session on vol1 announces a shorter pause T_short < T_long.
    call(
        &svc,
        sess_a_v1_e2,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_short,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_short, PlacementEpoch(2))));

    // An older-epoch announcement (epoch 1 < epoch 2) is ignored.
    call(
        &svc,
        sess_a_v2_e1,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_long + 10_000,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_short, PlacementEpoch(2))));

    // Both recalls must now expire at T_short (not wait until T_long).
    let to_before_short = (t_short - 1) - clock.now_unix_ms();
    clock.advance_ms(to_before_short);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);

    clock.advance_ms(1);
    assert_eq!(clock.now_unix_ms(), t_short);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        2,
        "lowering pause via newer-epoch AnnouncePause must reschedule pending file and dir recalls to T_short"
    );

    // Raising a pause at the same epoch keeps the later deadline without premature revocation.
    assert!(matches!(
        call(
            &svc,
            sess_a_v1_e2,
            5,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    let t_base = clock.now_unix_ms();
    let t_mid = t_base + silence_ms + 5_000;
    let t_far = t_base + silence_ms + 20_000;
    call(
        &svc,
        sess_a_v1_e2,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_mid,
        },
    )
    .unwrap();
    assert!(matches!(
        call(
            &svc,
            sess_b_v1,
            3,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    call(
        &svc,
        sess_a_v1_e2,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_far,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_far, PlacementEpoch(2))));
    clock.advance_ms(t_mid - clock.now_unix_ms());
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms((t_far - 1) - clock.now_unix_ms());
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(svc.tick_timeouts().unwrap(), 1);
}

#[test]
fn poll_recalls_is_idempotent_until_lease_released_downgraded_or_revoked() {
    let dir = temp_dir("poll-recalls-idempotent");
    let clock = Arc::new(ManualClock::new(1_000));
    let cfg = VolumeServiceConfig::default();
    let (_store, _log, svc) = make_service(&dir, clock.clone(), None, cfg.clone());
    let vol = 1u64;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();

    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let poll_rpc = |session_id: SessionId, job_id: JobId| -> Vec<RecallNotice> {
        match call(
            &svc,
            session_id,
            0,
            VolumeRequest::PollRecalls {
                volume_id: vol,
                job_id,
            },
        )
        .unwrap()
        {
            VolumeResponse::Recalls { notices } => notices,
            other => panic!("expected Recalls, got {other:?}"),
        }
    };

    let file_ino = match call(
        &svc,
        sess_a,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "f.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: false,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let dir_ino = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "d".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };

    // Job A acquires both an Exclusive file lease and a directory lease.
    let file_ep = match call(
        &svc,
        sess_a,
        3,
        VolumeRequest::AcquireLease {
            inode: file_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    let dir_ep = match call(
        &svc,
        sess_a,
        4,
        VolumeRequest::AcquireDirLease {
            dir_inode: dir_ino,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    assert!(poll_rpc(sess_a, job(1)).is_empty());

    // Job B triggers recalls on both the file lease and the directory lease.
    assert_eq!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: file_ino,
                mode: LeaseMode::SharedWrite,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall {
            holder_job_id: job(1),
        }
    );
    assert!(matches!(
        call(&svc, sess_b, 2, VolumeRequest::Readdir { dir: dir_ino }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == dir_ino
    ));

    let expected_file = RecallNotice::FileRecall {
        volume_id: vol,
        inode: file_ino,
        epoch: file_ep,
        reason: RecallReason::WriteConflict,
    };
    let expected_dir = RecallNotice::DirRecall {
        volume_id: vol,
        dir_inode: dir_ino,
        epoch: dir_ep,
        reason: RecallReason::DirLookup,
    };
    let expected_both = vec![expected_file.clone(), expected_dir.clone()];

    // Calling PollRecalls (and poll_recalls) multiple times before releasing returns the exact
    // same deterministic list each time (simulating a lost first reply).
    assert_eq!(poll_rpc(sess_a, job(1)), expected_both);
    assert_eq!(poll_rpc(sess_a, job(1)), expected_both);
    assert_eq!(svc.poll_recalls(vol, job(1)), expected_both);
    assert_eq!(svc.poll_recalls(vol, job(1)), expected_both);

    // Releasing the file lease clears only the file recall; the dir recall stays idempotent.
    call(
        &svc,
        sess_a,
        5,
        VolumeRequest::ReleaseLease {
            inode: file_ino,
            epoch: file_ep,
        },
    )
    .unwrap();
    assert_eq!(poll_rpc(sess_a, job(1)), vec![expected_dir.clone()]);
    assert_eq!(poll_rpc(sess_a, job(1)), vec![expected_dir]);

    // Releasing the directory lease clears the remaining recall.
    call(
        &svc,
        sess_a,
        6,
        VolumeRequest::ReleaseDirLease {
            dir_inode: dir_ino,
            epoch: dir_ep,
        },
    )
    .unwrap();
    assert!(poll_rpc(sess_a, job(1)).is_empty());

    // Downgrading a recalled Exclusive file lease to SharedWrite clears its recall.
    let file_ep2 = match call(
        &svc,
        sess_a,
        7,
        VolumeRequest::AcquireLease {
            inode: file_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    assert_eq!(
        call(
            &svc,
            sess_b,
            3,
            VolumeRequest::AcquireLease {
                inode: file_ino,
                mode: LeaseMode::SharedWrite,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall {
            holder_job_id: job(1),
        }
    );
    assert_eq!(poll_rpc(sess_a, job(1)).len(), 1);
    let _downgraded_ep = match call(
        &svc,
        sess_a,
        8,
        VolumeRequest::AcquireLease {
            inode: file_ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => {
            assert_ne!(epoch, file_ep2);
            epoch
        }
        other => panic!("expected downgraded LeaseGranted, got {other:?}"),
    };
    assert!(poll_rpc(sess_a, job(1)).is_empty());

    // Revocation on timeout clears pending file and directory recalls.
    let dir_ep2 = match call(
        &svc,
        sess_a,
        9,
        VolumeRequest::AcquireDirLease {
            dir_inode: dir_ino,
            reserved_ino_count: 4,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    assert!(matches!(
        call(&svc, sess_b, 4, VolumeRequest::Readdir { dir: dir_ino }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == dir_ino
    ));
    let expected_dir2 = vec![RecallNotice::DirRecall {
        volume_id: vol,
        dir_inode: dir_ino,
        epoch: dir_ep2,
        reason: RecallReason::DirLookup,
    }];
    assert_eq!(poll_rpc(sess_a, job(1)), expected_dir2);
    assert_eq!(poll_rpc(sess_a, job(1)), expected_dir2);

    clock.advance_ms(cfg.recall_silence_ms + 1);
    assert!(poll_rpc(sess_a, job(1)).is_empty());
}
