#![forbid(unsafe_code)]

//! End-to-end integration tests for [`VolumeServiceRootSource`], [`CompositeVolumeRootSource`],
//! and the `rvisor-infra-registry --volume-addr` / `--max-volume-roots` CLI flags (`B:F13`).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobClass, BlobId, BlobSlice, BlobStore, BlobTag, FamilyArenaStore, HashAlgorithm,
    IndexEnvelope, IndexKind, LocalDirStore,
};
use rvisor_infra_registry::{
    CompositeVolumeRootSource, FamilyCollector, FamilyRegistry, GarbageCollector, GcConfig,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, ManifestRegistry, ManualClock, RegistryError,
    VolumeRootSource, VolumeRoots, VolumeServiceRootSource,
};
use rvisor_infra_volume::{
    ExtentBacking, ExtentDelta, LeaseMode, ListenEndpoint, LocalWalVolumeLog,
    ManualClock as VolumeManualClock, ROOT_INODE, VOLUME_PROTO_VERSION, VolumeClient, VolumeConfig,
    VolumeError, VolumeMessage, VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeServer,
    VolumeServerHandle, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rv-vr-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn start_volume_server(
    wal_dir: PathBuf,
    store: Arc<dyn BlobStore>,
    endpoint: ListenEndpoint,
) -> (Arc<VolumeService>, VolumeServerHandle, String) {
    let log = Arc::new(LocalWalVolumeLog::open(wal_dir).expect("open volume wal"));
    let clock = Arc::new(VolumeManualClock::new(1_700_000_000_000));
    let svc = Arc::new(
        VolumeService::open(store, log, clock, None, VolumeServiceConfig::default())
            .expect("open VolumeService"),
    );
    let srv = VolumeServer::bind(endpoint, Arc::clone(&svc))
        .expect("bind VolumeServer")
        .spawn();
    let addr = srv.bound_addr().to_string();
    (svc, srv, addr)
}

fn vol_call(
    svc: &VolumeService,
    session_id: u64,
    seq: u64,
    request: VolumeRequest,
) -> VolumeResponse {
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq,
        request,
    })
    .expect("volume request")
}

fn default_vol_cfg() -> VolumeConfig {
    VolumeConfig {
        tenant_id: 42,
        ..VolumeConfig::default()
    }
}

fn create_file(svc: &VolumeService, sess: u64, seq: u64, name: &str) -> u64 {
    match vol_call(
        svc,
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
    ) {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected create response: {other:?}"),
    }
}

fn acquire_exclusive_lease(svc: &VolumeService, sess: u64, seq: u64, inode: u64) -> u64 {
    match vol_call(
        svc,
        sess,
        seq,
        VolumeRequest::AcquireLease {
            inode,
            mode: LeaseMode::Exclusive,
        },
    ) {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_blob(
    svc: &VolumeService,
    store: &dyn BlobStore,
    sess: u64,
    seq: u64,
    inode: u64,
    lease_epoch: u64,
    file_offset: u64,
    bytes: &[u8],
) -> BlobId {
    let (blob_id, _) = store.put_data(bytes).expect("put data blob");
    vol_call(
        svc,
        sess,
        seq,
        VolumeRequest::Publish {
            inode,
            lease_epoch,
            deltas: vec![ExtentDelta {
                file_offset,
                len: bytes.len() as u64,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: bytes.len() as u32,
                }),
            }],
            mtime_unix_ms: 1000,
            expected_base_versions: None,
        },
    );
    blob_id
}

fn http_post(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("HTTP status code");
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

fn wait_addr_file(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(s) = fs::read_to_string(path)
            && let Ok(addr) = s.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        assert!(Instant::now() < deadline, "addr file timed out: {path:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn volume_service_root_source_protects_extents_snapshots_and_unflushed_tails_over_tcp_and_unix() {
    let tmp = TempDir::new("e2e-tcp-unix");
    let store = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms() + 10_000_000));

    // Server 1 on TCP, Server 2 on Unix domain socket.
    let (svc1, srv1, addr1) = start_volume_server(
        tmp.join("wal1"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
    );
    let unix_path = tmp.join("vol2.sock");
    let (svc2, srv2, addr2) = start_volume_server(
        tmp.join("wal2"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Unix(unix_path.clone()),
    );
    assert!(
        addr2.starts_with("unix://"),
        "expected unix:// bound addr, got {addr2}"
    );

    // Volume 1: snapshot-pinned file, active committed file, ephemeral file, and unflushed tail.
    svc1.create_volume(1, default_vol_cfg()).unwrap();
    let (s1, _, _) = svc1
        .open_session(
            1,
            42,
            JobId {
                shard: 1,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();

    // 1a. Snapshot-pinned file (will be unlinked from live volume after snapshot).
    let f_snap = create_file(&svc1, s1, 1, "snap.bin");
    let ep_snap = acquire_exclusive_lease(&svc1, s1, 2, f_snap);
    let snap_data = publish_blob(
        &svc1,
        store.as_ref(),
        s1,
        3,
        f_snap,
        ep_snap,
        0,
        &vec![0x11u8; 4096],
    );
    vol_call(
        &svc1,
        0,
        0,
        VolumeRequest::SnapshotVolume {
            volume_id: 1,
            quiesce: false,
        },
    );
    vol_call(
        &svc1,
        s1,
        4,
        VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: "snap.bin".into(),
            is_dir: false,
        },
    );

    // 1b. Active committed file + ephemeral file (to be unlinked later).
    let f_active = create_file(&svc1, s1, 5, "active.bin");
    let ep_active = acquire_exclusive_lease(&svc1, s1, 6, f_active);
    let active_data = publish_blob(
        &svc1,
        store.as_ref(),
        s1,
        7,
        f_active,
        ep_active,
        0,
        &vec![0x22u8; 4096],
    );

    let f_ephemeral = create_file(&svc1, s1, 8, "ephemeral.bin");
    let ep_ephemeral = acquire_exclusive_lease(&svc1, s1, 9, f_ephemeral);
    let ephemeral_data = publish_blob(
        &svc1,
        store.as_ref(),
        s1,
        10,
        f_ephemeral,
        ep_ephemeral,
        0,
        &vec![0x33u8; 4096],
    );
    let committed_root_before = svc1.flush_volume(1).unwrap();

    // 1c. Unflushed tail blob on active.bin (NOT flushed to CoW tree yet -> direct Data root).
    let tail_data = publish_blob(
        &svc1,
        store.as_ref(),
        s1,
        11,
        f_active,
        ep_active,
        4096,
        &vec![0x44u8; 4096],
    );

    // Volume 2 (over Unix socket): committed extent + unflushed tail.
    svc2.create_volume(2, default_vol_cfg()).unwrap();
    let (s2, _, _) = svc2
        .open_session(
            2,
            42,
            JobId {
                shard: 2,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f_v2 = create_file(&svc2, s2, 1, "v2.bin");
    let ep_v2 = acquire_exclusive_lease(&svc2, s2, 2, f_v2);
    let v2_committed_data = publish_blob(
        &svc2,
        store.as_ref(),
        s2,
        3,
        f_v2,
        ep_v2,
        0,
        &vec![0x55u8; 4096],
    );
    let v2_root = svc2.flush_volume(2).unwrap();
    let v2_tail_data = publish_blob(
        &svc2,
        store.as_ref(),
        s2,
        4,
        f_v2,
        ep_v2,
        4096,
        &vec![0x66u8; 4096],
    );

    // Unrelated orphaned blobs in the shared BlobStore.
    let (orphan_data, _) = store.put_data(b"unrelated orphaned data blob").unwrap();
    let orphan_env = IndexEnvelope::new(
        IndexKind::Manifest,
        vec![orphan_data],
        b"orphan-meta".to_vec(),
    );
    let (orphan_index, _) = store.put_index(&orphan_env).unwrap();

    // Query roots via VolumeServiceRootSource across both TCP and Unix endpoints.
    let vol_src = Arc::new(VolumeServiceRootSource::new(
        vec![addr1.clone(), addr2.clone()],
        Duration::from_secs(5),
    ));
    let queried = vol_src.live_volume_roots().unwrap();
    assert!(
        queried.root_index_blobs.contains(&committed_root_before),
        "committed v1 root must be classified as root_index_blobs"
    );
    assert!(
        queried.root_index_blobs.contains(&v2_root),
        "committed v2 root must be classified as root_index_blobs"
    );
    assert!(
        queried.unflushed_tail_blobs.contains(&tail_data),
        "unflushed v1 tail must be classified as unflushed_tail_blobs"
    );
    assert!(
        queried.unflushed_tail_blobs.contains(&v2_tail_data),
        "unflushed v2 tail must be classified as unflushed_tail_blobs"
    );
    assert!(
        queried
            .root_index_blobs
            .iter()
            .all(|id| id.tag.class() == BlobClass::Index)
    );
    assert!(
        queried
            .unflushed_tail_blobs
            .iter()
            .all(|id| id.tag.class() == BlobClass::Data)
    );

    // Run GC: orphaned index + orphaned data must be swept; all live volume blobs must survive!
    let reg = Arc::new(ManifestRegistry::open_with_clock(tmp.join("reg"), clock.clone()).unwrap());
    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        vol_src,
        clock.clone(),
    )
    .unwrap();

    let report1 = gc.run_cycle().unwrap();
    assert!(
        report1.deleted_count >= 2,
        "expected at least orphan_index + orphan_data deleted: {report1:?}"
    );
    assert!(store.head(&orphan_data).unwrap().is_none());
    assert!(store.head(&orphan_index).unwrap().is_none());
    for (label, id) in [
        ("snap_data", snap_data),
        ("active_data", active_data),
        ("ephemeral_data", ephemeral_data),
        ("tail_data", tail_data),
        ("v2_committed_data", v2_committed_data),
        ("v2_tail_data", v2_tail_data),
        ("committed_root_before", committed_root_before),
        ("v2_root", v2_root),
    ] {
        assert!(
            store.head(&id).unwrap().is_some(),
            "{label} ({id:?}) must survive GC"
        );
    }

    // Now unlink ephemeral.bin on volume 1 and flush so ephemeral_data and the superseded
    // CoW root are no longer reachable from any live root or snapshot.
    vol_call(
        &svc1,
        s1,
        12,
        VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: "ephemeral.bin".into(),
            is_dir: false,
        },
    );
    let committed_root_after = svc1.flush_volume(1).unwrap();
    assert_ne!(committed_root_after, committed_root_before);

    // Advance clock past grace period and run GC again.
    clock.advance(5_000);
    let report2 = gc.run_cycle().unwrap();
    assert!(
        report2.deleted_count >= 2,
        "expected superseded root and unlinked ephemeral_data swept: {report2:?}"
    );
    assert!(
        store.head(&ephemeral_data).unwrap().is_none(),
        "unlinked ephemeral_data must be swept after flush + grace"
    );
    assert!(
        store.head(&committed_root_before).unwrap().is_none(),
        "superseded committed root must be swept after flush + grace"
    );

    // Snapshot-pinned data, active data, flushed tail data, and v2 blobs must still survive.
    for (label, id) in [
        ("snap_data", snap_data),
        ("active_data", active_data),
        ("tail_data", tail_data),
        ("v2_committed_data", v2_committed_data),
        ("v2_tail_data", v2_tail_data),
        ("committed_root_after", committed_root_after),
        ("v2_root", v2_root),
    ] {
        assert!(
            store.head(&id).unwrap().is_some(),
            "{label} ({id:?}) must still survive second GC cycle"
        );
    }

    drop(srv1);
    drop(srv2);
}

#[test]
fn volume_service_root_source_fail_closed_on_unreachable_cap_and_composite_failure() {
    let tmp = TempDir::new("fail-closed");
    let store = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms() + 10_000_000));
    let reg = Arc::new(ManifestRegistry::open_with_clock(tmp.join("reg"), clock.clone()).unwrap());

    let (svc1, srv1, addr1) = start_volume_server(
        tmp.join("wal1"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
    );
    let (svc2, srv2, addr2) = start_volume_server(
        tmp.join("wal2"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
    );

    // Populate server 1 with at least 2 roots (committed root + unflushed tail).
    svc1.create_volume(1, default_vol_cfg()).unwrap();
    let (s1, _, _) = svc1
        .open_session(
            1,
            42,
            JobId {
                shard: 1,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f1 = create_file(&svc1, s1, 1, "f1.bin");
    let ep1 = acquire_exclusive_lease(&svc1, s1, 2, f1);
    let _b1 = publish_blob(&svc1, store.as_ref(), s1, 3, f1, ep1, 0, &[0xA1u8; 4096]);
    let _r1 = svc1.flush_volume(1).unwrap();
    let _t1 = publish_blob(&svc1, store.as_ref(), s1, 4, f1, ep1, 4096, &[0xA2u8; 4096]);

    // Populate server 2 with a committed volume.
    svc2.create_volume(2, default_vol_cfg()).unwrap();
    let (s2, _, _) = svc2
        .open_session(
            2,
            42,
            JobId {
                shard: 2,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f2 = create_file(&svc2, s2, 1, "f2.bin");
    let ep2 = acquire_exclusive_lease(&svc2, s2, 2, f2);
    let _b2 = publish_blob(&svc2, store.as_ref(), s2, 3, f2, ep2, 0, &[0xB1u8; 4096]);
    let _r2 = svc2.flush_volume(2).unwrap();

    let (orphan, _) = store.put_data(b"fail-closed orphan").unwrap();

    // 1. Empty address list fails closed.
    let empty_src = VolumeServiceRootSource::new(Vec::new(), Duration::from_secs(5));
    assert!(matches!(
        empty_src.live_volume_roots(),
        Err(RegistryError::RootSource {
            source: "volumes",
            ..
        })
    ));

    // 2. max_total == 0 fails closed.
    let zero_cap =
        VolumeServiceRootSource::with_max_total(vec![addr1.clone()], Duration::from_secs(5), 0);
    assert!(matches!(
        zero_cap.live_volume_roots(),
        Err(RegistryError::RootSource {
            source: "volumes",
            ..
        })
    ));

    // 3. Cap exceeded (max_total = 1 when server 1 has 2 roots) fails closed and deletes zero blobs.
    let low_cap = Arc::new(VolumeServiceRootSource::with_max_total(
        vec![addr1.clone()],
        Duration::from_secs(5),
        1,
    ));
    let gc_low_cap = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        low_cap,
        clock.clone(),
    )
    .unwrap();
    assert!(matches!(
        gc_low_cap.run_cycle(),
        Err(RegistryError::RootSource {
            source: "volumes",
            ..
        })
    ));
    assert!(
        store.head(&orphan).unwrap().is_some(),
        "cap overflow must delete zero blobs"
    );

    // 4. CompositeVolumeRootSource fails closed when any underlying source fails.
    let failing_mem = Arc::new(InMemoryVolumeRootSource::new());
    failing_mem.set_error(Some("injected volume failure".into()));
    let composite = Arc::new(CompositeVolumeRootSource::new(vec![
        Arc::new(VolumeServiceRootSource::single(addr1.clone())),
        failing_mem,
    ]));
    let gc_composite = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        composite,
        clock.clone(),
    )
    .unwrap();
    assert!(matches!(
        gc_composite.run_cycle(),
        Err(RegistryError::RootSource {
            source: "volumes",
            ..
        })
    ));
    assert!(
        store.head(&orphan).unwrap().is_some(),
        "composite failure must delete zero blobs"
    );

    // 5. Multi-endpoint VolumeServiceRootSource fails closed when one server stops.
    drop(srv2);
    let multi_src = Arc::new(VolumeServiceRootSource::new(
        vec![addr1.clone(), addr2.clone()],
        Duration::from_secs(2),
    ));
    let gc_multi = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        multi_src,
        clock.clone(),
    )
    .unwrap();
    assert!(matches!(
        gc_multi.run_cycle(),
        Err(RegistryError::RootSource {
            source: "volumes",
            ..
        })
    ));
    assert!(
        store.head(&orphan).unwrap().is_some(),
        "partial volume outage must delete zero blobs"
    );

    // 6. Missing index blob referenced by a live volume root aborts mark with MarkAborted.
    let missing_root = svc1.flush_volume(1).unwrap();
    store.delete(&missing_root, None).unwrap();
    let gc_missing = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        Arc::new(VolumeServiceRootSource::single(addr1)),
        clock.clone(),
    )
    .unwrap();
    assert!(matches!(
        gc_missing.run_cycle(),
        Err(RegistryError::MarkAborted { .. })
    ));
    assert!(
        store.head(&orphan).unwrap().is_some(),
        "MarkAborted must delete zero blobs"
    );

    // 7. VolumeClient::connect_str input validation edge cases.
    assert!(matches!(
        VolumeClient::connect_str("", Duration::from_secs(1)),
        Err(VolumeError::InvalidArgument(_))
    ));
    assert!(matches!(
        VolumeClient::connect_str("unix://", Duration::from_secs(1)),
        Err(VolumeError::InvalidArgument(_))
    ));
    assert!(matches!(
        VolumeClient::connect_str("127.0.0.1:1", Duration::ZERO),
        Err(VolumeError::InvalidArgument(_))
    ));

    drop(srv1);
}

#[test]
fn registry_daemon_volume_addr_and_max_volume_roots_cli() {
    let tmp = TempDir::new("daemon-cli");
    let blob_dir = tmp.join("blobs");
    let state_dir = tmp.join("state");
    let addr_file = tmp.join("registry.addr");
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());

    // Verify invalid CLI args are rejected with exit code 2.
    let bad_status = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--max-volume-roots",
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn rvisor-infra-registry with bad args");
    assert_eq!(bad_status.code(), Some(2));

    // Start two volume servers: TCP + Unix socket.
    let (svc1, srv1, addr1) = start_volume_server(
        tmp.join("wal1"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
    );
    let unix_path = tmp.join("vol2.sock");
    let (svc2, srv2, addr2) = start_volume_server(
        tmp.join("wal2"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Unix(unix_path),
    );

    // Server 1: committed file + unflushed tail.
    svc1.create_volume(1, default_vol_cfg()).unwrap();
    let (s1, _, _) = svc1
        .open_session(
            1,
            42,
            JobId {
                shard: 1,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f1 = create_file(&svc1, s1, 1, "one.bin");
    let ep1 = acquire_exclusive_lease(&svc1, s1, 2, f1);
    let b1 = publish_blob(&svc1, store.as_ref(), s1, 3, f1, ep1, 0, &[0xC1u8; 4096]);
    let _r1 = svc1.flush_volume(1).unwrap();
    let b1_tail = publish_blob(&svc1, store.as_ref(), s1, 4, f1, ep1, 4096, &[0xC2u8; 4096]);

    // Server 2: committed file over Unix socket.
    svc2.create_volume(2, default_vol_cfg()).unwrap();
    let (s2, _, _) = svc2
        .open_session(
            2,
            42,
            JobId {
                shard: 2,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f2 = create_file(&svc2, s2, 1, "two.bin");
    let ep2 = acquire_exclusive_lease(&svc2, s2, 2, f2);
    let b2 = publish_blob(&svc2, store.as_ref(), s2, 3, f2, ep2, 0, &[0xD1u8; 4096]);
    let _r2 = svc2.flush_volume(2).unwrap();

    let (orphan, _) = store.put_data(b"daemon volume orphan").unwrap();

    // Wait past the tiny grace window (100 ms) so unrooted blobs are eligible for sweep.
    thread::sleep(Duration::from_millis(250));

    let _daemon = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--volume-addr",
                &addr1,
                "--volume-addr",
                &addr2,
                "--max-volume-roots",
                "128",
                "--freshness-ms",
                "10",
                "--max-commit-ms",
                "10",
                "--clock-slack-ms",
                "10",
                "--grace-ms",
                "100",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-registry"),
    ));
    let reg_addr = wait_addr_file(&addr_file);

    let (status, body) = http_post(reg_addr, "/v1/gc/run");
    assert_eq!(status, 200, "unexpected GC response: {body}");
    assert!(store.head(&b1).unwrap().is_some(), "v1 committed blob kept");
    assert!(
        store.head(&b1_tail).unwrap().is_some(),
        "v1 unflushed tail kept"
    );
    assert!(store.head(&b2).unwrap().is_some(), "v2 committed blob kept");
    assert!(
        store.head(&orphan).unwrap().is_none(),
        "unreferenced orphan swept"
    );

    // Unlink file on server 1 and flush; after grace, a second GC run sweeps b1 and b1_tail
    // while keeping b2.
    vol_call(
        &svc1,
        s1,
        5,
        VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: "one.bin".into(),
            is_dir: false,
        },
    );
    let _r1_after = svc1.flush_volume(1).unwrap();
    thread::sleep(Duration::from_millis(250));

    let (status2, body2) = http_post(reg_addr, "/v1/gc/run");
    assert_eq!(status2, 200, "unexpected GC response 2: {body2}");
    assert!(
        store.head(&b1).unwrap().is_none(),
        "unlinked v1 committed blob swept"
    );
    assert!(
        store.head(&b1_tail).unwrap().is_none(),
        "unlinked v1 tail blob swept"
    );
    assert!(store.head(&b2).unwrap().is_some(), "v2 blob still kept");

    // Shut down server 2 -> daemon GC must fail closed and delete zero blobs.
    drop(srv2);
    let (orphan2, _) = store.put_data(b"orphan while vol2 is down").unwrap();
    thread::sleep(Duration::from_millis(250));
    let (status3, body3) = http_post(reg_addr, "/v1/gc/run");
    assert_ne!(
        status3, 200,
        "GC must fail closed when a configured --volume-addr is down"
    );
    assert!(
        body3.contains("volumes") || body3.contains("QueryAllGcRoots"),
        "expected error body to name the volume root source, got: {body3}"
    );
    assert!(
        store.head(&orphan2).unwrap().is_some(),
        "fail-closed GC must delete zero blobs"
    );
    assert!(store.head(&b2).unwrap().is_some(), "v2 blob still kept");

    drop(srv1);
}

// ---------------------------------------------------------------------------
// Adversarial Fake RVVM Server (T1), B1 Atomic Multi-Page Walk, connect_str
// address forms, aggregate cap, and FamilyCollector volume-root tests
// ---------------------------------------------------------------------------

struct FakeVolumeServerGuard {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeVolumeServerGuard {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(TcpStream, &AtomicBool) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake volume server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on fake listener");
        let addr = listener.local_addr().expect("fake local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            let mut conn_threads = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let h = Arc::clone(&handler);
                        let s = Arc::clone(&stop_bg);
                        conn_threads.push(thread::spawn(move || h(stream, &s)));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for t in conn_threads {
                let _ = t.join();
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn addr_string(&self) -> String {
        self.addr.to_string()
    }
}

impl Drop for FakeVolumeServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_handshake(stream: &mut TcpStream) -> Option<u64> {
    let (hdr, msg) = VolumeMessage::read_from(stream).ok()??;
    match msg {
        VolumeMessage::Hello { .. } => {
            VolumeMessage::HelloAck {
                negotiated_version: VOLUME_PROTO_VERSION,
            }
            .write_to(stream, hdr.correlation_id)
            .ok()?;
            Some(hdr.correlation_id)
        }
        _ => None,
    }
}

fn make_gc_fixture(
    tmp: &TempDir,
    tag: &str,
    vol_roots: Arc<dyn VolumeRootSource>,
) -> (Arc<LocalDirStore>, GarbageCollector, BlobId) {
    let store = Arc::new(LocalDirStore::open(tmp.join(&format!("blobs-{tag}"))).unwrap());
    let (orphan, _) = store.put_data(format!("orphan-{tag}").as_bytes()).unwrap();
    let clock = Arc::new(ManualClock::new(now_ms().saturating_add(10_000_000)));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(tmp.join(&format!("reg-{tag}")), clock.clone()).unwrap(),
    );
    let gc = GarbageCollector::new(
        GcConfig {
            freshness_window_f_ms: 10,
            max_commit_time_ms: 10,
            clock_slack_ms: 10,
            grace_period_g_ms: 100,
            abort_on_missing_index: true,
            ..GcConfig::default()
        },
        registry,
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        vol_roots,
        clock,
    )
    .unwrap();
    (store, gc, orphan)
}

#[test]
fn adversarial_fake_volume_server_fail_closed_paths() {
    let tmp = TempDir::new("adv");

    // (a1) Timeout / never-reply: accepts connection, completes Hello, never replies to QueryAllGcRoots.
    {
        let srv = FakeVolumeServerGuard::spawn(|mut stream, stop| {
            if serve_handshake(&mut stream).is_none() {
                return;
            }
            let _ = VolumeMessage::read_from(&mut stream);
            // Hold the connection open without replying until test teardown.
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }
        });
        let timeout = Duration::from_millis(200);
        let src = Arc::new(VolumeServiceRootSource::new(
            vec![srv.addr_string()],
            timeout,
        ));
        let (store, gc, orphan) = make_gc_fixture(&tmp, "timeout", src);
        let start = Instant::now();
        let err = gc.run_cycle().expect_err("timeout must fail closed");
        let elapsed = start.elapsed();
        assert!(
            matches!(
                err,
                RegistryError::RootSource {
                    source: "volumes",
                    ..
                }
            ),
            "expected RootSource error, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "timeout must fire within bounded time, took {elapsed:?}"
        );
        assert!(
            store.head(&orphan).unwrap().is_some(),
            "timeout must delete zero blobs"
        );
    }

    // (a2) Whole-walk deadline against a slow trickling server (multiple pages each sleeping
    // slightly below the timeout so per-call timeouts alone would never fire).
    {
        let srv = FakeVolumeServerGuard::spawn(|mut stream, stop| {
            if serve_handshake(&mut stream).is_none() {
                return;
            }
            let mut next_byte = 1u8;
            while !stop.load(Ordering::Relaxed) {
                let Ok(Some((hdr, _msg))) = VolumeMessage::read_from(&mut stream) else {
                    break;
                };
                thread::sleep(Duration::from_millis(80));
                let mut raw = [0u8; BlobId::WIRE_LEN];
                raw[0] = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data).0;
                raw[1] = next_byte;
                next_byte = next_byte.saturating_add(1);
                let resp = VolumeResponse::AllGcRoots {
                    roots: vec![BlobId::from_bytes(raw)],
                    has_more: true,
                    root_set_epoch: 1,
                };
                if VolumeMessage::Response(Ok(resp))
                    .write_to(&mut stream, hdr.correlation_id)
                    .is_err()
                {
                    break;
                }
            }
        });
        let src = Arc::new(
            VolumeServiceRootSource::new(vec![srv.addr_string()], Duration::from_millis(220))
                .with_page_limit(1),
        );
        let (store, gc, orphan) = make_gc_fixture(&tmp, "trickle", src);
        let start = Instant::now();
        let err = gc
            .run_cycle()
            .expect_err("slow trickling server must hit whole-walk deadline");
        assert!(matches!(
            err,
            RegistryError::RootSource {
                source: "volumes",
                ..
            }
        ));
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "whole-walk deadline must bound total walk duration"
        );
        assert!(
            store.head(&orphan).unwrap().is_some(),
            "whole-walk timeout must delete zero blobs"
        );
    }

    // (b) Malformed BlobTag: reserved bits set (0x41 = bit 6 set + Sha256Leaf) AND algorithm 0 (0x00).
    for (label, bad_tag_byte) in [("reserved-bits", 0x41u8), ("alg-zero", 0x00u8)] {
        let srv = FakeVolumeServerGuard::spawn(move |mut stream, _| {
            if serve_handshake(&mut stream).is_none() {
                return;
            }
            if let Ok(Some((hdr, _))) = VolumeMessage::read_from(&mut stream) {
                let mut raw = [0xAAu8; BlobId::WIRE_LEN];
                raw[0] = bad_tag_byte;
                let resp = VolumeResponse::AllGcRoots {
                    roots: vec![BlobId::from_bytes(raw)],
                    has_more: false,
                    root_set_epoch: 1,
                };
                let _ = VolumeMessage::Response(Ok(resp)).write_to(&mut stream, hdr.correlation_id);
            }
        });
        let src = Arc::new(VolumeServiceRootSource::new(
            vec![srv.addr_string()],
            Duration::from_secs(2),
        ));
        let (store, gc, orphan) = make_gc_fixture(&tmp, label, src);
        let err = gc
            .run_cycle()
            .expect_err("malformed BlobTag must fail closed");
        assert!(
            matches!(
                err,
                RegistryError::RootSource {
                    source: "volumes",
                    ..
                }
            ),
            "expected RootSource for {label}, got {err:?}"
        );
        assert!(
            store.head(&orphan).unwrap().is_some(),
            "malformed BlobTag ({label}) must delete zero blobs"
        );
    }

    // (c) Protocol violations: non-ascending page order AND empty page with has_more=true.
    let valid_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data).0;
    let mut id_lo = [0u8; BlobId::WIRE_LEN];
    id_lo[0] = valid_tag;
    id_lo[1] = 0x10;
    let mut id_hi = [0u8; BlobId::WIRE_LEN];
    id_hi[0] = valid_tag;
    id_hi[1] = 0x20;
    let id_lo = BlobId::from_bytes(id_lo);
    let id_hi = BlobId::from_bytes(id_hi);

    let proto_cases: Vec<(&str, VolumeResponse)> = vec![
        (
            "non-ascending",
            VolumeResponse::AllGcRoots {
                roots: vec![id_hi, id_lo],
                has_more: false,
                root_set_epoch: 1,
            },
        ),
        (
            "empty-has-more",
            VolumeResponse::AllGcRoots {
                roots: vec![],
                has_more: true,
                root_set_epoch: 1,
            },
        ),
    ];
    for (label, bad_resp) in proto_cases {
        let srv = FakeVolumeServerGuard::spawn(move |mut stream, _| {
            if serve_handshake(&mut stream).is_none() {
                return;
            }
            if let Ok(Some((hdr, _))) = VolumeMessage::read_from(&mut stream) {
                let _ = VolumeMessage::Response(Ok(bad_resp.clone()))
                    .write_to(&mut stream, hdr.correlation_id);
            }
        });
        let src = Arc::new(VolumeServiceRootSource::new(
            vec![srv.addr_string()],
            Duration::from_secs(2),
        ));
        let (store, gc, orphan) = make_gc_fixture(&tmp, label, src);
        let err = gc
            .run_cycle()
            .expect_err("protocol violation must fail closed");
        assert!(
            matches!(
                err,
                RegistryError::RootSource {
                    source: "volumes",
                    ..
                }
            ),
            "expected RootSource for {label}, got {err:?}"
        );
        assert!(
            store.head(&orphan).unwrap().is_some(),
            "protocol violation ({label}) must delete zero blobs"
        );
    }

    // (d) Truncated frame / abrupt EOF mid-reply.
    {
        let srv = FakeVolumeServerGuard::spawn(move |mut stream, _| {
            if serve_handshake(&mut stream).is_none() {
                return;
            }
            if let Ok(Some((hdr, _))) = VolumeMessage::read_from(&mut stream) {
                let encoded = VolumeMessage::Response(Ok(VolumeResponse::AllGcRoots {
                    roots: vec![id_lo],
                    has_more: false,
                    root_set_epoch: 1,
                }))
                .encode_frame(hdr.correlation_id)
                .unwrap();
                // Write only half the frame and abruptly drop the socket.
                let _ = stream.write_all(&encoded[..encoded.len() / 2]);
                let _ = stream.flush();
            }
        });
        let src = Arc::new(VolumeServiceRootSource::new(
            vec![srv.addr_string()],
            Duration::from_secs(2),
        ));
        let (store, gc, orphan) = make_gc_fixture(&tmp, "truncated", src);
        let err = gc
            .run_cycle()
            .expect_err("truncated frame must fail closed");
        assert!(matches!(
            err,
            RegistryError::RootSource {
                source: "volumes",
                ..
            }
        ));
        assert!(
            store.head(&orphan).unwrap().is_some(),
            "truncated frame must delete zero blobs"
        );
    }
}

#[test]
fn multi_page_walk_and_concurrent_flush_mid_walk_atomic_b1() {
    let tmp = TempDir::new("b1");
    let store = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());
    let log = Arc::new(LocalWalVolumeLog::open(tmp.join("wal")).unwrap());
    let vol_clock = Arc::new(VolumeManualClock::new(1_700_000_000_000));
    let svc = Arc::new(
        VolumeService::open(
            Arc::clone(&store) as Arc<dyn BlobStore>,
            log,
            vol_clock,
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap(),
    );

    // Populate 2 volumes with multiple snapshots + unflushed tails (6+ distinct GC roots).
    let mut live_blobs = Vec::new();
    for vid in 1..=2u64 {
        svc.create_volume(vid, default_vol_cfg()).unwrap();
        let (sess, _, _) = svc
            .open_session(
                vid,
                42,
                JobId {
                    shard: vid as u16,
                    sequence: 1,
                },
                PlacementEpoch(1),
                vec![],
            )
            .unwrap();
        let f1 = create_file(&svc, sess, 1, "a.bin");
        let ep1 = acquire_exclusive_lease(&svc, sess, 2, f1);
        let b1 = publish_blob(
            &svc,
            store.as_ref(),
            sess,
            3,
            f1,
            ep1,
            0,
            &[vid as u8; 4096],
        );
        live_blobs.push(b1);
        let _ = vol_call(
            &svc,
            0,
            0,
            VolumeRequest::SnapshotVolume {
                volume_id: vid,
                quiesce: false,
            },
        );

        let b2 = publish_blob(
            &svc,
            store.as_ref(),
            sess,
            4,
            f1,
            ep1,
            4096,
            &[(vid as u8) + 10; 4096],
        );
        live_blobs.push(b2);
        let b3 = publish_blob(
            &svc,
            store.as_ref(),
            sess,
            5,
            f1,
            ep1,
            8192,
            &[(vid as u8) + 20; 4096],
        );
        live_blobs.push(b3);
    }
    let (orphan, _) = store.put_data(b"b1-multi-page-orphan").unwrap();

    // Test 1: Real multi-page walk (page_limit = 2 over 6+ roots) protects every root and sweeps orphan.
    let real_srv = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let multi_src = Arc::new(
        VolumeServiceRootSource::new(
            vec![real_srv.bound_addr().to_string()],
            Duration::from_secs(5),
        )
        .with_page_limit(2),
    );
    let roots_observed = multi_src.live_volume_roots().unwrap();
    let total_roots =
        roots_observed.root_index_blobs.len() + roots_observed.unflushed_tail_blobs.len();
    assert!(
        total_roots >= 6,
        "expected >= 6 roots across 3+ pages, got {total_roots}"
    );

    let clock = Arc::new(ManualClock::new(now_ms().saturating_add(10_000_000)));
    let registry =
        Arc::new(ManifestRegistry::open_with_clock(tmp.join("reg1"), clock.clone()).unwrap());
    let gc = GarbageCollector::new(
        GcConfig {
            freshness_window_f_ms: 10,
            max_commit_time_ms: 10,
            clock_slack_ms: 10,
            grace_period_g_ms: 100,
            abort_on_missing_index: true,
            ..GcConfig::default()
        },
        registry,
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        multi_src,
        clock.clone(),
    )
    .unwrap();
    let report = gc.run_cycle().unwrap();
    assert!(report.deleted_bytes >= 1);
    assert!(store.head(&orphan).unwrap().is_none(), "orphan swept");
    for b in &live_blobs {
        assert!(
            store.head(b).unwrap().is_some(),
            "live blob {b:?} must survive multi-page walk"
        );
    }
    drop(real_srv);

    // Test 2a: Controlled proxy triggers a REAL svc.flush_volume(1) right after page 1 is served.
    // The client observes root_set_epoch change on page 2, discards torn page 1, retries from
    // cursor = None, converges on the new epoch, and protects ALL live roots!
    let flushed_once = Arc::new(AtomicBool::new(false));
    let page1_count = Arc::new(AtomicUsize::new(0));
    let svc_proxy = Arc::clone(&svc);
    let flushed_once_bg = Arc::clone(&flushed_once);
    let page1_count_bg = Arc::clone(&page1_count);
    let epoch_before = svc.root_set_epoch();
    let proxy_once = FakeVolumeServerGuard::spawn(move |mut stream, _| {
        if serve_handshake(&mut stream).is_none() {
            return;
        }
        while let Ok(Some((hdr, msg))) = VolumeMessage::read_from(&mut stream) {
            let VolumeMessage::Request(env) = msg else {
                break;
            };
            let is_first_page = matches!(
                env.request,
                VolumeRequest::QueryAllGcRoots { cursor: None, .. }
            );
            if is_first_page {
                page1_count_bg.fetch_add(1, Ordering::Relaxed);
            }
            let resp = svc_proxy.execute(env).expect("proxy execute");
            if VolumeMessage::Response(Ok(resp))
                .write_to(&mut stream, hdr.correlation_id)
                .is_err()
            {
                break;
            }
            if is_first_page && !flushed_once_bg.swap(true, Ordering::AcqRel) {
                // Concurrent real flush between page 1 and page 2!
                let _ = svc_proxy.flush_volume(1).expect("concurrent flush_volume");
            }
        }
    });

    let retry_src = Arc::new(
        VolumeServiceRootSource::new(vec![proxy_once.addr_string()], Duration::from_secs(5))
            .with_page_limit(2)
            .with_max_retries(3),
    );
    let (orphan2, _) = store.put_data(b"b1-retry-orphan").unwrap();
    let registry2 =
        Arc::new(ManifestRegistry::open_with_clock(tmp.join("reg2"), clock.clone()).unwrap());
    let gc2 = GarbageCollector::new(
        GcConfig {
            freshness_window_f_ms: 10,
            max_commit_time_ms: 10,
            clock_slack_ms: 10,
            grace_period_g_ms: 100,
            abort_on_missing_index: true,
            ..GcConfig::default()
        },
        registry2,
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        retry_src,
        clock.clone(),
    )
    .unwrap();
    let report2 = gc2.run_cycle().unwrap();
    assert!(report2.deleted_bytes >= 1);
    assert!(svc.root_set_epoch() > epoch_before, "flush bumped epoch");
    assert_eq!(
        page1_count.load(Ordering::Relaxed),
        2,
        "client must have restarted from page 1 exactly once after mid-walk flush"
    );
    assert!(store.head(&orphan2).unwrap().is_none(), "orphan2 swept");
    for b in &live_blobs {
        assert!(
            store.head(b).unwrap().is_some(),
            "live blob {b:?} must survive concurrent mid-walk flush"
        );
    }
    drop(proxy_once);

    // Test 2b: Persistent epoch churn on every page 2 -> client exhausts max_retries and FAILS
    // CLOSED with RegistryError::RootSource, deleting ZERO blobs!
    let svc_churn = Arc::clone(&svc);
    let proxy_churn = FakeVolumeServerGuard::spawn(move |mut stream, _| {
        if serve_handshake(&mut stream).is_none() {
            return;
        }
        let mut fake_bump = 0u64;
        while let Ok(Some((hdr, msg))) = VolumeMessage::read_from(&mut stream) {
            let VolumeMessage::Request(env) = msg else {
                break;
            };
            let is_subsequent_page = matches!(
                env.request,
                VolumeRequest::QueryAllGcRoots {
                    cursor: Some(_),
                    ..
                }
            );
            let mut resp = svc_churn.execute(env).expect("proxy execute");
            if is_subsequent_page
                && let VolumeResponse::AllGcRoots {
                    ref mut root_set_epoch,
                    ..
                } = resp
            {
                fake_bump += 1;
                *root_set_epoch = root_set_epoch.saturating_add(fake_bump);
            }
            if VolumeMessage::Response(Ok(resp))
                .write_to(&mut stream, hdr.correlation_id)
                .is_err()
            {
                break;
            }
        }
    });

    let (orphan3, _) = store.put_data(b"b1-churn-orphan").unwrap();
    let churn_src = Arc::new(
        VolumeServiceRootSource::new(vec![proxy_churn.addr_string()], Duration::from_secs(5))
            .with_page_limit(2)
            .with_max_retries(2),
    );
    let registry3 =
        Arc::new(ManifestRegistry::open_with_clock(tmp.join("reg3"), clock.clone()).unwrap());
    let gc3 = GarbageCollector::new(
        GcConfig {
            freshness_window_f_ms: 10,
            max_commit_time_ms: 10,
            clock_slack_ms: 10,
            grace_period_g_ms: 100,
            abort_on_missing_index: true,
            ..GcConfig::default()
        },
        registry3,
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        churn_src,
        clock,
    )
    .unwrap();
    let err = gc3
        .run_cycle()
        .expect_err("persistent epoch churn must fail closed");
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "volumes",
                ..
            }
        ),
        "expected RootSource on persistent epoch churn, got {err:?}"
    );
    assert!(
        err.to_string().contains("root_set_epoch"),
        "error should mention root_set_epoch, got: {err}"
    );
    assert!(
        store.head(&orphan3).unwrap().is_some(),
        "fail-closed epoch churn must delete zero blobs"
    );
    drop(proxy_churn);
}

#[test]
fn connect_str_unix_single_slash_ipv6_and_aggregate_max_total() {
    let tmp = TempDir::new("addr");
    let store = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());

    // 1. unix:/path (single-slash form) connects to a real Unix volume server.
    let sock_path = tmp.join("v1.sock");
    let (svc1, srv1, _addr1) = start_volume_server(
        tmp.join("wal1"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Unix(sock_path.clone()),
    );
    svc1.create_volume(1, default_vol_cfg()).unwrap();
    let (s1, _, _) = svc1
        .open_session(
            1,
            42,
            JobId {
                shard: 1,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f1 = create_file(&svc1, s1, 1, "u.bin");
    let ep1 = acquire_exclusive_lease(&svc1, s1, 2, f1);
    let _b1 = publish_blob(&svc1, store.as_ref(), s1, 3, f1, ep1, 0, &[0x11u8; 4096]);
    let _r1 = svc1.flush_volume(1).unwrap();
    let _t1 = publish_blob(&svc1, store.as_ref(), s1, 4, f1, ep1, 4096, &[0x12u8; 4096]);

    let single_slash = format!("unix:{}", sock_path.display());
    let mut client = VolumeClient::connect_str(&single_slash, Duration::from_secs(2))
        .expect("connect_str unix:/path");
    client.handshake().unwrap();
    let roots1 = client.query_all_gc_roots(64).unwrap();
    assert_eq!(roots1.len(), 2, "expected committed root + unflushed tail");

    // 2. [::1]:port IPv6 loopback connect (skip bind gracefully if IPv6 loopback unavailable).
    if let Ok(v6_listener) = TcpListener::bind("[::1]:0") {
        drop(v6_listener);
        let (svc_v6, srv_v6, addr_v6) = start_volume_server(
            tmp.join("wal-v6"),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            ListenEndpoint::Tcp("[::1]:0".into()),
        );
        svc_v6.create_volume(9, default_vol_cfg()).unwrap();
        let mut c6 = VolumeClient::connect_str(&addr_v6, Duration::from_secs(2))
            .expect("connect_str [::1]:port");
        c6.handshake().unwrap();
        let _ = c6.query_all_gc_roots(16).unwrap();
        drop(srv_v6);
    }

    // 3. Aggregate max_total cap across two servers: server 1 has 2 roots, server 2 has 2 roots.
    // Aggregate cap of 3 must fail closed even though each server alone is <= 3!
    let (svc2, srv2, addr2) = start_volume_server(
        tmp.join("wal2"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
    );
    svc2.create_volume(2, default_vol_cfg()).unwrap();
    let (s2, _, _) = svc2
        .open_session(
            2,
            42,
            JobId {
                shard: 2,
                sequence: 1,
            },
            PlacementEpoch(1),
            vec![],
        )
        .unwrap();
    let f2 = create_file(&svc2, s2, 1, "t.bin");
    let ep2 = acquire_exclusive_lease(&svc2, s2, 2, f2);
    let _b2 = publish_blob(&svc2, store.as_ref(), s2, 3, f2, ep2, 0, &[0x21u8; 4096]);
    let _r2 = svc2.flush_volume(2).unwrap();
    let _t2 = publish_blob(&svc2, store.as_ref(), s2, 4, f2, ep2, 4096, &[0x22u8; 4096]);

    let agg_src_too_low = VolumeServiceRootSource::with_max_total(
        vec![single_slash.clone(), addr2.clone()],
        Duration::from_secs(5),
        3,
    );
    assert!(
        matches!(
            agg_src_too_low.live_volume_roots(),
            Err(RegistryError::RootSource {
                source: "volumes",
                ..
            })
        ),
        "aggregate cap 3 across 2+2 roots must fail closed"
    );

    let agg_src_ok = VolumeServiceRootSource::with_max_total(
        vec![single_slash, addr2],
        Duration::from_secs(5),
        4,
    );
    let agg_roots = agg_src_ok.live_volume_roots().unwrap();
    assert_eq!(
        agg_roots.root_index_blobs.len() + agg_roots.unflushed_tail_blobs.len(),
        4
    );

    drop(srv2);
    drop(srv1);
}

#[test]
fn family_collector_with_volume_roots_protects_phase_a_and_phase_b() {
    let tmp = TempDir::new("fam-vol");
    let arena = Arc::new(FamilyArenaStore::open(tmp.join("arena")).unwrap());
    let shared = arena.shared_store();
    let clock = Arc::new(ManualClock::new(now_ms()));
    let families =
        Arc::new(FamilyRegistry::open_or_create(tmp.join("state"), clock.clone()).unwrap());

    // Phase A: Dead family whose arena holds a blob referenced by a live volume root index in the
    // shared store MUST NOT be purged!
    let dead_fid = families.create_family(None);
    let dead_store = arena.family_store(dead_fid).unwrap();
    let (vol_referenced_in_dead_fam, _) =
        dead_store.put_data(b"volume-extent-in-dead-fam").unwrap();
    let (dead_snap_blob, _) = dead_store.put_data(b"dead-family-snap").unwrap();
    let dead_snap_env = IndexEnvelope::new(IndexKind::Manifest, vec![dead_snap_blob], Vec::new());
    let (dead_snap_root, _) = dead_store.put_index(&dead_snap_env).unwrap();

    // Register and expire the snapshot in `dead_fid`.
    families
        .register_leased_snapshot(dead_snap_root, Some(dead_fid), 10_000, 100)
        .unwrap();
    assert!(families.drop_snapshot(&dead_snap_root));

    // Volume root index in shared store pointing to `vol_referenced_in_dead_fam`.
    let vol_index_env = IndexEnvelope::new(
        IndexKind::Manifest,
        vec![vol_referenced_in_dead_fam],
        Vec::new(),
    );
    let (vol_root_index, _) = shared.put_index(&vol_index_env).unwrap();

    // Phase B: Live family with one live snapshot, one dead snapshot (above dead_share_threshold),
    // and one extra blob referenced directly as a volume unflushed tail.
    let live_fid = families.create_family(None);
    let live_store = arena.family_store(live_fid).unwrap();
    let (live_data, _) = live_store.put_data(b"live-family-survivor").unwrap();
    let live_env = IndexEnvelope::new(IndexKind::Manifest, vec![live_data], Vec::new());
    let (live_root, _) = live_store.put_index(&live_env).unwrap();
    families
        .register_leased_snapshot(live_root, Some(live_fid), 10_000_000, 100)
        .unwrap();

    let (dead_data_in_live_fam, _) = live_store.put_data(&[0xEEu8; 4096]).unwrap();
    let dead_env2 =
        IndexEnvelope::new(IndexKind::Manifest, vec![dead_data_in_live_fam], Vec::new());
    let (dead_root2, _) = live_store.put_index(&dead_env2).unwrap();
    families
        .register_leased_snapshot(dead_root2, Some(live_fid), 10_000, 4096)
        .unwrap();
    assert!(families.drop_snapshot(&dead_root2));

    let (vol_tail_in_live_fam, _) = live_store.put_data(b"volume-tail-in-live-fam").unwrap();

    // Advance clock past grace period (500 ms).
    clock.advance(5_000);

    let vol_roots_src = Arc::new(InMemoryVolumeRootSource::new());
    vol_roots_src.set_roots(VolumeRoots {
        root_index_blobs: vec![vol_root_index],
        unflushed_tail_blobs: vec![vol_tail_in_live_fam],
    });

    let collector = FamilyCollector::new(
        Arc::clone(&families),
        Arc::clone(&arena),
        clock.clone(),
        500,
        0.10,
    )
    .unwrap()
    .with_volume_roots(Arc::clone(&vol_roots_src) as Arc<dyn VolumeRootSource>);

    let report = collector.collect_direct().unwrap();
    assert_eq!(
        report.dead_families_purged, 0,
        "Phase A must NOT purge dead family pinned by volume root index"
    );
    assert!(
        dead_store
            .head(&vol_referenced_in_dead_fam)
            .unwrap()
            .is_some(),
        "volume-referenced blob in dead family must survive Phase A"
    );
    assert!(
        live_store.head(&vol_tail_in_live_fam).unwrap().is_some(),
        "volume tail blob in live family must survive Phase B sweep"
    );
    assert!(
        live_store.head(&live_data).unwrap().is_some(),
        "live snapshot data must survive Phase B"
    );
    assert!(
        live_store.head(&dead_data_in_live_fam).unwrap().is_none(),
        "unreferenced dead snapshot data in live family must be swept"
    );

    // Fail-closed: if volume root source fails, FamilyCollector must error and purge zero families.
    let failing_src = Arc::new(VolumeServiceRootSource::new(
        vec!["127.0.0.1:1".into()],
        Duration::from_millis(200),
    ));
    let failing_collector = FamilyCollector::new(
        Arc::clone(&families),
        Arc::clone(&arena),
        clock.clone(),
        500,
        0.10,
    )
    .unwrap()
    .with_volume_roots(failing_src);
    assert!(matches!(
        failing_collector.collect_direct(),
        Err(RegistryError::RootSource {
            source: "volumes",
            ..
        })
    ));

    // Once volume drops the reference, Phase A purges the dead family cleanly!
    vol_roots_src.set_roots(VolumeRoots::default());
    let report2 = collector.collect_direct().unwrap();
    assert_eq!(report2.dead_families_purged, 1);
    assert!(!arena.family_dir(dead_fid).exists());
}
