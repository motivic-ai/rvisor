#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    BoundAddress, CompactionConfig, DEFAULT_MAX_VOLUME_GC_ROOTS, ExtentBacking, ExtentDelta,
    LeaseMode, ListenEndpoint, LocalWalVolumeLog, MAX_GC_ROOTS_PAGE, ManualClock, ROOT_INODE,
    VolumeClient, VolumeCompactor, VolumeConfig, VolumeError, VolumeMessage, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse, VolumeServer, VolumeService, VolumeServiceConfig,
    compact_volume_extents,
};
use rvisor_protocol::{BlobId, JobId, PlacementEpoch};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-vol-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn open_service(dir: &Path) -> (Arc<VolumeService>, Arc<LocalDirStore>) {
    let store = Arc::new(LocalDirStore::open(dir.join("blobs")).expect("open blob store"));
    let log = Arc::new(LocalWalVolumeLog::open(dir.join("wal")).expect("open wal"));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let svc = Arc::new(
        VolumeService::open(
            store.clone(),
            log,
            clock,
            None,
            VolumeServiceConfig::default(),
        )
        .expect("open service"),
    );
    (svc, store)
}

fn call(
    svc: &VolumeService,
    session_id: u64,
    seq: u64,
    request: VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq,
        request,
    })
}

fn put_extent(store: &dyn BlobStore, file_offset: u64, bytes: &[u8]) -> ExtentDelta {
    let (blob_id, _) = store.put_data(bytes).expect("put data blob");
    ExtentDelta {
        file_offset,
        len: bytes.len() as u64,
        backing: ExtentBacking::Blob(BlobSlice {
            blob_id,
            offset: 0,
            len: bytes.len() as u32,
        }),
    }
}

fn default_vol_cfg() -> VolumeConfig {
    VolumeConfig {
        tenant_id: 7,
        ..VolumeConfig::default()
    }
}

fn create_file(svc: &VolumeService, sess: u64, seq: u64, parent: u64, name: &str) -> u64 {
    match call(
        svc,
        sess,
        seq,
        VolumeRequest::Create {
            parent,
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
}

// ---------------------------------------------------------------------------
// 1. QueryAllGcRoots tests
// ---------------------------------------------------------------------------

#[test]
fn query_all_gc_roots_empty_and_invalid_limits() {
    let dir = TempDir::new("gc-empty");
    let (svc, _store) = open_service(dir.path());

    let (roots, has_more) = svc.all_gc_roots_page(None, 16).expect("empty query");
    assert!(roots.is_empty());
    assert!(!has_more);

    assert!(matches!(
        svc.all_gc_roots_page(None, 0),
        Err(VolumeError::InvalidArgument(_))
    ));
    assert!(matches!(
        svc.all_gc_roots_page(None, MAX_GC_ROOTS_PAGE + 1),
        Err(VolumeError::InvalidArgument(_))
    ));
}

#[test]
fn query_all_gc_roots_multi_volume_snapshots_tails_dedup_and_pagination() {
    let dir = TempDir::new("gc-multi");
    let (svc, store) = open_service(dir.path());

    // Volume 1: create file, write shared blob + unique blob, take snapshot, write another unflushed tail.
    svc.create_volume(1, default_vol_cfg()).unwrap();
    let (s1, _, _) = svc
        .open_session(
            1,
            7,
            JobId {
                shard: 1,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f1 = create_file(&svc, s1, 1, ROOT_INODE, "a.bin");
    let ep1 = match call(
        &svc,
        s1,
        2,
        VolumeRequest::AcquireLease {
            inode: f1,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let shared_payload = vec![0x5Au8; 4096];
    let v1_unique = vec![0x11u8; 4096];
    call(
        &svc,
        s1,
        3,
        VolumeRequest::Publish {
            inode: f1,
            lease_epoch: ep1,
            deltas: vec![
                put_extent(store.as_ref(), 0, &shared_payload),
                put_extent(store.as_ref(), 4096, &v1_unique),
            ],
            mtime_unix_ms: 1000,
            expected_base_versions: None,
        },
    )
    .unwrap();
    // Snapshot volume 1 (flushes root + retains snapshot root).
    call(
        &svc,
        0,
        0,
        VolumeRequest::SnapshotVolume {
            volume_id: 1,
            quiesce: false,
        },
    )
    .unwrap();
    // Write one more unflushed tail blob after snapshot.
    let v1_tail = vec![0x22u8; 4096];
    call(
        &svc,
        s1,
        4,
        VolumeRequest::Publish {
            inode: f1,
            lease_epoch: ep1,
            deltas: vec![put_extent(store.as_ref(), 8192, &v1_tail)],
            mtime_unix_ms: 2000,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Volume 2: write the exact same shared_payload blob (content-addressed dedup!) plus a unique tail.
    svc.create_volume(2, default_vol_cfg()).unwrap();
    let (s2, _, _) = svc
        .open_session(
            2,
            7,
            JobId {
                shard: 1,
                sequence: 2,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f2 = create_file(&svc, s2, 1, ROOT_INODE, "b.bin");
    let ep2 = match call(
        &svc,
        s2,
        2,
        VolumeRequest::AcquireLease {
            inode: f2,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let v2_unique = vec![0x33u8; 4096];
    call(
        &svc,
        s2,
        3,
        VolumeRequest::Publish {
            inode: f2,
            lease_epoch: ep2,
            deltas: vec![
                put_extent(store.as_ref(), 0, &shared_payload),
                put_extent(store.as_ref(), 4096, &v2_unique),
            ],
            mtime_unix_ms: 3000,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Compute expected union from per-volume gc_roots.
    let mut expected = BTreeSet::new();
    for vol_id in [1, 2] {
        let per_vol = svc.gc_roots(vol_id).unwrap();
        for id in per_vol.root_index_blobs {
            if !id.is_zero() {
                expected.insert(id);
            }
        }
        for id in per_vol.unflushed_tail_blobs {
            if !id.is_zero() {
                expected.insert(id);
            }
        }
    }
    let expected_vec: Vec<BlobId> = expected.into_iter().collect();
    assert!(
        expected_vec.len() >= 5,
        "expected at least 5 distinct roots across 2 volumes, got {}",
        expected_vec.len()
    );

    // Verify single-page service call matches expected strictly sorted deduplicated union.
    let (single_page, has_more) = svc.all_gc_roots_page(None, 1024).unwrap();
    assert!(!has_more);
    assert_eq!(single_page, expected_vec);

    // Verify multi-page pagination with page_limit = 1, 2, 3.
    for page_limit in [1u32, 2, 3] {
        let mut collected = Vec::new();
        let mut cursor = None;
        let mut pages = 0usize;
        loop {
            let (page, more) = svc.all_gc_roots_page(cursor, page_limit).unwrap();
            pages += 1;
            assert!(page.len() <= page_limit as usize);
            if more {
                assert_eq!(page.len(), page_limit as usize);
            }
            if let Some(c) = cursor {
                for &id in &page {
                    assert!(id > c);
                }
            }
            for w in page.windows(2) {
                assert!(w[0] < w[1]);
            }
            cursor = page.last().copied();
            collected.extend(page);
            if !more {
                break;
            }
        }
        assert_eq!(collected, expected_vec);
        assert!(pages >= 2);
    }

    // Live TCP VolumeServer / VolumeClient round-trip + max_total cap enforcement.
    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc.clone())
        .expect("bind tcp server");
    let handle = server.spawn();
    let BoundAddress::Tcp(addr) = *handle.bound_addr() else {
        panic!("expected tcp bound address");
    };

    let mut client = VolumeClient::connect_tcp(addr).expect("connect tcp");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client.handshake().expect("handshake");

    let tcp_all = client
        .query_all_gc_roots(DEFAULT_MAX_VOLUME_GC_ROOTS)
        .expect("tcp query_all_gc_roots");
    assert_eq!(tcp_all, expected_vec);

    // Multi-page walk over TCP with page_limit = 2.
    let tcp_paged = client
        .query_all_gc_roots_with_page_limit(2, DEFAULT_MAX_VOLUME_GC_ROOTS)
        .expect("tcp paged query");
    assert_eq!(tcp_paged, expected_vec);

    // Cap enforcement: max_total smaller than total roots must fail.
    let err = client
        .query_all_gc_roots_with_page_limit(2, expected_vec.len() - 1)
        .expect_err("must reject exceeding max_total");
    assert!(matches!(err, VolumeError::InvalidArgument(_)));

    // Client rejects limit == 0 and limit > MAX_GC_ROOTS_PAGE.
    assert!(matches!(
        client.query_all_gc_roots_page(None, 0),
        Err(VolumeError::InvalidArgument(_))
    ));
    assert!(matches!(
        client.query_all_gc_roots_page(None, MAX_GC_ROOTS_PAGE + 1),
        Err(VolumeError::InvalidArgument(_))
    ));

    // Server also rejects raw RPC with limit == 0.
    let raw_err = client
        .call(
            0,
            0,
            VolumeRequest::QueryAllGcRoots {
                cursor: None,
                limit: 0,
            },
        )
        .expect_err("server must reject limit == 0");
    assert!(matches!(raw_err, VolumeError::Remote { code: 20, .. }));

    handle.shutdown();
}

#[test]
fn query_all_gc_roots_client_rejects_malformed_server_pages() {
    let id1 = BlobId::from_bytes([1u8; BlobId::WIRE_LEN]);
    let id2 = BlobId::from_bytes([2u8; BlobId::WIRE_LEN]);
    let id3 = BlobId::from_bytes([3u8; BlobId::WIRE_LEN]);

    let bad_responses: Vec<(Option<BlobId>, u32, VolumeResponse)> = vec![
        // Page len > requested limit.
        (
            None,
            1,
            VolumeResponse::AllGcRoots {
                roots: vec![id1, id2],
                has_more: false,
                root_set_epoch: 1,
            },
        ),
        // Non-strictly-ascending (duplicate).
        (
            None,
            4,
            VolumeResponse::AllGcRoots {
                roots: vec![id1, id1],
                has_more: false,
                root_set_epoch: 1,
            },
        ),
        // Non-strictly-ascending (decreasing).
        (
            None,
            4,
            VolumeResponse::AllGcRoots {
                roots: vec![id3, id2],
                has_more: false,
                root_set_epoch: 1,
            },
        ),
        // ID <= cursor.
        (
            Some(id2),
            4,
            VolumeResponse::AllGcRoots {
                roots: vec![id2, id3],
                has_more: false,
                root_set_epoch: 1,
            },
        ),
        // Empty page with has_more == true.
        (
            None,
            4,
            VolumeResponse::AllGcRoots {
                roots: vec![],
                has_more: true,
                root_set_epoch: 1,
            },
        ),
    ];

    for (cursor, limit, fake_resp) in bad_responses {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let addr = listener.local_addr().unwrap();
        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let (hdr, _msg) = VolumeMessage::read_from(&mut stream)
                .expect("read req")
                .expect("frame");
            VolumeMessage::Response(Ok(fake_resp))
                .write_to(&mut stream, hdr.correlation_id)
                .expect("write resp");
        });

        let mut client = VolumeClient::connect_tcp(addr).expect("connect fake");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let err = client
            .query_all_gc_roots_page(cursor, limit)
            .expect_err("client must reject malformed page");
        assert!(matches!(err, VolumeError::InvalidArgument(_)));
        server_thread.join().expect("join fake server");
    }
}

// ---------------------------------------------------------------------------
// 2. VolumeCompactor tests
// ---------------------------------------------------------------------------

#[test]
fn compactor_coalesces_fragmented_file_and_preserves_snapshots() {
    let dir = TempDir::new("compact-snap");
    let (svc, store) = open_service(dir.path());
    svc.create_volume(10, default_vol_cfg()).unwrap();

    let (sess, _, _) = svc
        .open_session(
            10,
            7,
            JobId {
                shard: 2,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let ino = create_file(&svc, sess, 1, ROOT_INODE, "fragmented.db");
    let ep = match call(
        &svc,
        sess,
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

    // 64 scattered 4 KiB writes in non-sequential order.
    let num_pages = 64usize;
    let mut expected_bytes = vec![0u8; num_pages * 4096];
    let mut seq = 3u64;
    for step in 0..num_pages {
        // Permute page indices with coprime stride 17 mod 64.
        let page_idx = (step * 17) % num_pages;
        let fill = ((page_idx * 7 + 3) & 0xFF) as u8;
        let mut page = vec![fill; 4096];
        page[0..8].copy_from_slice(&(page_idx as u64).to_le_bytes());
        let off = (page_idx * 4096) as u64;
        expected_bytes[page_idx * 4096..(page_idx + 1) * 4096].copy_from_slice(&page);
        call(
            &svc,
            sess,
            seq,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep,
                deltas: vec![put_extent(store.as_ref(), off, &page)],
                mtime_unix_ms: 10_000 + seq,
                expected_base_versions: None,
            },
        )
        .unwrap();
        seq += 1;
    }

    // Take a snapshot BEFORE compaction.
    let (snap_id, snap_root) = match call(
        &svc,
        0,
        0,
        VolumeRequest::SnapshotVolume {
            volume_id: 10,
            quiesce: false,
        },
    )
    .unwrap()
    {
        VolumeResponse::Snapshot {
            snapshot_id,
            root_blob,
            ..
        } => (snapshot_id, root_blob),
        other => panic!("unexpected: {other:?}"),
    };

    // Verify 64 extents before compaction.
    let extents_before = match call(&svc, sess, seq, VolumeRequest::Getattr { inode: ino }).unwrap()
    {
        VolumeResponse::Getattr { extents, .. } => extents,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(extents_before.len(), num_pages);

    // Compact volume.
    let report =
        compact_volume_extents(&svc, 10, &CompactionConfig::default()).expect("compact volume");
    assert_eq!(report.inodes_scanned, 1);
    assert_eq!(report.inodes_compacted, 1);
    assert_eq!(report.inodes_skipped_conflict, 0);
    assert_eq!(report.extents_before, num_pages as u64);
    assert_eq!(report.extents_after, 1);
    assert_eq!(report.blobs_written, 1);
    assert_eq!(report.bytes_compacted, (num_pages * 4096) as u64);

    // Verify live file now has 1 extent / 1 blob and byte-for-byte identical contents.
    let extents_after =
        match call(&svc, sess, seq + 1, VolumeRequest::Getattr { inode: ino }).unwrap() {
            VolumeResponse::Getattr { extents, .. } => extents,
            other => panic!("unexpected: {other:?}"),
        };
    assert_eq!(extents_after.len(), 1);
    assert_eq!(extents_after[0].file_offset, 0);
    assert_eq!(extents_after[0].len, (num_pages * 4096) as u64);
    assert_eq!(svc.read_file_bytes(10, ino).unwrap(), expected_bytes);

    // Verify historical snapshot is untouched, reads exact pre-compaction data, and remains a GC root.
    assert_eq!(svc.snapshot_root(10, snap_id).unwrap(), snap_root);
    assert_eq!(
        svc.read_snapshot_file_bytes(snap_root, ino).unwrap(),
        expected_bytes
    );
    let (all_roots, has_more) = svc.all_gc_roots_page(None, 1024).unwrap();
    assert!(!has_more);
    assert!(all_roots.contains(&snap_root));
    if let ExtentBacking::Blob(slice) = &extents_after[0].backing {
        assert!(all_roots.contains(&slice.blob_id));
    } else {
        panic!("expected blob backing after compaction");
    }
}

#[test]
fn compactor_skips_safely_on_concurrent_write_race() {
    let dir = TempDir::new("compact-race");
    let (svc, store) = open_service(dir.path());
    svc.create_volume(20, default_vol_cfg()).unwrap();

    let (writer_sess, _, _) = svc
        .open_session(
            20,
            7,
            JobId {
                shard: 3,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let ino = create_file(&svc, writer_sess, 1, ROOT_INODE, "raced.bin");
    let ep = match call(
        &svc,
        writer_sess,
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

    let mut seq = 3u64;
    for i in 0..8usize {
        let page = vec![(i as u8) + 1; 4096];
        call(
            &svc,
            writer_sess,
            seq,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep,
                deltas: vec![put_extent(store.as_ref(), (i * 4096) as u64, &page)],
                mtime_unix_ms: 20_000 + seq,
                expected_base_versions: None,
            },
        )
        .unwrap();
        seq += 1;
    }

    // Interleave a concurrent writer Publish on page 3 right before CompactInode commits!
    let fresh_page3 = vec![0xEEu8; 4096];
    let svc_ref = &svc;
    let store_ref = &store;
    let compactor = VolumeCompactor::with_defaults();
    let report = compactor
        .compact_volume_with_before_commit(svc_ref, 20, |target_ino, _swaps| {
            assert_eq!(target_ino, ino);
            call(
                svc_ref,
                writer_sess,
                seq,
                VolumeRequest::Publish {
                    inode: ino,
                    lease_epoch: ep,
                    deltas: vec![put_extent(store_ref.as_ref(), 3 * 4096, &fresh_page3)],
                    mtime_unix_ms: 30_000,
                    expected_base_versions: None,
                },
            )
            .expect("concurrent writer publish");
        })
        .expect("compactor must handle race cleanly");

    assert_eq!(report.inodes_scanned, 1);
    assert_eq!(report.inodes_compacted, 0);
    assert_eq!(report.inodes_skipped_conflict, 1);
    assert_eq!(report.extents_before, 0);
    assert_eq!(report.extents_after, 0);
    assert_eq!(report.bytes_compacted, 0);

    // Concurrent writer's data at page 3 is 100% preserved!
    let data = svc.read_file_bytes(20, ino).unwrap();
    assert_eq!(&data[3 * 4096..4 * 4096], &fresh_page3[..]);
    assert_eq!(&data[0..4096], &vec![1u8; 4096][..]);

    // A subsequent pass with no concurrent writer succeeds and preserves fresh_page3.
    let report2 = compactor.compact_volume(&svc, 20).expect("second pass");
    assert_eq!(report2.inodes_compacted, 1);
    assert_eq!(report2.inodes_skipped_conflict, 0);
    assert_eq!(report2.extents_before, 8);
    assert_eq!(report2.extents_after, 1);
    assert_eq!(svc.read_file_bytes(20, ino).unwrap(), data);
}

#[test]
fn compactor_traverses_deep_directory_tree_iteratively() {
    let dir = TempDir::new("compact-deep");
    let (svc, store) = open_service(dir.path());
    svc.create_volume(30, default_vol_cfg()).unwrap();

    let (sess, _, _) = svc
        .open_session(
            30,
            7,
            JobId {
                shard: 4,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();

    // Create a 512-level deep directory chain (would blow a shallow recursive walk on small stacks).
    let depth = 512usize;
    let mut parent = ROOT_INODE;
    let mut seq = 1u64;
    for d in 0..depth {
        let next_dir = match call(
            &svc,
            sess,
            seq,
            VolumeRequest::Mkdir {
                parent,
                name: format!("d{d}"),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected: {other:?}"),
        };
        seq += 1;
        parent = next_dir;
    }

    // Create a fragmented file at the bottom of the 512-deep chain.
    let leaf = create_file(&svc, sess, seq, parent, "leaf.bin");
    seq += 1;

    let ep = match call(
        &svc,
        sess,
        seq,
        VolumeRequest::AcquireLease {
            inode: leaf,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    seq += 1;

    let mut expected = Vec::with_capacity(8 * 4096);
    for i in 0..8usize {
        let page = vec![(0xA0 + i) as u8; 4096];
        expected.extend_from_slice(&page);
        call(
            &svc,
            sess,
            seq,
            VolumeRequest::Publish {
                inode: leaf,
                lease_epoch: ep,
                deltas: vec![put_extent(store.as_ref(), (i * 4096) as u64, &page)],
                mtime_unix_ms: 40_000 + seq,
                expected_base_versions: None,
            },
        )
        .unwrap();
        seq += 1;
    }

    // Run compaction on a thread with a modest 512 KiB stack to prove iteration (not recursion).
    let svc_clone = svc.clone();
    let report = thread::Builder::new()
        .name("deep-compact-test".into())
        .stack_size(512 * 1024)
        .spawn(move || compact_volume_extents(&svc_clone, 30, &CompactionConfig::default()))
        .expect("spawn thread")
        .join()
        .expect("join thread")
        .expect("compact deep tree");

    assert_eq!(report.inodes_scanned, 1);
    assert_eq!(report.inodes_compacted, 1);
    assert_eq!(report.extents_before, 8);
    assert_eq!(report.extents_after, 1);
    assert_eq!(svc.read_file_bytes(30, leaf).unwrap(), expected);
}

#[test]
fn compactor_preserves_sparse_holes_and_respects_blob_cap() {
    let dir = TempDir::new("compact-sparse");
    let (svc, store) = open_service(dir.path());
    svc.create_volume(40, default_vol_cfg()).unwrap();

    let (sess, _, _) = svc
        .open_session(
            40,
            7,
            JobId {
                shard: 5,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let ino = create_file(&svc, sess, 1, ROOT_INODE, "sparse.bin");
    let ep = match call(
        &svc,
        sess,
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

    // Two contiguous runs of 4 pages each, separated by a 16 KiB hole:
    // Run 1: offsets 0, 4k, 8k, 12k
    // Hole:  offsets 16k, 20k, 24k, 28k (unwritten)
    // Run 2: offsets 32k, 36k, 40k, 44k
    let mut seq = 3u64;
    for page_idx in [0usize, 1, 2, 3, 8, 9, 10, 11] {
        let page = vec![(0x40 + page_idx) as u8; 4096];
        call(
            &svc,
            sess,
            seq,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep,
                deltas: vec![put_extent(store.as_ref(), (page_idx * 4096) as u64, &page)],
                mtime_unix_ms: 50_000 + seq,
                expected_base_versions: None,
            },
        )
        .unwrap();
        seq += 1;
    }

    let before_bytes = svc.read_file_bytes(40, ino).unwrap();
    // Use a small blob_cap of 16 KiB so each 16 KiB run gets its own blob (2 blobs, 2 extents).
    let cfg = CompactionConfig {
        min_extents: 8,
        blob_cap: 16 * 1024,
        ..CompactionConfig::default()
    };
    let report = compact_volume_extents(&svc, 40, &cfg).expect("compact sparse");
    assert_eq!(report.inodes_compacted, 1);
    assert_eq!(report.extents_before, 8);
    assert_eq!(report.extents_after, 2);
    assert_eq!(report.blobs_written, 2);
    assert_eq!(report.bytes_compacted, 8 * 4096);

    let extents = match call(&svc, sess, seq, VolumeRequest::Getattr { inode: ino }).unwrap() {
        VolumeResponse::Getattr { extents, .. } => extents,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(extents.len(), 2);
    assert_eq!(extents[0].file_offset, 0);
    assert_eq!(extents[0].len, 16 * 1024);
    assert_eq!(extents[1].file_offset, 32 * 1024);
    assert_eq!(extents[1].len, 16 * 1024);
    // Hole at 16k..32k was NOT materialized, and full file read is byte-for-byte identical.
    assert_eq!(svc.read_file_bytes(40, ino).unwrap(), before_bytes);
}
