use std::sync::Arc;

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    ByteRangeLock, CompactSwap, EXTENT_ALIGN, ExtentBacking, ExternalObjectStore, ExternalPin,
    InMemoryBucketStore, LeaseMode, LocalWalVolumeLog, LockKind, ManualClock, OwnershipMap,
    QuotaKind, ROOT_INODE, VolumeConfig, VolumeError, VolumeLog, VolumeRequest, VolumeResponse,
    VolumeService, VolumeServiceConfig, VolumeTreeSnapshot,
};
use rvisor_protocol::{PlacementEpoch, WireError};

use crate::harness::{call, job, make_service, put_extent, temp_dir};

#[test]
fn conditional_compaction_skips_concurrent_writer_updates() {
    let dir = temp_dir("compact");
    let clock = Arc::new(ManualClock::new(70_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 70;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess_w, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_c, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let ino = match call(
        &svc,
        sess_w,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "frag.dat".into(),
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
    };

    let ep = match call(
        &svc,
        sess_w,
        2,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    // Write 4 separate fragmented 4 KiB blobs at offsets 0, 4096, 8192, 12288 (all version 1).
    let b0 = vec![0x10; 4096];
    let b1 = vec![0x20; 4096];
    let b2 = vec![0x30; 4096];
    let b3 = vec![0x40; 4096];
    call(
        &svc,
        sess_w,
        3,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![
                put_extent(&*store, 0, &b0),
                put_extent(&*store, 4096, &b1),
                put_extent(&*store, 8192, &b2),
                put_extent(&*store, 12288, &b3),
            ],
            mtime_unix_ms: 70_100,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Compactor packs all 4 extents into one 16 KiB blob Z while they were all at version 1.
    let mut packed = Vec::with_capacity(16 * 1024);
    packed.extend_from_slice(&b0);
    packed.extend_from_slice(&b1);
    packed.extend_from_slice(&b2);
    packed.extend_from_slice(&b3);
    let (packed_blob, _) = store.put_data(&packed).unwrap();

    // Before compactor swaps, concurrent writer updates offset 4096 -> version bumps to 2!
    let fresh_b1 = vec![0xFF; 4096];
    call(
        &svc,
        sess_w,
        4,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 4096, &fresh_b1)],
            mtime_unix_ms: 70_200,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Compactor submits conditional swaps expecting version 1 on all 4 offsets.
    let compact_res = call(
        &svc,
        sess_c,
        1,
        VolumeRequest::CompactInode {
            inode: ino,
            replacements: vec![
                CompactSwap::single(
                    0,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 0,
                        len: 4096,
                    }),
                ),
                CompactSwap::single(
                    4096,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 4096,
                        len: 4096,
                    }),
                ),
                CompactSwap::single(
                    8192,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 8192,
                        len: 4096,
                    }),
                ),
                CompactSwap::single(
                    12288,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 12288,
                        len: 4096,
                    }),
                ),
            ],
        },
    )
    .unwrap();

    assert_eq!(
        compact_res,
        VolumeResponse::Compact {
            swapped_offsets: vec![0, 8192, 12288],
            skipped_offsets: vec![4096],
        }
    );

    // Concurrent writer's bytes at offset 4096 are 100% preserved while 0, 8192, 12288 point to packed_blob!
    let full = svc.read_file_bytes(vol, ino).unwrap();
    assert_eq!(&full[0..4096], &b0[..]);
    assert_eq!(&full[4096..8192], &fresh_b1[..]);
    assert_eq!(&full[8192..12288], &b2[..]);
    assert_eq!(&full[12288..16384], &b3[..]);

    // Verify extent map backing directly.
    let extents = match call(&svc, sess_c, 2, VolumeRequest::Getattr { inode: ino }).unwrap() {
        VolumeResponse::Getattr { extents, .. } => extents,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(extents.len(), 4);
    assert!(matches!(
        extents[0].backing,
        ExtentBacking::Blob(BlobSlice { blob_id, .. }) if blob_id == packed_blob
    ));
    assert!(matches!(
        extents[1].backing,
        ExtentBacking::Blob(BlobSlice { blob_id, .. }) if blob_id != packed_blob
    ));

    // Coalescing swap across [8192, 16384) succeeds when both current versions (2, 2) match!
    let mut tail_8k = Vec::with_capacity(8192);
    tail_8k.extend_from_slice(&b2);
    tail_8k.extend_from_slice(&b3);
    let (tail_blob, _) = store.put_data(&tail_8k).unwrap();
    let coalesced = call(
        &svc,
        sess_c,
        3,
        VolumeRequest::CompactInode {
            inode: ino,
            replacements: vec![CompactSwap {
                file_offset: 8192,
                len: 8192,
                expected_versions: vec![(8192, 2), (12288, 2)],
                new_backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: tail_blob,
                    offset: 0,
                    len: 8192,
                }),
            }],
        },
    )
    .unwrap();
    assert_eq!(
        coalesced,
        VolumeResponse::Compact {
            swapped_offsets: vec![8192],
            skipped_offsets: vec![],
        }
    );
    let extents_after = match call(&svc, sess_c, 4, VolumeRequest::Getattr { inode: ino }).unwrap()
    {
        VolumeResponse::Getattr { extents, .. } => extents,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(extents_after.len(), 3);
    assert_eq!(svc.read_file_bytes(vol, ino).unwrap(), full);
}

// ---------------------------------------------------------------------------
// 8. Bucket-backed lazy import, external pin mismatch error, and safe export
//    that materializes snapshot external ranges before overwriting (V5, B:F17.2)
// ---------------------------------------------------------------------------

#[test]
fn bucket_lazy_import_pin_safety_and_safe_export_materializes_snapshots() {
    let dir = temp_dir("bucket-v5");
    let clock = Arc::new(ManualClock::new(80_000));
    let bucket_store = Arc::new(InMemoryBucketStore::new());
    bucket_store.create_bucket("datasets", false); // unversioned -> ETag pinned!
    bucket_store.create_bucket("versioned-ds", true); // versioned -> VersionId pinned!

    let orig_weights = vec![0xAA; 8192];
    let orig_config = b"{\"lr\":0.001}\n".to_vec();
    bucket_store
        .put_object("datasets", "base/weights.bin", &orig_weights, 79_000)
        .unwrap();
    bucket_store
        .put_object("datasets", "base/cfg/config.json", &orig_config, 79_000)
        .unwrap();

    let (store, _log, svc) = make_service(
        &dir,
        clock,
        Some(bucket_store.clone()),
        VolumeServiceConfig::default(),
    );

    let vol = 80;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    let data_blobs_before = store
        .list(Some(rvisor_protocol::BlobClass::Data))
        .unwrap()
        .len();

    // Lazy import from unversioned bucket prefix.
    let imp = call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: vol,
            grant_id: 42,
            bucket: "datasets".into(),
            prefix: "base/".into(),
            target_dir: ROOT_INODE,
            objects: vec![],
            eager: false,
        },
    )
    .unwrap();
    assert_eq!(
        imp,
        VolumeResponse::ImportBucket {
            files_imported: 2,
            dirs_created: 1,
            bytes_imported: (orig_weights.len() + orig_config.len()) as u64,
        }
    );

    // Lazy import wrote ZERO data blobs to LocalDirStore!
    let data_blobs_after = store
        .list(Some(rvisor_protocol::BlobClass::Data))
        .unwrap()
        .len();
    assert_eq!(data_blobs_before, data_blobs_after);

    let weights_ino = match call(
        &svc,
        sess,
        1,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "weights.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let cfg_dir = match call(
        &svc,
        sess,
        2,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "cfg".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let cfg_ino = match call(
        &svc,
        sess,
        3,
        VolumeRequest::Lookup {
            parent: cfg_dir,
            name: "config.json".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    // Verify extents are pinned ExternalExtentRefs with ETag pins and read exact bytes.
    let weights_extents =
        match call(&svc, sess, 4, VolumeRequest::Getattr { inode: weights_ino }).unwrap() {
            VolumeResponse::Getattr { extents, .. } => extents,
            other => panic!("unexpected: {other:?}"),
        };
    assert!(matches!(
        &weights_extents[0].backing,
        ExtentBacking::External(ext) if ext.grant_id == 42 && matches!(ext.pin, ExternalPin::ETag(_))
    ));
    assert_eq!(svc.read_file_bytes(vol, weights_ino).unwrap(), orig_weights);
    assert_eq!(svc.read_file_bytes(vol, cfg_ino).unwrap(), orig_config);

    // Take snapshot S1 while snapshot still references external unversioned bucket objects!
    let (snap1_id, snap1_root_before, _) = svc.snapshot_volume(vol, false).unwrap();

    // Mutate `weights.bin` in live volume.
    let ep = match call(
        &svc,
        sess,
        5,
        VolumeRequest::AcquireLease {
            inode: weights_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let new_weights = vec![0xBB; 8192];
    call(
        &svc,
        sess,
        6,
        VolumeRequest::Publish {
            inode: weights_ino,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 0, &new_weights)],
            mtime_unix_ms: 81_000,
            expected_base_versions: None,
        },
    )
    .unwrap();
    call(
        &svc,
        sess,
        7,
        VolumeRequest::ReleaseLease {
            inode: weights_ino,
            epoch: ep,
        },
    )
    .unwrap();

    // Safe Export back to the SAME bucket prefix (`datasets/base/`):
    // MUST materialize S1's external refs into immutable BlobStore blobs BEFORE overwriting!
    let exp = call(
        &svc,
        0,
        0,
        VolumeRequest::ExportBucketPrefix {
            volume_id: vol,
            bucket: "datasets".into(),
            prefix: "base/".into(),
            source_dir: ROOT_INODE,
        },
    )
    .unwrap();
    match exp {
        VolumeResponse::ExportBucket {
            files_exported,
            bytes_exported,
            materialized_extents,
            rewritten_snapshots,
        } => {
            assert_eq!(files_exported, 2);
            assert_eq!(
                bytes_exported,
                (new_weights.len() + orig_config.len()) as u64
            );
            assert!(materialized_extents >= 2);
            assert_eq!(rewritten_snapshots, 1);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Bucket now has NEW weights; S1's root was rewritten to Blob backing and STILL reads ORIGINAL weights!
    let (bucket_weights_now, _) = bucket_store
        .get_current("datasets", "base/weights.bin")
        .unwrap();
    assert_eq!(bucket_weights_now, new_weights);

    let snap1_root_after = svc.snapshot_root(vol, snap1_id).unwrap();
    assert_ne!(snap1_root_before, snap1_root_after);
    assert_eq!(
        svc.read_snapshot_file_bytes(snap1_root_after, weights_ino)
            .unwrap(),
        orig_weights
    );
    assert_eq!(
        svc.read_snapshot_file_bytes(snap1_root_after, cfg_ino)
            .unwrap(),
        orig_config
    );

    // Rewritten S1 snapshot contains ZERO External extents to overwritten keys, and GC protects its blobs!
    let (snap1_tree, _) = VolumeTreeSnapshot::load(&*store, snap1_root_after).unwrap();
    for node in snap1_tree.inodes.values() {
        for ext in node.extents.values() {
            assert!(matches!(ext.backing, ExtentBacking::Blob(_)));
        }
    }
    let roots = svc.gc_roots(vol).unwrap();
    assert!(roots.root_index_blobs.contains(&snap1_root_after));

    // Demo 6 hazard check: external out-of-band overwrite of an unversioned lazily-imported object
    // produces ExternalPinMismatch (I/O error), NEVER torn bytes!
    bucket_store
        .put_object("datasets", "live/secret.bin", b"v1-clean-data", 82_000)
        .unwrap();
    call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: vol,
            grant_id: 43,
            bucket: "datasets".into(),
            prefix: "live/".into(),
            target_dir: ROOT_INODE,
            objects: vec![],
            eager: false,
        },
    )
    .unwrap();
    let secret_ino = match call(
        &svc,
        sess,
        8,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "secret.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    // Overwrite externally -> ETag changes!
    bucket_store
        .put_object("datasets", "live/secret.bin", b"v2-mutated-data", 83_000)
        .unwrap();
    assert!(matches!(
        svc.read_file_bytes(vol, secret_ino),
        Err(VolumeError::ExternalPinMismatch { .. })
    ));

    // Versioned bucket: external overwrite preserves historical VersionId bytes!
    bucket_store
        .put_object("versioned-ds", "v/item.bin", b"historical-v1", 84_000)
        .unwrap();
    call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: vol,
            grant_id: 44,
            bucket: "versioned-ds".into(),
            prefix: "v/".into(),
            target_dir: ROOT_INODE,
            objects: vec![],
            eager: false,
        },
    )
    .unwrap();
    let item_ino = match call(
        &svc,
        sess,
        9,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "item.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    bucket_store
        .put_object("versioned-ds", "v/item.bin", b"newer-v2", 85_000)
        .unwrap();
    assert_eq!(
        svc.read_file_bytes(vol, item_ino).unwrap(),
        b"historical-v1"
    );
}

// ---------------------------------------------------------------------------
// 9. Quotas, UID/GID ownership mapping (V6), and durable WAL recovery across restart
// ---------------------------------------------------------------------------

#[test]
fn quotas_ownership_mapping_and_wal_persistence_across_restart() {
    let dir = temp_dir("v6-restart");
    let clock = Arc::new(ManualClock::new(90_000));

    let vol_offset = 90;
    let vol_squash = 91;

    let (file_ino, snap_root, orig_session) = {
        let (store, _log, svc) =
            make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());

        // Volume 90: tenant 7, max 3 inodes (root + 2), max 8192 bytes, UID/GID offset mapping.
        svc.create_volume(
            vol_offset,
            VolumeConfig {
                tenant_id: 7,
                max_bytes: 8192,
                max_inodes: 3,
                ownership: OwnershipMap::Offset {
                    uid_offset: 100_000,
                    gid_offset: 200_000,
                },
                flush_threshold_ops: 100,
            },
        )
        .unwrap();

        // Volume 91: squash all ownership to nobody/nogroup (65534:65534).
        svc.create_volume(
            vol_squash,
            VolumeConfig {
                tenant_id: 8,
                max_bytes: 0,
                max_inodes: 0,
                ownership: OwnershipMap::Squash {
                    uid: 65534,
                    gid: 65534,
                },
                flush_threshold_ops: 64,
            },
        )
        .unwrap();

        let (s_off, _, _) = svc
            .open_session(vol_offset, 7, job(1), PlacementEpoch(1), vec![])
            .unwrap();
        let (s_sq, _, _) = svc
            .open_session(vol_squash, 8, job(1), PlacementEpoch(1), vec![])
            .unwrap();

        // Verify Offset mapping on Create.
        let a1 = match call(
            &svc,
            s_off,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "f1".into(),
                mode: 0o600,
                uid: 1000,
                gid: 1001,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(a1.uid, 101_000);
        assert_eq!(a1.gid, 201_001);

        // Verify Squash mapping on Create & Setattr.
        let sq_attr = match call(
            &svc,
            s_sq,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "squashed".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(sq_attr.uid, 65534);
        assert_eq!(sq_attr.gid, 65534);

        // Inode quota: 2nd file hits 3 inodes (root + f1 + f2); 3rd file fails with QuotaExceeded(Inodes).
        call(
            &svc,
            s_off,
            2,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "f2".into(),
                mode: 0o644,
                uid: 1,
                gid: 1,
                exclusive: true,
            },
        )
        .unwrap();
        assert!(matches!(
            call(
                &svc,
                s_off,
                3,
                VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: "f3".into(),
                    mode: 0o644,
                    uid: 1,
                    gid: 1,
                    exclusive: true,
                },
            ),
            Err(VolumeError::QuotaExceeded {
                kind: QuotaKind::Inodes,
                used: 4,
                limit: 3,
            })
        ));

        // Byte quota: publishing 12 KiB fails with QuotaExceeded(Bytes); publishing 8 KiB succeeds.
        let ep = match call(
            &svc,
            s_off,
            4,
            VolumeRequest::AcquireLease {
                inode: a1.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap()
        {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(matches!(
            call(
                &svc,
                s_off,
                5,
                VolumeRequest::Publish {
                    inode: a1.inode,
                    lease_epoch: ep,
                    deltas: vec![put_extent(&*store, 0, &vec![0x77; 12 * 1024])],
                    mtime_unix_ms: 91_000,
                    expected_base_versions: None,
                },
            ),
            Err(VolumeError::QuotaExceeded {
                kind: QuotaKind::Bytes,
                used: 12_288,
                limit: 8_192,
            })
        ));
        call(
            &svc,
            s_off,
            6,
            VolumeRequest::Publish {
                inode: a1.inode,
                lease_epoch: ep,
                deltas: vec![put_extent(&*store, 0, &vec![0x77; 8192])],
                mtime_unix_ms: 91_500,
                expected_base_versions: None,
            },
        )
        .unwrap();

        // Install a lock and take a snapshot before simulating crash/restart.
        call(
            &svc,
            s_off,
            7,
            VolumeRequest::HandoverLocks {
                inode: a1.inode,
                lease_epoch: ep,
                locks: vec![ByteRangeLock {
                    owner: 42,
                    kind: LockKind::Exclusive,
                    start: 0,
                    len: EXTENT_ALIGN,
                }],
            },
        )
        .unwrap();
        let (_sid, sroot, _) = svc.snapshot_volume(vol_offset, false).unwrap();

        (a1.inode, sroot, s_off)
    };

    // Restart: reopen LocalDirStore + LocalWalVolumeLog + VolumeService from disk!
    let (_store2, _log2, svc2) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    // Verify metadata, tenant_id, quotas, ownership, file data, snapshot, locks, and session dedup survived!
    match call(
        &svc2,
        0,
        0,
        VolumeRequest::GetVolumeInfo {
            volume_id: vol_offset,
        },
    )
    .unwrap()
    {
        VolumeResponse::VolumeInfo {
            config,
            used_bytes,
            used_inodes,
            snapshot_count,
            ..
        } => {
            assert_eq!(config.tenant_id, 7);
            assert_eq!(used_bytes, 8192);
            assert_eq!(used_inodes, 3);
            assert_eq!(snapshot_count, 1);
        }
        other => panic!("unexpected: {other:?}"),
    }

    assert_eq!(
        svc2.read_file_bytes(vol_offset, file_ino).unwrap(),
        vec![0x77; 8192]
    );
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap_root, file_ino).unwrap(),
        vec![0x77; 8192]
    );
    assert_eq!(svc2.list_locks(vol_offset, file_ino).unwrap().len(), 1);

    // Retrying seq=1 on recovered session `orig_session` returns cached Create result idempotently!
    let replay_retry = call(
        &svc2,
        orig_session,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "f1".into(),
            mode: 0o600,
            uid: 1000,
            gid: 1001,
            exclusive: true,
        },
    )
    .unwrap();
    assert!(matches!(
        replay_retry,
        VolumeResponse::Attr { attr } if attr.inode == file_ino && attr.uid == 101_000
    ));
}

// ---------------------------------------------------------------------------
// 10. Wire Server + Client over TCP & Unix socket, plus spawned CLI binary test
// ---------------------------------------------------------------------------

#[test]
fn local_wal_refuses_v1_log_command_at_startup() {
    let dir = temp_dir("local-wal-v1");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).unwrap());
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).unwrap());

    let mut v1_cmd = Vec::new();
    v1_cmd.extend_from_slice(&1u16.to_le_bytes()); // unsupported LOG_CMD_VERSION == 1
    v1_cmd.push(1u8);
    v1_cmd.extend_from_slice(&42u64.to_le_bytes());
    log.append(&v1_cmd).unwrap();
    drop(log);

    let reopened_log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).unwrap());
    let err = VolumeService::open(
        store,
        reopened_log,
        Arc::new(ManualClock::new(1_000)),
        None,
        VolumeServiceConfig::default(),
    )
    .err()
    .expect("LocalWalVolumeLog containing v1 LogCommand must be refused on open");
    assert!(
        matches!(err, VolumeError::Wire(WireError::UnsupportedVersion(1))),
        "expected UnsupportedVersion(1) for LocalWal v1 record, got: {err:?}"
    );
}

fn refused_import_error_after_replay_check(keys: &[&str], max_inodes: u64) -> VolumeError {
    let dir = temp_dir("atomic-import");
    let clock = Arc::new(ManualClock::new(10));
    let (store, log, svc) = make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());
    svc.create_volume(
        1,
        VolumeConfig {
            max_inodes,
            ..VolumeConfig::default()
        },
    )
    .unwrap();
    let before = log.last_index();
    let result = call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: 1,
            grant_id: 1,
            bucket: "bucket".into(),
            prefix: String::new(),
            target_dir: ROOT_INODE,
            eager: false,
            objects: keys
                .iter()
                .map(|key| rvisor_infra_volume::ImportedBucketObject {
                    key: (*key).into(),
                    size: 0,
                    pin: ExternalPin::ETag("empty".into()),
                    mtime_unix_ms: 10,
                })
                .collect(),
        },
    );
    let error = result.expect_err("import must be refused");
    assert_eq!(log.last_index(), before);
    drop((svc, log, store));
    let (_, _, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());
    let (sid, _, _) = svc
        .open_session(1, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    assert_eq!(
        call(&svc, sid, 1, VolumeRequest::Readdir { dir: ROOT_INODE }).unwrap(),
        VolumeResponse::Readdir { entries: vec![] }
    );
    error
}

#[test]
fn import_rejects_file_directory_conflicts_before_appending() {
    assert!(matches!(
        refused_import_error_after_replay_check(&["a", "a/b"], 0),
        VolumeError::NotDir(_)
    ));
    assert!(matches!(
        refused_import_error_after_replay_check(&["a/b", "a"], 0),
        VolumeError::IsDir(_)
    ));
}

#[test]
fn import_counts_intermediate_directories_before_appending() {
    assert!(matches!(
        refused_import_error_after_replay_check(&["a/b"], 2),
        VolumeError::QuotaExceeded {
            kind: QuotaKind::Inodes,
            used: 3,
            limit: 2
        }
    ));
}

#[test]
fn replay_rejects_flushed_roots_with_unsupported_tree_payloads() {
    let dir = temp_dir("flushed-root-version");
    let clock = Arc::new(ManualClock::new(1));
    let (store, log, svc) = make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let root = svc.flush_volume(1).unwrap();
    drop(svc);
    let mut index = store.get_index(&root).unwrap();
    index.payload[..2].copy_from_slice(&1u16.to_le_bytes());
    let (old, _) = store.put_index(&index).unwrap();
    let mut record = 6u16.to_le_bytes().to_vec();
    record.push(9); // RootFlushed
    record.extend(1u64.to_le_bytes());
    record.extend(old.to_bytes());
    record.extend(log.last_index().to_le_bytes());
    log.append(&record).unwrap();
    drop(log);
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).unwrap());
    assert!(matches!(
        VolumeService::open(store, log, clock, None, VolumeServiceConfig::default()),
        Err(VolumeError::Wire(WireError::UnsupportedVersion(1)))
    ));
}

#[test]
fn eager_import_rejects_symlink_ancestor_before_staging_data() {
    let dir = temp_dir("import-eager-collision");
    let bucket = Arc::new(InMemoryBucketStore::new());
    bucket.create_bucket("b", false);
    bucket
        .put_object("b", "link/child", b"twelve bytes", 1)
        .unwrap();
    let (store, log, svc) = make_service(
        &dir,
        Arc::new(ManualClock::new(10)),
        Some(bucket),
        VolumeServiceConfig::default(),
    );
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let (sid, _, _) = svc
        .open_session(1, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    call(
        &svc,
        sid,
        1,
        VolumeRequest::Symlink {
            parent: ROOT_INODE,
            name: "link".into(),
            target: b"s".to_vec(),
            mode: 0o777,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap();
    let before = log.last_index();
    for objects in [
        vec![],
        vec![rvisor_infra_volume::ImportedBucketObject {
            key: "link/child".into(),
            size: 12,
            pin: ExternalPin::ETag("invalid-if-fetched".into()),
            mtime_unix_ms: 1,
        }],
    ] {
        assert!(matches!(
            call(
                &svc,
                0,
                0,
                VolumeRequest::ImportBucketPrefix {
                    volume_id: 1,
                    grant_id: 1,
                    bucket: "b".into(),
                    prefix: String::new(),
                    target_dir: ROOT_INODE,
                    eager: true,
                    objects
                }
            ),
            Err(VolumeError::NotDir(_))
        ));
    }
    assert_eq!(log.last_index(), before);
    assert_eq!(
        store
            .list(Some(rvisor_protocol::BlobClass::Data))
            .unwrap()
            .len(),
        0
    );
}
