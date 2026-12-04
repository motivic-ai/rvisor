use crate::harness::*;

#[test]
fn ring_volume_transport_end_to_end_over_real_ring_pair() {
    let srv = MockVolumeServer::new(8);
    let blobs = MockBlobStore::new();

    let ring_cfg = RingPairConfig::symmetric(RingConfig::new(256 * 1024, 64 * 1024).unwrap());
    let (client_ep, peer_ep) = RingPair::create(ring_cfg).unwrap();

    let transport = Arc::new(RingVolumeTransport::with_timeout(
        client_ep,
        Some(Duration::from_secs(5)),
    ));

    // Spawn a real relay thread running `RingVolumePeer` over the paired shared-memory ring.
    let srv_relay = Arc::clone(&srv);
    let (push_recall_tx, push_recall_rx) = std::sync::mpsc::channel::<RecallNotice>();
    let relay_thread = thread::spawn(move || {
        let mut peer = RingVolumePeer::new(peer_ep);
        loop {
            while let Ok(notice) = push_recall_rx.try_recv() {
                if peer
                    .push_recall(notice, Some(Duration::from_secs(2)))
                    .is_err()
                {
                    return;
                }
            }
            match peer.serve_one(Some(Duration::from_millis(50)), |env| {
                srv_relay.handle_envelope(env)
            }) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(VolumeClientError::Timeout) => continue,
                Err(_) => break,
            }
        }
    });

    // 1. Version negotiation handshake over RingPair.
    let negotiated = transport.handshake().unwrap();
    assert_eq!(negotiated, rvisor_warden_volume::VOLUME_PROTO_VERSION);
    assert_eq!(transport.protocol_version(), negotiated);

    // 2. Mount SharedVolumeMount directly over RingVolumeTransport!
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(8, JobId::new(0, 77), PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // 3. Exercise multi-threaded concurrent RPC correlation_id demuxing over the single RingPair!
    let mut handles = Vec::new();
    for t in 0..4usize {
        let m = Arc::clone(&mount);
        handles.push(thread::spawn(move || {
            for j in 0..8usize {
                let name = format!("ring_t{t}_f{j}.txt");
                let attr = m.create(ROOT_INODE, &name, 0o644, 0, 0).unwrap();
                let h = m.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
                let msg = format!("hello-from-ring-t{t}-f{j}");
                m.write(h, 0, msg.as_bytes()).unwrap();
                m.close(h).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // 4. Open one file exclusively, push an unsolicited RecallNotice out-of-band on the ring,
    //    and handle it cleanly via `poll_and_handle_recalls(false)`!
    let f = mount.lookup(ROOT_INODE, "ring_t0_f0.txt").unwrap();
    let hf = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ep) = mount.file_lease(f.inode).unwrap();
    mount.write(hf, 0, b"updated-over-ring").unwrap();

    push_recall_tx
        .send(RecallNotice::FileRecall {
            volume_id: 8,
            inode: f.inode,
            epoch: ep,
            reason: RecallReason::WriteConflict,
        })
        .unwrap();

    // Wait briefly for relay thread to push the recall frame into the response ring.
    let mut handled = Vec::new();
    for _ in 0..50 {
        let out = mount.poll_and_handle_recalls(false).unwrap();
        if !out.is_empty() {
            handled = out;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(handled.len(), 1);
    assert!(matches!(
        handled[0],
        RecallOutcome::File(FileRecallOutcome::Released { .. })
    ));
    assert!(mount.file_lease(f.inode).is_none());
    mount.close(hf).unwrap();

    // Verify a second mount sees the exact bytes published over the ring!
    let mount_verify = SharedVolumeMount::mount(
        MountConfig::new(8, JobId::new(0, 78), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let hv = mount_verify.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    // Overwriting 17 bytes of the 21-byte "hello-from-ring-t0-f0" preserves trailing "0-f0".
    assert_eq!(
        mount_verify.read(hv, 0, 64).unwrap(),
        b"updated-over-ring0-f0"
    );
    mount_verify.close(hv).unwrap();

    // Clean shutdown of ring and relay thread.
    transport.close();
    drop(push_recall_tx);
    relay_thread.join().unwrap();
}

#[test]
fn session_reconnect_relay_restart_move_epoch_and_exactly_once_seq_replay() {
    let srv = MockVolumeServer::new(9);
    let blobs = MockBlobStore::new();

    // Part A: Automatic reconnect on relay crash BEFORE apply, lease re-presentation, and
    // same-session `(session_id, seq)` deduplication.
    let mount = SharedVolumeMount::mount(
        MountConfig::new(9, JobId::new(0, 42), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Hold a file lease so we verify held leases are re-presented across reconnect!
    let seed = mount.create(ROOT_INODE, "leased.txt", 0o644, 0, 0).unwrap();
    let h_leased = mount.open(seed.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, leased_epoch) = mount.file_lease(seed.inode).unwrap();
    let old_sid = mount.session_info().session_id;

    // Simulate leader failover + relay crash AFTER the server applied `Create("once.txt")`.
    // Reopening with the same client_instance and placement_epoch preserves `applied_seqs`,
    // so replaying `Create("once.txt")` with the original seq returns the original `Attr`
    // without `AlreadyExists`.
    srv.bump_leader_term();
    srv.set_disconnect_after_apply(1);
    let created = mount.create(ROOT_INODE, "once.txt", 0o644, 0, 0).unwrap();
    assert_eq!(created.parent, ROOT_INODE);

    // Session must have opened a fresh session_id at the new leader term, re-presented the
    // held file lease, AND replayed `Create("once.txt")` with the EXACT SAME `seq`!
    let new_info = mount.session_info();
    assert_ne!(new_info.session_id, old_sid);
    assert_eq!(new_info.leader_term, LeaderTerm(2));
    assert_eq!(
        mount.file_lease(seed.inode),
        Some((LeaseMode::Exclusive, leased_epoch))
    );

    // Same-session sequence deduplication: replaying the same `(session_id, seq)` on the same
    // session returns the cached `Attr` without `AlreadyExists`, and same-instance same-epoch
    // reopen preserves the table as well.
    let dedupe_seq = new_info.next_seq + 100;
    let first_resp = srv
        .send_request(VolumeRequestEnvelope {
            session_id: new_info.session_id,
            seq: dedupe_seq,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "dedupe.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap();
    let replay_resp = srv
        .send_request(VolumeRequestEnvelope {
            session_id: new_info.session_id,
            seq: dedupe_seq,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "dedupe.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap();
    assert_eq!(first_resp, replay_resp);

    let log = srv.rpc_log();
    let create_seqs: Vec<u64> = log
        .iter()
        .filter_map(|r| match &r.request {
            VolumeRequest::Create { name, .. } if name == "once.txt" => Some(r.seq),
            _ => None,
        })
        .collect();
    assert_eq!(
        create_seqs.len(),
        2,
        "expected initial call + 1 retry for once.txt"
    );
    assert_eq!(
        create_seqs[0], create_seqs[1],
        "retry MUST reuse exact original seq for exactly-once application"
    );

    // Verify OpenSession during reconnect re-presented `leased.txt`'s Exclusive lease.
    let saw_represented_lease = log.iter().any(|r| match &r.request {
        VolumeRequest::OpenSession { held_leases, .. } => held_leases.contains(&HeldLease::File {
            inode: seed.inode,
            mode: LeaseMode::Exclusive,
            epoch: leased_epoch,
        }),
        _ => false,
    });
    assert!(saw_represented_lease);

    // Part B: Explicit `reconnect(new_epoch)` after live move with unacknowledged call replay.
    let mount_manual = SharedVolumeMount::mount(
        MountConfig::new(9, JobId::new(0, 43), PlacementEpoch(2)).with_max_reconnect_retries(0),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Inject disconnect before apply -> call fails and remains in `pending_unacked`.
    srv.set_disconnect_before_apply(1);
    let err = mount_manual
        .create(ROOT_INODE, "replayed_on_move.txt", 0o644, 0, 0)
        .unwrap_err();
    assert!(err.is_transient_disconnect());
    let pending = mount_manual.session().pending_unacked_seqs();
    assert_eq!(pending.len(), 1);
    let expected_replay_seq = pending[0];

    // Stale placement epoch (< 2) is rejected.
    assert!(matches!(
        mount_manual.reconnect(PlacementEpoch(1)),
        Err(VolumeClientError::StalePlacementEpoch { .. })
    ));

    // Live move bumps placement epoch to 5 -> opens fresh session and replays unacked call with same seq!
    let outcome = mount_manual.reconnect(PlacementEpoch(5)).unwrap();
    assert_eq!(outcome.placement_epoch, PlacementEpoch(5));
    assert_eq!(outcome.replayed.len(), 1);
    assert_eq!(outcome.replayed[0].0, expected_replay_seq);
    assert!(outcome.replayed[0].1.is_ok());
    assert!(mount_manual.session().pending_unacked_seqs().is_empty());
    assert!(
        mount_manual
            .lookup(ROOT_INODE, "replayed_on_move.txt")
            .is_ok()
    );

    mount.close(h_leased).unwrap();
}

#[test]
fn snapshot_resume_vs_clone_state_restore_a_f9_4() {
    let srv = MockVolumeServer::new(10);
    let blobs = MockBlobStore::new();

    let parent = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 100), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create two files seeded at version 1 on the service.
    let f_changed = parent
        .create(ROOT_INODE, "changed.bin", 0o644, 0, 0)
        .unwrap();
    let f_stable = parent
        .create(ROOT_INODE, "stable.bin", 0o644, 0, 0)
        .unwrap();
    for ino in [f_changed.inode, f_stable.inode] {
        let h = parent.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        parent.write(h, 0, b"base-v1-content").unwrap();
        parent.close(h).unwrap();
    }

    // Parent acquires Exclusive leases on both files, writes unpublished dirty bytes, acquires
    // a local lock, and holds an active dir lease with a pending file create.
    let h_chg = parent
        .open(f_changed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let h_stb = parent
        .open(f_stable.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, chg_epoch) = parent.file_lease(f_changed.inode).unwrap();
    parent
        .write(h_chg, 0, b"unpublished-delta-changed")
        .unwrap();
    parent.write(h_stb, 0, b"unpublished-delta-stable").unwrap();
    assert_eq!(
        parent
            .lock(f_changed.inode, 7, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    let dir_ep = parent.acquire_dir_lease(ROOT_INODE).unwrap();
    parent
        .create(ROOT_INODE, "pending_dir_file.txt", 0o644, 0, 0)
        .unwrap();

    parent
        .symlink(
            ROOT_INODE,
            "pending-link",
            b"pending_dir_file.txt",
            0o777,
            0,
            0,
        )
        .unwrap();

    // Export mount state & verify deterministic binary manifest round-trip.
    let orig_instance = parent.session_info().client_instance;
    assert_ne!(orig_instance, 0);
    let snap = parent.export_mount_state();
    assert_eq!(snap.version, 2);
    let encoded = snap.encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snap);

    let mut legacy = encoded;
    legacy[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        VolumeMountSnapshot::decode(&legacy),
        Err(rvisor_protocol::WireError::UnsupportedVersion(1))
    ));

    // 1. RESUME: keeps job_id, next_seq, held leases, local locks, dir lease, and dirty data at epoch 2,
    //    and opens a fresh client_instance!
    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &decoded,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    assert_eq!(resumed.session_info().job_id, JobId::new(0, 100));
    assert_eq!(resumed.session_info().placement_epoch, PlacementEpoch(2));
    let resumed_instance = resumed.session_info().client_instance;
    assert_ne!(resumed_instance, 0);
    assert_ne!(
        resumed_instance, orig_instance,
        "restore_resume must allocate a fresh client_instance"
    );
    assert_eq!(resumed.session_info().next_seq, snap.next_seq);
    assert_eq!(
        resumed.file_lease(f_changed.inode),
        Some((LeaseMode::Exclusive, chg_epoch))
    );
    assert_eq!(resumed.dir_lease(ROOT_INODE), Some(dir_ep));
    assert_eq!(resumed.local_locks(f_changed.inode).len(), 1);
    assert_eq!(
        resumed.read(h_chg, 0, 64).unwrap(),
        b"unpublished-delta-changed"
    );

    assert_eq!(
        resumed
            .lookup(ROOT_INODE, "pending-link")
            .unwrap()
            .symlink_target
            .as_deref(),
        Some(b"pending_dir_file.txt".as_slice())
    );
    let pending = resumed.lookup(ROOT_INODE, "pending-link").unwrap();
    assert_eq!(resumed.getattr(pending.inode).unwrap(), pending);
    // Resumed parent unlocks & closes `f_changed` (publishing version 2 on the service!),
    // releases `f_stable` without publishing (leaving `f_stable` at version 1 on the service!).
    resumed.unlock(f_changed.inode, 7, 0, 4096).unwrap();
    resumed.close(h_chg).unwrap();
    let (_, stb_epoch) = resumed.file_lease(f_stable.inode).unwrap();
    // Simulate parent releasing f_stable without publishing dirty data so f_stable stays at v1.
    srv.force_revoke_file_lease(f_stable.inode, JobId::new(0, 100));
    let _ = stb_epoch;
    resumed.handle_dir_recall(ROOT_INODE, dir_ep).unwrap();

    // 2. CLONE: strips ALL leases & locks, preserves base_extent_version with strict check!
    let clone = SharedVolumeMount::restore_clone(
        &decoded,
        JobId::new(0, 200),
        PlacementEpoch(1),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert_eq!(clone.session_info().job_id, JobId::new(0, 200));
    let clone_instance = clone.session_info().client_instance;
    assert_ne!(clone_instance, 0);
    assert_ne!(
        clone_instance, orig_instance,
        "restore_clone must allocate a fresh client_instance distinct from the original"
    );
    assert_ne!(
        clone_instance, resumed_instance,
        "restore_clone must allocate a fresh client_instance distinct from the resumed mount"
    );
    assert_eq!(clone.session_info().next_seq, 1);
    assert_eq!(
        clone
            .lookup(ROOT_INODE, "pending-link")
            .unwrap()
            .symlink_target
            .as_deref(),
        Some(b"pending_dir_file.txt".as_slice())
    );

    assert!(clone.file_lease(f_changed.inode).is_none());
    assert!(clone.file_lease(f_stable.inode).is_none());
    assert!(clone.dir_lease(ROOT_INODE).is_none());
    assert!(clone.local_locks(f_changed.inode).is_empty());
    assert_eq!(
        clone.mmap_shared_writable(f_changed.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );

    // Clone still sees its inherited dirty data locally.
    assert_eq!(
        clone.read(h_chg, 0, 64).unwrap(),
        b"unpublished-delta-changed"
    );

    // Clone tries to publish `f_changed` (whose underlying extent advanced to version 2!):
    // MUST acquire a fresh lease and FAIL CLEANLY with ExtentVersionConflict (never clobbers!).
    let err = clone.publish_dirty(f_changed.inode).unwrap_err();
    assert_eq!(
        err,
        VolumeClientError::ExtentVersionConflict {
            inode: f_changed.inode,
            file_offset: 0,
            expected: 1,
            actual: 2,
        }
    );

    // Clone publishes `f_stable` (whose underlying extent is STILL at version 1!): SUCCEEDS!
    let published = clone.publish_dirty(f_stable.inode).unwrap();
    assert_eq!(published, b"unpublished-delta-stable".len() as u64);
    assert_eq!(clone.dirty_bytes(f_stable.inode), 0);

    // Verify `f_changed` on the service still holds the parent's v2 data untouched, while
    // `f_stable` now holds the clone's published bytes!
    let reader = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 300), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let r_chg = reader.open(f_changed.inode, OpenFlags::READ_ONLY).unwrap();
    let r_stb = reader.open(f_stable.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        reader.read(r_chg, 0, 64).unwrap(),
        b"unpublished-delta-changed"
    );
    assert_eq!(
        reader.read(r_stb, 0, 64).unwrap(),
        b"unpublished-delta-stable"
    );
    reader.close(r_chg).unwrap();
    reader.close(r_stb).unwrap();
}

#[test]
fn wire_protocol_roundtrip_and_malformed_frame_rejection() {
    use rvisor_protocol::WireError;
    use rvisor_warden_volume::{
        BlobSlice, ExternalExtentRef, ExternalPin, MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION,
        VolumeFrameHeader, VolumeMessage, WireVolumeError, negotiate_volume_version,
    };

    assert_eq!(MIN_VOLUME_PROTO_VERSION, 6);
    assert_eq!(VOLUME_PROTO_VERSION, 6);
    assert_eq!(
        negotiate_volume_version(MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION),
        Some(VOLUME_PROTO_VERSION)
    );
    assert_eq!(negotiate_volume_version(1, 1), None);
    assert_eq!(negotiate_volume_version(2, 2), None);
    assert_eq!(negotiate_volume_version(3, 3), None);
    assert_eq!(negotiate_volume_version(4, 4), None);
    assert_eq!(negotiate_volume_version(5, 5), None);
    assert_eq!(negotiate_volume_version(7, 2), None);
    assert_eq!(negotiate_volume_version(99, 100), None);

    let blob_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0x42u8; 32],
    );

    let messages = vec![
        VolumeMessage::Hello {
            min_version: MIN_VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        },
        VolumeMessage::HelloAck {
            negotiated_version: VOLUME_PROTO_VERSION,
        },
        VolumeMessage::Recall(RecallNotice::FileRecall {
            volume_id: 7,
            inode: 42,
            epoch: 9,
            reason: RecallReason::WriteConflict,
        }),
        VolumeMessage::Recall(RecallNotice::DirRecall {
            volume_id: 7,
            dir_inode: 1,
            epoch: 3,
            reason: RecallReason::DirLookup,
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::OpenSession {
                volume_id: 7,
                tenant_id: 42,
                job_id: JobId::new(1, 9),
                placement_epoch: PlacementEpoch(3),
                client_instance: 0x0123_4567_89AB_CDEF,
                held_leases: vec![HeldLease::File {
                    inode: 42,
                    mode: LeaseMode::Exclusive,
                    epoch: 9,
                }],
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 22,
            request: VolumeRequest::Publish {
                inode: 42,
                lease_epoch: 9,
                deltas: vec![
                    ExtentDelta {
                        file_offset: 0,
                        len: 4096,
                        backing: ExtentBacking::Blob(BlobSlice {
                            blob_id,
                            offset: 0,
                            len: 4096,
                        }),
                    },
                    ExtentDelta {
                        file_offset: 4096,
                        len: 1024,
                        backing: ExtentBacking::External(ExternalExtentRef {
                            grant_id: 5,
                            bucket: "my-bucket".into(),
                            key: "prefix/obj".into(),
                            pin: ExternalPin::ETag("\"abc\"".into()),
                            offset: 0,
                            len: 1024,
                        }),
                    },
                ],
                mtime_unix_ms: 123_456,
                expected_base_versions: Some(vec![(0, 1), (4096, 0)]),
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 23,
            request: VolumeRequest::HandoverLocks {
                inode: 42,
                lease_epoch: 9,
                locks: vec![ByteRangeLock {
                    owner: 100,
                    kind: LockKind::Exclusive,
                    start: 0,
                    len: 0,
                }],
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 24,
            request: VolumeRequest::PublishDirBatch {
                dir_inode: 1,
                epoch: 3,
                ops: vec![
                    DirBatchOp::Mkdir {
                        parent: 1,
                        inode: 100,
                        name: "sub".into(),
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_unix_ms: 10,
                    },
                    DirBatchOp::CreateFile {
                        parent: 100,
                        inode: 101,
                        name: "a.txt".into(),
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        extents: vec![],
                        size: 0,
                        mtime_unix_ms: 10,
                    },
                    DirBatchOp::Unlink {
                        parent: 1,
                        name: "old".into(),
                        is_dir: false,
                    },
                    DirBatchOp::Setattr {
                        inode: 101,
                        mode: Some(0o600),
                        uid: None,
                        gid: None,
                        mtime_unix_ms: Some(20),
                    },
                ],
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 25,
            request: VolumeRequest::ReportRecallProgress {
                inode: 42,
                epoch: 9,
                bytes_remaining: 65536,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 26,
            request: VolumeRequest::AnnouncePause {
                job_id: JobId::new(1, 99),
                until_unix_ms: 999_999,
            },
        }),
        VolumeMessage::Response(Ok(VolumeResponse::SessionOpened {
            session_id: 77,
            leader_term: LeaderTerm(3),
            revoked_leases: vec![HeldLease::File {
                inode: 42,
                mode: LeaseMode::Exclusive,
                epoch: 9,
            }],
        })),
        VolumeMessage::Response(Ok(VolumeResponse::Unlinked { deleted_inode: 42 })),
        VolumeMessage::Response(Ok(VolumeResponse::Renamed {
            attr: InodeAttr {
                inode: 10,
                parent: ROOT_INODE,
                kind: FileKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 16,
                nlink: 1,
                mtime_unix_ms: 1000,
                atime_unix_ms: 1000,
                symlink_target: None,
            },
            replaced_inode: Some(20),
        })),
        VolumeMessage::Response(Err(WireVolumeError {
            code: rvisor_warden_volume::wire_code::STALE_LEASE_EPOCH,
            message: "stale epoch".into(),
        })),
    ];

    for (idx, msg) in messages.into_iter().enumerate() {
        let corr = (idx as u64) + 1;
        let frame = msg.encode_frame(corr).unwrap();
        let (hdr, decoded) = VolumeMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(hdr.version, VOLUME_PROTO_VERSION);
        assert_eq!(decoded, msg);
    }

    // Malformed frame checks.
    assert!(matches!(
        VolumeMessage::decode_frame(&[0u8; 4]),
        Err(WireError::BufferTooShort { .. })
    ));
    let mut bad_magic = [0u8; VolumeFrameHeader::WIRE_LEN];
    bad_magic[0..4].copy_from_slice(b"NOPE");
    assert!(matches!(
        VolumeMessage::decode_frame(&bad_magic),
        Err(WireError::InvalidMagic(_))
    ));
    let mut bad_ver = VolumeFrameHeader {
        version: 99,
        msg_type: 1,
        payload_len: 0,
        correlation_id: 1,
    }
    .encode();
    assert!(matches!(
        VolumeMessage::decode_frame(&bad_ver),
        Err(WireError::UnsupportedVersion(99))
    ));
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        VolumeMessage::decode_frame(&bad_ver),
        Err(WireError::UnsupportedVersion(2))
    ));
    bad_ver[4..6].copy_from_slice(&VOLUME_PROTO_VERSION.to_le_bytes());
    let mut with_trailing = VolumeMessage::Hello {
        min_version: 1,
        max_version: 1,
    }
    .encode_frame(1)
    .unwrap();
    with_trailing.push(0xFF);
    assert!(matches!(
        VolumeMessage::decode_frame(&with_trailing),
        Err(WireError::TrailingBytes(1))
    ));
}

#[test]
fn ring_volume_transport_hot_swap_after_relay_restart() {
    let srv = MockVolumeServer::new(12);
    let blobs = MockBlobStore::new();

    let ring_cfg = RingPairConfig::symmetric(RingConfig::new(256 * 1024, 64 * 1024).unwrap());
    let (client_ep_1, peer_ep_1) = RingPair::create(ring_cfg).unwrap();
    let transport = Arc::new(RingVolumeTransport::with_timeout(
        client_ep_1,
        Some(Duration::from_secs(5)),
    ));

    let srv1 = Arc::clone(&srv);
    let relay1 = thread::spawn(move || {
        let mut peer = RingVolumePeer::new(peer_ep_1);
        while let Ok(true) = peer.serve_one(Some(Duration::from_secs(2)), |env| {
            srv1.handle_envelope(env)
        }) {}
    });

    assert_eq!(
        transport.handshake().unwrap(),
        rvisor_warden_volume::VOLUME_PROTO_VERSION
    );
    let mount = SharedVolumeMount::mount(
        MountConfig::new(12, JobId::new(0, 500), PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let attr = mount
        .create(ROOT_INODE, "survives_relay.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount.write(h, 0, b"before-relay-restart").unwrap();

    // Simulate relay crash: close old ring pair and spin up a fresh relay on RingPair #2!
    transport.close();
    relay1.join().unwrap();

    let (client_ep_2, peer_ep_2) = RingPair::create(ring_cfg).unwrap();
    let srv2 = Arc::clone(&srv);
    let relay2 = thread::spawn(move || {
        let mut peer = RingVolumePeer::new(peer_ep_2);
        while let Ok(true) = peer.serve_one(Some(Duration::from_secs(2)), |env| {
            srv2.handle_envelope(env)
        }) {}
    });

    transport.replace_endpoint(client_ep_2);
    assert_eq!(
        transport.handshake().unwrap(),
        rvisor_warden_volume::VOLUME_PROTO_VERSION
    );
    let rec = mount.reconnect(PlacementEpoch(2)).unwrap();
    assert!(rec.revoked_leases.is_empty());

    // Continue writing & close cleanly over the new relay!
    mount.write(h, 20, b"+after-relay-restart").unwrap();
    mount.close(h).unwrap();

    let h_r = mount.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount.read(h_r, 0, 64).unwrap(),
        b"before-relay-restart+after-relay-restart"
    );
    mount.close(h_r).unwrap();

    transport.close();
    relay2.join().unwrap();
}

#[test]
fn write_open_auto_falls_back_to_shared_write_and_resume_reconciles_revoked_leases() {
    let srv = MockVolumeServer::new(14);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(14, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(14, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a
        .create(ROOT_INODE, "contended.dat", 0o644, 0, 0)
        .unwrap();

    // Mount A opens with SharedWrite; Mount B opens with READ_WRITE (auto: tries Exclusive,
    // gets LeasePendingRecall, automatically falls back to SharedWrite!).
    let ha = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    let hb = mount_b.open(attr.inode, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(
        mount_b.file_lease(attr.inode).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );
    mount_a.close(ha).unwrap();
    mount_b.close(hb).unwrap();

    // Test restore_resume when a held lease was revoked while the sandbox was paused/stopped!
    let ha2 = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(ha2, 0, b"dirty-before-stop").unwrap();
    let snap = mount_a.export_mount_state();

    // Server revokes Mount A's lease while stopped.
    srv.force_revoke_file_lease(attr.inode, JobId::new(0, 1));

    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &snap,
        PlacementEpoch(3),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert_eq!(revoked.len(), 1);
    assert!(resumed.is_lease_revoked(attr.inode));
    assert!(resumed.file_lease(attr.inode).is_none());
    // Dirty bytes were safely preserved rather than silently dropped!
    assert_eq!(
        resumed.dirty_bytes(attr.inode),
        b"dirty-before-stop".len() as u64
    );
    assert_eq!(resumed.read(ha2, 0, 32).unwrap(), b"dirty-before-stop");
}

#[test]
fn rebase_subpage_handles_server_truncate_full_page_fast_path_retry_cap_and_resume_safety() {
    let srv = MockVolumeServer::new(103);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(103, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(103, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // (a) Server truncates file from 1024 -> 0 between B's write to [256..512) and publish.
    // Rebase must NOT resurrect pre-truncate bytes [0..256) or [512..1024).
    let f_trunc = mount_a
        .create(ROOT_INODE, "trunc.bin", 0o644, 0, 0)
        .unwrap();
    let h_init = mount_a
        .open(f_trunc.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_init, 0, &vec![b'Z'; 1024]).unwrap();
    mount_a.close(h_init).unwrap();

    let h_b = mount_b
        .open(f_trunc.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_b.write(h_b, 256, &vec![b'B'; 256]).unwrap();

    // Mount A truncates file on the server to 0 (extent dropped -> version 0).
    mount_a.truncate(f_trunc.inode, 0).unwrap();

    // Mount B publishes: rebases onto empty server extent (v0), leaving [0..256)=0, [256..512)=B, size=512.
    mount_b.close(h_b).unwrap();
    let h_r = mount_a.open(f_trunc.inode, OpenFlags::READ_ONLY).unwrap();
    let after_trunc = mount_a.read(h_r, 0, 1024).unwrap();
    mount_a.close(h_r).unwrap();
    assert_eq!(after_trunc.len(), 512);
    assert_eq!(&after_trunc[0..256], &vec![0u8; 256][..]);
    assert_eq!(&after_trunc[256..512], &vec![b'B'; 256][..]);

    // (b) Full-page overwrite fast path: when B overwrites all 4096 bytes of page 0,
    // rebasing onto A's newer version performs ZERO BlobReader::read_extent calls!
    let f_full = mount_a.create(ROOT_INODE, "full.bin", 0o644, 0, 0).unwrap();
    let h_init = mount_a
        .open(f_full.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_init, 0, &vec![b'0'; 4096]).unwrap();
    mount_a.close(h_init).unwrap();

    let h_a = mount_a.open(f_full.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_b = mount_b.open(f_full.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_a.write(h_a, 0, &vec![b'A'; 4096]).unwrap();
    mount_b.write(h_b, 0, &vec![b'F'; 4096]).unwrap();
    mount_a.close(h_a).unwrap(); // v1 -> v2

    let reads_before = blobs.read_count();
    mount_b.close(h_b).unwrap(); // conflicts (v1 vs v2), rebases full-page with 0 blob reads -> v3!
    assert_eq!(
        blobs.read_count(),
        reads_before,
        "full-page overwrite rebase must not issue any BlobReader::read_extent calls"
    );
    let h_r = mount_a.open(f_full.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_a.read(h_r, 0, 4096).unwrap(), vec![b'F'; 4096]);
    mount_a.close(h_r).unwrap();

    // (c) Retry budget exhaustion (`max_conflict_rebase_retries = 0`) returns ExtentVersionConflict.
    let mount_cap = SharedVolumeMount::mount(
        MountConfig::new(103, JobId::new(0, 3), PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::RebaseSubPage)
            .with_max_conflict_rebase_retries(0),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let h_a = mount_a.open(f_full.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_c = mount_cap
        .open(f_full.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_a.write(h_a, 0, b"aaaa").unwrap();
    mount_cap.write(h_c, 64, b"cccc").unwrap();
    mount_a.close(h_a).unwrap();
    let err = mount_cap.publish_dirty(f_full.inode).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::ExtentVersionConflict { .. }),
        "expected ExtentVersionConflict when retry cap is 0, got {err:?}"
    );
    let _ = mount_cap.close(h_c);

    // (d) Resumed SharedWrite dirty page (RVVS v1, subpage_ranges_exact == false) MUST fail
    // closed on conflict rather than overwriting the whole 4 KiB page!
    let f_res = mount_a
        .create(ROOT_INODE, "resumed.bin", 0o644, 0, 0)
        .unwrap();
    let h_init = mount_a
        .open(f_res.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_init, 0, &vec![b'0'; 512]).unwrap();
    mount_a.close(h_init).unwrap();

    let h_a = mount_a.open(f_res.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_b = mount_b.open(f_res.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.write(h_b, 256, &vec![b'B'; 256]).unwrap();
    let snap = mount_b.export_mount_state();

    // A advances file version 1 -> 2 while B checkpoints/resumes.
    mount_a.write(h_a, 0, &vec![b'A'; 256]).unwrap();
    mount_a.close(h_a).unwrap();

    let (resumed_b, revoked) = SharedVolumeMount::restore_resume(
        &snap,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    let err = resumed_b.publish_dirty(f_res.inode).unwrap_err();
    assert!(
        matches!(
            err,
            VolumeClientError::ExtentVersionConflict {
                file_offset: 0,
                expected: 1,
                actual: 2,
                ..
            }
        ),
        "resumed RVVS v1 dirty page without exact sub-page ranges must fail closed, got {err:?}"
    );
    // Verify A's bytes remain intact on the server.
    let h_r = mount_a.open(f_res.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        &mount_a.read(h_r, 0, 256).unwrap()[..],
        &vec![b'A'; 256][..]
    );
    mount_a.close(h_r).unwrap();
}

#[test]
fn flush_dir_batch_sets_snapshot_barrier_for_concurrent_writes_before_rebase() {
    struct HookedTransport {
        inner: Arc<MockVolumeServer>,
        on_publish_dir_batch: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl VolumeTransport for HookedTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            if matches!(envelope.request, VolumeRequest::PublishDirBatch { .. })
                && let Some(hook) = self.on_publish_dir_batch.lock().unwrap().take()
            {
                hook();
            }
            self.inner.send_request(envelope)
        }
    }

    let srv = MockVolumeServer::new(104);
    let blobs = MockBlobStore::new();
    let hooked = Arc::new(HookedTransport {
        inner: Arc::clone(&srv),
        on_publish_dir_batch: Mutex::new(None),
    });

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(104, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&hooked),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(104, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create a file under a directory lease and write [0..128) locally (`gen = 1`).
    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount_a
        .create(ROOT_INODE, "batched.bin", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_a.write(h_a, 0, &[b'1'; 128]).unwrap();

    // Inject a concurrent local write to [128..256) (`gen = 2`) while `PublishDirBatch` is in flight!
    let mount_a_hook = Arc::clone(&mount_a);
    *hooked.on_publish_dir_batch.lock().unwrap() = Some(Box::new(move || {
        mount_a_hook.write(h_a, 128, &[b'2'; 128]).unwrap();
    }));

    // Flush the dir batch: commits [0..128) at v1 while [128..256) stays dirty with `base_version=1`.
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();
    assert_eq!(mount_a.dirty_bytes(f.inode), 256);

    // Mount B now opens the published file and updates [0..128) to 'B' (v1 -> v2).
    let h_b = mount_b.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.write(h_b, 0, &[b'B'; 128]).unwrap();
    mount_b.close(h_b).unwrap();

    // Mount A now publishes its remaining dirty write [128..256):
    // RebaseSubPage MUST re-apply ONLY [128..256) and preserve Mount B's [0..128) = 'B'!
    mount_a.close(h_a).unwrap();

    let h_r = mount_b.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    let final_bytes = mount_b.read(h_r, 0, 256).unwrap();
    mount_b.close(h_r).unwrap();
    assert_eq!(&final_bytes[0..128], &vec![b'B'; 128][..]);
    assert_eq!(&final_bytes[128..256], &vec![b'2'; 128][..]);
}

#[test]
fn reconnect_replayed_acquire_is_tracked_and_released_on_recall() {
    let srv = MockVolumeServer::new(211);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(211, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(211, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "replayed.txt", 0o644, 0, 0)
        .unwrap();

    // Disconnect before apply on AcquireLease -> fails and stays in session.pending_unacked.
    srv.set_disconnect_before_apply(1);
    assert!(
        mount_a
            .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    assert!(!srv.has_file_lease(file.inode, job_a));

    // Reconnect replays AcquireLease with nobody waiting for the reply; server grants it!
    let rec = mount_a.reconnect(PlacementEpoch(2)).unwrap();
    assert_eq!(rec.replayed.len(), 1);
    assert!(matches!(
        rec.replayed[0].1,
        Ok(VolumeResponse::LeaseGranted { .. })
    ));
    assert!(srv.has_file_lease(file.inode, job_a));
    assert!(
        !mount_a.session().held_leases().is_empty(),
        "replayed AcquireLease grant must be tracked in session.held_leases"
    );

    // Mount B contends -> service queues FileRecall for Mount A.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));

    // Mount A polls (because session tracks the replayed grant) and Decision 4 releases it!
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, .. })] if *inode == file.inode
    ));
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert!(mount_a.session().held_leases().is_empty());

    // Mount B can now acquire Exclusive immediately, and Mount A stops polling.
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(hb).unwrap();

    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn reconnect_replayed_acquire_does_not_overwrite_newer_tracked_epoch() {
    let srv = MockVolumeServer::new(219);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(219, job, PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount
        .create(ROOT_INODE, "reconnect_guard.txt", 0o644, 0, 0)
        .unwrap();

    // 1. File lease: AcquireLease applies on server (epoch E1) then disconnects before ack,
    //    leaving its seq in session.pending_unacked.
    srv.set_disconnect_after_apply(1);
    assert!(
        mount
            .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let e1 = srv
        .file_lease_epoch(file.inode, job)
        .expect("server applied E1 before disconnect");

    // Server revokes E1; mount acquires strictly newer E2 > E1.
    srv.force_revoke_file_lease(file.inode, job);
    let hw = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e2) = mount.file_lease(file.inode).unwrap();
    assert!(e2 > e1);

    // Reconnect replays the old unacked AcquireLease seq; inject a stale reply carrying E1
    // (simulating an older cached/out-of-order reply). session.held_leases must keep E2.
    transport
        .state
        .lock()
        .unwrap()
        .acquire_file_override_responses
        .push_back(VolumeResponse::LeaseGranted {
            epoch: e1,
            size: 0,
            extents: Vec::new(),
            has_more_extents: false,
        });
    let rec = mount.reconnect(PlacementEpoch(2)).unwrap();
    assert!(rec.replayed.iter().any(|(_, r)| matches!(
        r,
        Ok(VolumeResponse::LeaseGranted { epoch, .. }) if *epoch == e1
    )));
    assert!(
        mount.session().held_leases().contains(&HeldLease::File {
            inode: file.inode,
            mode: LeaseMode::Exclusive,
            epoch: e2,
        }),
        "replayed older AcquireLease(E1) must not overwrite newer tracked epoch E2; held={:?}",
        mount.session().held_leases()
    );
    mount.close(hw).unwrap();

    // 2. Directory lease: same check for D1 < D2.
    srv.set_disconnect_after_apply(1);
    assert!(
        mount
            .acquire_dir_lease(ROOT_INODE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let d1 = srv
        .dir_lease_epoch(ROOT_INODE, job)
        .expect("server applied D1 before disconnect");

    srv.force_revoke_dir_lease(ROOT_INODE);
    let d2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert!(d2 > d1);

    transport
        .state
        .lock()
        .unwrap()
        .acquire_dir_override_responses
        .push_back(VolumeResponse::DirLeaseGranted {
            ownership: Default::default(),
            epoch: d1,
            ino_start: 1000,
            ino_count: 16,
        });
    let rec_dir = mount.reconnect(PlacementEpoch(3)).unwrap();
    assert!(rec_dir.replayed.iter().any(|(_, r)| matches!(
        r,
        Ok(VolumeResponse::DirLeaseGranted { epoch, .. }) if *epoch == d1
    )));
    assert!(
        mount.session().held_leases().contains(&HeldLease::Dir {
            dir_inode: ROOT_INODE,
            epoch: d2,
        }),
        "replayed older AcquireDirLease(D1) must not overwrite newer tracked epoch D2; held={:?}",
        mount.session().held_leases()
    );
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
}

#[test]
fn acquire_retries_exhausted_while_disconnected_keeps_polling_then_reconnect_pending_recall_records_possible_orphan()
 {
    let srv = MockVolumeServer::new(328);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(328, job_a, PlacementEpoch(1)).with_max_reconnect_retries(1),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(328, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // File lease: attempt 0 applies + Disconnected, attempt 1 also Disconnected -> retries exhausted.
    let f1 = mount_a
        .create(ROOT_INODE, "rec_f1.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("attempt 0 lost after apply".into()),
        ));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Disconnected("attempt 1 lost".into()),
        ));
    }
    assert!(
        mount_a
            .open(f1.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let e1 = srv.file_lease_epoch(f1.inode, job_a).unwrap();

    // Request stays in pending_unacked; mount keeps polling via has_held_or_pending_lease().
    assert_eq!(mount_a.session().pending_unacked_seqs().len(), 1);
    assert!(mount_a.session().has_held_or_pending_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before + 1);

    // Explicit reconnect replays it and receives LeasePendingRecall -> possible_orphan recorded.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_override_responses
        .push_back(VolumeResponse::LeasePendingRecall {
            holder_job_id: job_b,
        });
    let rec = mount_a.reconnect(PlacementEpoch(2)).unwrap();
    assert_eq!(rec.replayed.len(), 1);
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "reconnect replay getting LeasePendingRecall must record possible_orphan before dropping pending_unacked"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f1.inode && holder_job_id == job_a
    ));
    let out_f = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_f,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f1.inode,
            epoch: e1,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Directory lease: retries exhausted while disconnected, then reconnect replay gets DirLeasePendingRecall.
    let d1 = mount_a.mkdir(ROOT_INODE, "rec_d1", 0o755, 0, 0).unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_dir_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("attempt 0 dir lost after apply".into()),
        ));
        st.acquire_dir_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Disconnected("attempt 1 dir lost".into()),
        ));
    }
    assert!(
        mount_a
            .acquire_dir_lease(d1.inode)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let de1 = srv.dir_lease_epoch(d1.inode, job_a).unwrap();
    assert_eq!(mount_a.session().pending_unacked_seqs().len(), 1);
    assert!(mount_a.session().has_held_or_pending_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(mount_a.may_hold_any_lease());

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_override_responses
        .push_back(VolumeResponse::DirLeasePendingRecall {
            holder_job_id: job_b,
        });
    let rec_dir = mount_a.reconnect(PlacementEpoch(3)).unwrap();
    assert_eq!(rec_dir.replayed.len(), 1);
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "reconnect replay getting DirLeasePendingRecall must record possible_orphan before dropping pending_unacked"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d1.inode && holder_job_id == job_a
    ));
    let out_d = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_d,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: d1.inode,
            epoch: de1,
            ops_flushed: 0,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    assert!(mount_b.acquire_dir_lease(d1.inode).is_ok());

    // Refusal error on reconnect replay (QuiesceInProgress) also records possible_orphan before
    // dropping pending_unacked.
    let f2 = mount_a
        .create(ROOT_INODE, "rec_f2.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("attempt 0 lost after apply".into()),
        ));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Disconnected("attempt 1 lost".into()),
        ));
    }
    assert!(
        mount_a
            .open(f2.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let e2 = srv.file_lease_epoch(f2.inode, job_a).unwrap();
    assert_eq!(mount_a.session().pending_unacked_seqs().len(), 1);
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(mount_a.may_hold_any_lease());

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Remote {
                code: wire_code::QUIESCE_IN_PROGRESS,
                message: "quiescing".into(),
            },
        ));
    let rec_refused = mount_a.reconnect(PlacementEpoch(4)).unwrap();
    assert_eq!(rec_refused.replayed.len(), 1);
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f2.inode && holder_job_id == job_a
    ));
    let out_f2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_f2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f2.inode,
            epoch: e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
}

#[test]
fn reconnect_racing_reopen_serializes_open_session_and_stores_servers_current_id() {
    let srv = MockVolumeServer::new(341);
    let transport = ReopenGateTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 41);

    let (session, _) = VolumeSession::open(
        341,
        job,
        PlacementEpoch(1),
        Vec::new(),
        Arc::clone(&transport),
    )
    .unwrap();
    let session = Arc::new(session);
    let sid1 = session.info().session_id;

    // Ordering A: `reconnect(PlacementEpoch(2))` holds `reopen_lock` while a failing `call`
    // enters `reopen_if_unchanged(sid1)`. Only ONE OpenSession (from reconnect) must be sent.
    {
        let mut st = transport.state.lock().unwrap();
        st.fail_gate_target = 1;
        st.fail_gate_arrived = 0;
        st.pause_next_open = true;
        st.open_paused_count = 0;
        st.release_open = false;
        st.open_calls = 0;
        st.open_max_concurrent = 0;
    }

    let s_rec = Arc::clone(&session);
    let t_rec = thread::spawn(move || s_rec.reconnect(PlacementEpoch(2)));
    transport.wait_cond(
        Duration::from_secs(5),
        "reconnect OpenSession paused",
        |st| st.open_paused_count == 1,
    );

    // Launch a call that fails on `sid1` while `reconnect` is still inside `OpenSession`.
    let s_call = Arc::clone(&session);
    let t_call = thread::spawn(move || s_call.call(VolumeRequest::Getattr { inode: ROOT_INODE }));
    transport.wait_cond(Duration::from_secs(5), "call failed on sid1", |st| {
        st.fail_gate_arrived == 1
    });
    thread::sleep(Duration::from_millis(50));
    {
        let mut st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "reopen_if_unchanged must wait on reopen_lock while reconnect is opening"
        );
        st.release_open = true;
        transport.cv.notify_all();
    }

    let rec_out = join_with_timeout(t_rec, Duration::from_secs(5), "reconnect A").unwrap();
    let call_out = join_with_timeout(t_call, Duration::from_secs(5), "call A").unwrap();
    assert!(matches!(call_out, VolumeResponse::Getattr { .. }));
    assert_ne!(rec_out.session_id, sid1);
    assert_eq!(session.info().session_id, rec_out.session_id);
    assert_eq!(session.info().placement_epoch, PlacementEpoch(2));
    assert_eq!(srv.active_session_id(job), Some(rec_out.session_id));
    {
        let st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "after reconnect stores the new session id, waiting reopen_if_unchanged must not open again"
        );
        assert_eq!(st.open_max_concurrent, 1);
    }

    // Ordering B: `reopen_if_unchanged` acquires `reopen_lock` first and pauses AFTER the server
    // allocates S3 (evicting S2), while `reconnect(PlacementEpoch(2))` races it.
    // Without `reopen_lock`, reconnect could allocate S4 (evicting S3), store S4, and then
    // `reopen_if_unchanged` would overwrite `st.session_id` with the evicted S3!
    {
        let mut st = transport.state.lock().unwrap();
        st.fail_gate_target = 1;
        st.fail_gate_arrived = 0;
        st.pause_next_open = true;
        st.open_paused_count = 0;
        st.release_open = false;
        st.open_calls = 0;
        st.open_max_concurrent = 0;
    }

    let s_call2 = Arc::clone(&session);
    let t_call2 = thread::spawn(move || s_call2.call(VolumeRequest::Getattr { inode: ROOT_INODE }));
    transport.wait_cond(Duration::from_secs(5), "reopen OpenSession paused", |st| {
        st.open_paused_count == 1
    });

    let s_rec2 = Arc::clone(&session);
    let t_rec2 = thread::spawn(move || s_rec2.reconnect(PlacementEpoch(2)));
    thread::sleep(Duration::from_millis(50));
    {
        let mut st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "reconnect must block on reopen_lock until in-flight reopen finishes storing its session id"
        );
        assert_eq!(st.open_max_concurrent, 1);
        st.release_open = true;
        transport.cv.notify_all();
    }

    let rec_out2 = join_with_timeout(t_rec2, Duration::from_secs(5), "reconnect B").unwrap();
    let call_out2 = join_with_timeout(t_call2, Duration::from_secs(5), "call B").unwrap();
    assert!(matches!(call_out2, VolumeResponse::Getattr { .. }));
    assert_eq!(
        session.info().session_id,
        srv.active_session_id(job).unwrap(),
        "stored session_id must match the service's current active session (never an evicted id)"
    );
    assert_eq!(session.info().session_id, rec_out2.session_id);
    assert_eq!(transport.state.lock().unwrap().open_max_concurrent, 1);

    // Subsequent call must succeed immediately with zero extra OpenSession RPCs.
    let opens_before = transport.state.lock().unwrap().open_calls;
    assert!(matches!(
        session
            .call(VolumeRequest::Getattr { inode: ROOT_INODE })
            .unwrap(),
        VolumeResponse::Getattr { .. }
    ));
    assert_eq!(transport.state.lock().unwrap().open_calls, opens_before);
}

#[test]
fn restore_resume_same_epoch_from_older_snapshot_does_not_replay_cached_reply_of_different_request()
{
    let srv = MockVolumeServer::new(342);
    let blobs = MockBlobStore::new();
    let job = JobId::new(0, 42);

    let orig = SharedVolumeMount::mount(
        MountConfig::new(342, job, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let orig_instance = orig.session_info().client_instance;
    assert_ne!(orig_instance, 0);

    // Take a mount snapshot before the original mount issues another mutating request.
    let snap = orig.export_mount_state();
    let encoded = snap.encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    let shared_seq = decoded.next_seq;

    // Original mount keeps running after the snapshot and creates "file_a.txt" under `shared_seq`.
    let attr_a = orig.create(ROOT_INODE, "file_a.txt", 0o644, 0, 0).unwrap();
    assert_eq!(
        srv.lookup_child(ROOT_INODE, "file_a.txt"),
        Some(attr_a.inode)
    );

    // Restore-resume from the older snapshot at the SAME placement epoch.
    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &decoded,
        PlacementEpoch(1),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    assert_eq!(resumed.session_info().next_seq, shared_seq);

    // Run a different mutating request (`Create` of "file_b.txt") on the restored mount; it
    // carries the exact same sequence number `shared_seq`.
    let attr_b = resumed
        .create(ROOT_INODE, "file_b.txt", 0o644, 0, 0)
        .unwrap();

    // Assert that "file_b.txt" exists on the service with its own inode and the reply is B's, not A's.
    assert_ne!(
        attr_b.inode, attr_a.inode,
        "restored mount's Create(file_b.txt) must not receive cached Create(file_a.txt) reply"
    );
    assert_eq!(
        srv.lookup_child(ROOT_INODE, "file_b.txt"),
        Some(attr_b.inode),
        "file_b.txt must exist on the service with the returned inode"
    );
    assert_eq!(
        srv.lookup_child(ROOT_INODE, "file_a.txt"),
        Some(attr_a.inode),
        "file_a.txt must remain on the service with its own inode"
    );
    assert_ne!(
        resumed.session_info().client_instance,
        orig_instance,
        "restore_resume must allocate a fresh client_instance"
    );
}

#[test]
fn announce_pause_not_replayed_after_lost_reply_and_reconnect() {
    let srv = MockVolumeServer::new(335);
    let job_a = JobId::new(0, 1);
    let (session, revoked) = VolumeSession::open_with_retries(
        335,
        job_a,
        PlacementEpoch(1),
        vec![],
        Arc::clone(&srv),
        0,
    )
    .unwrap();
    assert!(revoked.is_empty());
    let t_pause = 9_999_999_999u64;

    // Attempt 0 applies AnnouncePause at epoch 1 and loses its reply, exhausting retries (0).
    srv.set_disconnect_after_apply(1);
    let err = session.announce_pause(t_pause).unwrap_err();
    assert!(
        err.is_transient_disconnect(),
        "expected transient disconnect, got {err:?}"
    );
    assert_eq!(session.info().placement_epoch, PlacementEpoch(1));
    assert!(
        session.pending_unacked_seqs().is_empty(),
        "failed announce_pause must not leave an entry in pending_unacked"
    );

    let pause_rpcs: Vec<_> = srv
        .rpc_log()
        .into_iter()
        .filter(|r| matches!(r.request, VolumeRequest::AnnouncePause { .. }))
        .collect();
    assert_eq!(pause_rpcs.len(), 1);
    assert!(
        pause_rpcs.iter().all(|r| r.seq == 0),
        "untracked AnnouncePause must use seq=0: {pause_rpcs:?}"
    );

    // Explicit reconnect at a newer epoch must NOT replay the prior-epoch AnnouncePause.
    let log_start = srv.rpc_log().len();
    let outcome = session.reconnect(PlacementEpoch(2)).unwrap();
    assert!(
        outcome.replayed.is_empty(),
        "reconnect(E+1) must not replay prior-epoch AnnouncePause: {:?}",
        outcome.replayed
    );
    let sent_on_new_session = &srv.rpc_log()[log_start..];
    assert!(
        !sent_on_new_session
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AnnouncePause { .. })),
        "no AnnouncePause may be sent on the new session after reconnect: {sent_on_new_session:?}"
    );

    // A transient disconnect within the same epoch still auto-retries and succeeds when
    // max_reconnect_retries > 0.
    let job_b = JobId::new(0, 2);
    let (retry_session, _) = VolumeSession::open_with_retries(
        335,
        job_b,
        PlacementEpoch(1),
        vec![],
        Arc::clone(&srv),
        1,
    )
    .unwrap();
    let sid_b1 = retry_session.info().session_id;
    srv.set_disconnect_after_apply(1);
    retry_session.announce_pause(t_pause + 1_000).unwrap();
    assert_ne!(
        retry_session.info().session_id,
        sid_b1,
        "transient disconnect during announce_pause must reopen and retry within the same epoch"
    );
    assert_eq!(retry_session.info().placement_epoch, PlacementEpoch(1));
    assert!(retry_session.pending_unacked_seqs().is_empty());
}

#[test]
fn dir_lease_size_only_survives_snapshot_resume() {
    let srv = MockVolumeServer::new(409);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(409, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(409, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f_closed = mount_a
        .create(ROOT_INODE, "snap_closed.bin", 0o644, 0, 0)
        .unwrap();
    let h_closed = mount_a
        .open(f_closed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.truncate(f_closed.inode, 4096).unwrap();
    mount_a.close(h_closed).unwrap();

    let f_open = mount_a
        .create(ROOT_INODE, "snap_open.bin", 0o644, 0, 0)
        .unwrap();
    let h_open = mount_a
        .open(f_open.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.truncate(f_open.inode, 5000).unwrap();

    let snap = mount_a.export_mount_state();
    let encoded = snap.encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snap);

    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &decoded,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());

    assert_eq!(resumed.getattr(f_closed.inode).unwrap().size, 4096);
    assert_eq!(resumed.getattr(f_open.inode).unwrap().size, 5000);
    assert_eq!(resumed.read(h_open, 0, 5064).unwrap(), vec![0u8; 5000]);

    resumed.sync_mount().unwrap();
    verify_second_mount_file(
        &mount_b,
        f_closed.inode,
        &vec![0u8; 4096],
        "snapshot resume closed size-only file",
    );
    verify_second_mount_file(
        &mount_b,
        f_open.inode,
        &vec![0u8; 5000],
        "snapshot resume open size-only file",
    );
    resumed.close(h_open).unwrap();
}

#[test]
fn review2_restore_resume_dir_lease_revoked_while_suspended_size_only() {
    assert_restore_resume_revoked_dir_lease_size_only(Review2RevokeSeq::WhileSuspended, 430);
}

#[test]
fn review2_restore_resume_dir_lease_revoked_before_snapshot_size_only() {
    assert_restore_resume_revoked_dir_lease_size_only(Review2RevokeSeq::BeforeSnapshot, 440);
}

#[test]
fn checkpoint_decode_rejects_invalid_pending_symlink_targets() {
    let server = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)),
        server,
        blobs.clone(),
        blobs,
    )
    .unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .symlink(ROOT_INODE, "link", b"pending-target", 0o777, 0, 0)
        .unwrap();
    let snapshot = mount.export_mount_state().encode().unwrap();
    let start = snapshot
        .windows(14)
        .position(|v| v == b"pending-target")
        .unwrap();
    for invalid in [b"\0ending-target".to_vec(), vec![], vec![b'x'; 4096]] {
        let mut bad = snapshot.clone();
        bad[start - 4..start].copy_from_slice(&(invalid.len() as u32).to_le_bytes());
        bad.splice(start..start + 14, invalid);
        assert!(matches!(
            VolumeMountSnapshot::decode(&bad),
            Err(rvisor_protocol::WireError::InvalidField(
                "invalid symlink target"
            ))
        ));
    }
}
