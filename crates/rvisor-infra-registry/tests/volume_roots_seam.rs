#![forbid(unsafe_code)]

//! End-to-end integration tests for [`VolumeServiceRootSource`], [`CompositeVolumeRootSource`],
//! and the `rvisor-infra-registry --volume-addr` / `--max-volume-roots` CLI flags (`B:F13`).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobClass, BlobId, BlobSlice, BlobStore, IndexEnvelope, IndexKind, LocalDirStore,
};
use rvisor_infra_registry::{
    CompositeVolumeRootSource, GarbageCollector, GcConfig, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, ManifestRegistry, ManualClock, RegistryError, VolumeRootSource,
    VolumeServiceRootSource,
};
use rvisor_infra_volume::{
    ExtentBacking, ExtentDelta, LeaseMode, ListenEndpoint, LocalWalVolumeLog,
    ManualClock as VolumeManualClock, ROOT_INODE, VolumeClient, VolumeConfig, VolumeError,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeServer, VolumeServerHandle,
    VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-reg-vol-roots-{tag}-{}-{n}",
            std::process::id()
        ));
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
    let (status3, _body3) = http_post(reg_addr, "/v1/gc/run");
    assert_ne!(
        status3, 200,
        "GC must fail closed when a configured --volume-addr is down"
    );
    assert!(
        store.head(&orphan2).unwrap().is_some(),
        "fail-closed GC must delete zero blobs"
    );
    assert!(store.head(&b2).unwrap().is_some(), "v2 blob still kept");

    drop(srv1);
}
