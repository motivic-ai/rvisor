#![forbid(unsafe_code)]

//! End-to-end cross-crate and real-process seam tests connecting:
//! - Real `rvisor-infra-volume` binary (`Stdio::null()` stdin, default `--listen`, `listening=`)
//! - `rvisor-worker-pager::PagerDaemon` + `SocketVolumeRelayBackend` + `PagerClient`
//! - `rvisor-warden-volume::SharedVolumeMount` + `RelayVolumeTransport`
//! - Minimal `VolumeLog` adapter without `advance_term_for_test` + `VolumeError::NotLeader` wire code.

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobClass, BlobId, LocalDirStore};
use rvisor_infra_volume::{
    LocalWalVolumeLog, LogEntry, ROOT_INODE, VolumeClient, VolumeConfig, VolumeError, VolumeLog,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};
use rvisor_ring::MemfdRegion;
use rvisor_warden_volume::{
    BlobReader, BlobUploader, ExtentConflictPolicy, FileKind, LockKind, LockResult, MountConfig,
    OpenFlags, RelayVolumeTransport, SharedVolumeMount, VolumeClientError, wire_code,
};
use rvisor_worker_pager::{
    PagerClient, PagerConfig, PagerDaemon, SandboxRegistration, SocketVolumeRelayBackend,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vol-relay-seam-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Bridges `rvisor-warden-volume` extent blob reads/writes onto `rvisor-worker-pager::PagerClient`.
struct PagerBlobBridge {
    client: Arc<Mutex<PagerClient>>,
}

impl BlobUploader for PagerBlobBridge {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let memfd = MemfdRegion::create("vol-ext", bytes.len().max(4096))
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        memfd
            .write_at(0, bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let (blob_id, _meta) = client
            .put_memfd(BlobClass::Data, &memfd, 0, bytes.len() as u64)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok((blob_id, 0, bytes.len() as u32))
    }
}

impl BlobReader for PagerBlobBridge {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let resolved = client
            .resolve_blob(*blob, u64::from(offset), u64::from(len))
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        let mut buf = vec![0u8; len as usize];
        resolved
            .file
            .read_exact_at(&mut buf, u64::from(offset))
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok(buf)
    }
}

#[test]
fn warden_volume_mount_through_pager_relay_to_real_volume_process() {
    let tmp = TempDir::new("e2e");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("vol-state");
    let cache_dir = tmp.path().join("pager-cache");
    let addr_file = tmp.path().join("volume.addr");
    let pager_sock = tmp.path().join("pager.sock");
    fs::create_dir_all(&blob_dir).unwrap();

    // 1. Spawn the REAL `rvisor-infra-volume` binary with default `--listen` and `Stdio::null()`.
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child = Command::new(bin)
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-volume");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must start with listening=");
    let vol_addr: SocketAddr = announced.parse().expect("valid SocketAddr");
    assert_eq!(
        fs::read_to_string(&addr_file).unwrap().trim(),
        vol_addr.to_string()
    );
    assert!(guard.0.try_wait().unwrap().is_none());

    // Create volume 42 using direct VolumeClient against the running process.
    let volume_id = 42u64;
    let mut admin_vol = VolumeClient::connect_tcp(vol_addr).unwrap();
    let create_resp = admin_vol
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id,
                config: VolumeConfig {
                    tenant_id: 5,
                    ..VolumeConfig::default()
                },
            },
        )
        .unwrap();
    assert!(matches!(create_resp, VolumeResponse::VolumeCreated { .. }));

    // 2. Start PagerDaemon wired with SocketVolumeRelayBackend pointing at the real volume process!
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let pager = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
        .unwrap()
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr.to_string()).unwrap(),
        ));
    let job1 = JobId::new(1, 101);
    let job2 = JobId::new(1, 102);
    pager
        .register_sandbox(
            SandboxRegistration::new(job1, 5, PlacementEpoch(1))
                .with_volume_allowlist(vec![volume_id]),
        )
        .unwrap();
    pager
        .register_sandbox(
            SandboxRegistration::new(job2, 5, PlacementEpoch(1))
                .with_volume_allowlist(vec![volume_id]),
        )
        .unwrap();
    pager.bind_unix(&pager_sock).unwrap();

    // 3. Mount volume 42 in Sandbox 1 through SharedVolumeMount -> RelayVolumeTransport ->
    //    PagerClient -> PagerDaemon -> SocketVolumeRelayBackend -> real rvisor-infra-volume!
    let client1 = Arc::new(Mutex::new(
        PagerClient::connect_unix(job1, &pager_sock).unwrap(),
    ));
    let c1_tx = Arc::clone(&client1);
    let transport1 = RelayVolumeTransport::new(volume_id, move |vid, seq, frame| {
        let mut c = c1_tx.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vid, seq, frame)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
    });
    assert_eq!(
        transport1.handshake().unwrap(),
        rvisor_infra_volume::VOLUME_PROTO_VERSION
    );
    let blobs1 = Arc::new(PagerBlobBridge {
        client: Arc::clone(&client1),
    });

    let mount1 = SharedVolumeMount::mount(
        MountConfig::new(volume_id, job1, PlacementEpoch(1)),
        transport1,
        Arc::clone(&blobs1),
        blobs1,
    )
    .unwrap();

    // Create, lock, write 8 KiB, unlock, and close (publishing data blobs via pager!).
    let attr = mount1.create(ROOT_INODE, "hello.txt", 0o644, 0, 0).unwrap();
    let handle1 = mount1.open(attr.inode, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(
        mount1
            .lock(attr.inode, 1, LockKind::Exclusive, 0, 8192)
            .unwrap(),
        LockResult::Acquired
    );
    let data: Vec<u8> = (0..8192u32).map(|i| ((i * 17) & 0xff) as u8).collect();
    assert_eq!(mount1.write(handle1, 0, &data).unwrap(), data.len());
    mount1.unlock(attr.inode, 1, 0, 8192).unwrap();
    mount1.close(handle1).unwrap();

    // 4. Mount volume 42 in Sandbox 2 and read back the exact bytes published by Sandbox 1!
    let client2 = Arc::new(Mutex::new(
        PagerClient::connect_unix(job2, &pager_sock).unwrap(),
    ));
    let c2_tx = Arc::clone(&client2);
    let transport2 = RelayVolumeTransport::new(volume_id, move |vid, seq, frame| {
        let mut c = c2_tx.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vid, seq, frame)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
    });
    let blobs2 = Arc::new(PagerBlobBridge {
        client: Arc::clone(&client2),
    });
    let mount2 = SharedVolumeMount::mount(
        MountConfig::new(volume_id, job2, PlacementEpoch(1)),
        transport2,
        Arc::clone(&blobs2),
        blobs2,
    )
    .unwrap();

    let looked = mount2.lookup(ROOT_INODE, "hello.txt").unwrap();
    assert_eq!(looked.size, data.len() as u64);
    let handle2 = mount2.open(looked.inode, OpenFlags::READ_ONLY).unwrap();
    let read_back = mount2.read(handle2, 0, data.len()).unwrap();
    assert_eq!(read_back, data);
    mount2.close(handle2).unwrap();

    // 5. Security regression: Sandbox 2 attempting to use Sandbox 1's live `session_id` or call
    //    admin `CreateVolume` through the pager relay MUST be rejected with Unauthorized!
    let sid1 = mount1.session_info().session_id;
    let hijack_frame =
        rvisor_warden_volume::VolumeMessage::Request(rvisor_warden_volume::VolumeRequestEnvelope {
            session_id: sid1,
            seq: 999,
            request: rvisor_warden_volume::VolumeRequest::Unlink {
                parent: ROOT_INODE,
                name: "hello.txt".into(),
                is_dir: false,
            },
        })
        .encode_frame(777)
        .unwrap();
    let mut c2 = client2.lock().unwrap_or_else(|e| e.into_inner());
    assert!(matches!(
        c2.volume_relay_call(volume_id, 999, &hijack_frame),
        Err(rvisor_worker_pager::PagerError::Unauthorized(_))
    ));
    let admin_create_frame = rvisor_infra_volume::VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 0,
        seq: 1000,
        request: VolumeRequest::CreateVolume {
            volume_id: 9999,
            config: VolumeConfig::default(),
        },
    })
    .encode_frame(778)
    .unwrap();
    assert!(matches!(
        c2.volume_relay_call(volume_id, 1000, &admin_create_frame),
        Err(rvisor_worker_pager::PagerError::Unauthorized(_))
    ));
    drop(c2);

    pager.shutdown();
}

#[test]
fn warden_volume_rename_through_pager_relay_to_real_volume_process() {
    let tmp = TempDir::new("e2e-rename");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("vol-state");
    let cache_dir = tmp.path().join("pager-cache");
    let addr_file = tmp.path().join("volume.addr");
    let pager_sock = tmp.path().join("pager.sock");
    fs::create_dir_all(&blob_dir).unwrap();

    // 1. Spawn the REAL `rvisor-infra-volume` binary.
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child = Command::new(bin)
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-volume");

    let stdout = child.stdout.take().expect("piped stdout");
    let _guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must start with listening=");
    let vol_addr: SocketAddr = announced.parse().expect("valid SocketAddr");

    let volume_id = 43u64;
    let mut admin_vol = VolumeClient::connect_tcp(vol_addr).unwrap();
    let create_resp = admin_vol
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id,
                config: VolumeConfig {
                    tenant_id: 5,
                    ..VolumeConfig::default()
                },
            },
        )
        .unwrap();
    assert!(matches!(create_resp, VolumeResponse::VolumeCreated { .. }));

    // 2. Start PagerDaemon wired with SocketVolumeRelayBackend -> real volume process.
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let pager = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
        .unwrap()
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr.to_string()).unwrap(),
        ));
    let job1 = JobId::new(1, 201);
    let job2 = JobId::new(1, 202);
    for job in [job1, job2] {
        pager
            .register_sandbox(
                SandboxRegistration::new(job, 5, PlacementEpoch(1))
                    .with_volume_allowlist(vec![volume_id]),
            )
            .unwrap();
    }
    pager.bind_unix(&pager_sock).unwrap();

    let make_mount = |job: JobId| {
        let client = Arc::new(Mutex::new(
            PagerClient::connect_unix(job, &pager_sock).unwrap(),
        ));
        let c_tx = Arc::clone(&client);
        let transport = RelayVolumeTransport::new(volume_id, move |vid, seq, frame| {
            let mut c = c_tx.lock().unwrap_or_else(|e| e.into_inner());
            c.volume_relay_call(vid, seq, frame)
                .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
        });
        assert_eq!(
            transport.handshake().unwrap(),
            rvisor_warden_volume::VOLUME_PROTO_VERSION
        );
        let blobs = Arc::new(PagerBlobBridge { client });
        SharedVolumeMount::mount(
            MountConfig::new(volume_id, job, PlacementEpoch(1)),
            transport,
            Arc::clone(&blobs),
            blobs,
        )
        .unwrap()
    };

    let mount1 = make_mount(job1);
    let mount2 = make_mount(job2);

    // Case 1: Rename a file within the same directory.
    let f1 = mount1.create(ROOT_INODE, "a.txt", 0o644, 0, 0).unwrap();
    let h = mount1.open(f1.inode, OpenFlags::READ_WRITE).unwrap();
    mount1.write(h, 0, b"hello-same-dir").unwrap();
    mount1.close(h).unwrap();

    let moved1 = mount1
        .rename(ROOT_INODE, "a.txt", ROOT_INODE, "b.txt")
        .unwrap();
    assert_eq!(moved1.inode, f1.inode);
    assert_eq!(moved1.parent, ROOT_INODE);
    assert_eq!(moved1.kind, FileKind::Regular);
    assert_eq!(moved1.size, b"hello-same-dir".len() as u64);

    let m2_b = mount2.lookup(ROOT_INODE, "b.txt").unwrap();
    assert_eq!(m2_b.inode, f1.inode);
    assert_eq!(m2_b.parent, ROOT_INODE);
    assert!(matches!(
        mount2.lookup(ROOT_INODE, "a.txt"),
        Err(VolumeClientError::NotFound(_))
    ));

    // Case 2: Rename a file across directories.
    let dir_a = mount1.mkdir(ROOT_INODE, "dir_a", 0o755, 0, 0).unwrap();
    let dir_b = mount1.mkdir(ROOT_INODE, "dir_b", 0o755, 0, 0).unwrap();
    let cross = mount1
        .create(dir_a.inode, "cross.txt", 0o644, 0, 0)
        .unwrap();
    let moved2 = mount1
        .rename(dir_a.inode, "cross.txt", dir_b.inode, "cross_moved.txt")
        .unwrap();
    assert_eq!(moved2.inode, cross.inode);
    assert_eq!(moved2.parent, dir_b.inode);
    assert_eq!(moved2.kind, FileKind::Regular);

    let m2_cross = mount2.lookup(dir_b.inode, "cross_moved.txt").unwrap();
    assert_eq!(m2_cross.inode, cross.inode);
    assert_eq!(m2_cross.parent, dir_b.inode);
    assert!(matches!(
        mount2.lookup(dir_a.inode, "cross.txt"),
        Err(VolumeClientError::NotFound(_))
    ));

    // Case 3: Rename a file onto an existing file (destination replaced).
    let src_rep = mount1
        .create(ROOT_INODE, "src_rep.txt", 0o644, 0, 0)
        .unwrap();
    let hs = mount1.open(src_rep.inode, OpenFlags::READ_WRITE).unwrap();
    mount1.write(hs, 0, b"replacement-bytes").unwrap();
    mount1.close(hs).unwrap();

    let dst_rep = mount1
        .create(ROOT_INODE, "dst_rep.txt", 0o644, 0, 0)
        .unwrap();
    let hd = mount1.open(dst_rep.inode, OpenFlags::READ_WRITE).unwrap();
    mount1.write(hd, 0, b"old").unwrap();
    mount1.close(hd).unwrap();

    let moved3 = mount1
        .rename(ROOT_INODE, "src_rep.txt", ROOT_INODE, "dst_rep.txt")
        .unwrap();
    assert_eq!(moved3.inode, src_rep.inode);
    assert_eq!(moved3.parent, ROOT_INODE);
    assert_eq!(moved3.size, b"replacement-bytes".len() as u64);

    let m2_rep = mount2.lookup(ROOT_INODE, "dst_rep.txt").unwrap();
    assert_eq!(m2_rep.inode, src_rep.inode);
    assert_eq!(m2_rep.parent, ROOT_INODE);
    let hr = mount2.open(m2_rep.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount2.read(hr, 0, b"replacement-bytes".len()).unwrap(),
        b"replacement-bytes"
    );
    mount2.close(hr).unwrap();
    assert!(matches!(
        mount2.lookup(ROOT_INODE, "src_rep.txt"),
        Err(VolumeClientError::NotFound(_))
    ));

    // Case 4: Rename a directory across directories.
    let sub_dir = mount1.mkdir(dir_a.inode, "sub_dir", 0o755, 0, 0).unwrap();
    let inside = mount1
        .create(sub_dir.inode, "inside.txt", 0o644, 0, 0)
        .unwrap();
    let moved4 = mount1
        .rename(dir_a.inode, "sub_dir", dir_b.inode, "sub_moved")
        .unwrap();
    assert_eq!(moved4.inode, sub_dir.inode);
    assert_eq!(moved4.parent, dir_b.inode);
    assert_eq!(moved4.kind, FileKind::Directory);

    let m2_sub = mount2.lookup(dir_b.inode, "sub_moved").unwrap();
    assert_eq!(m2_sub.inode, sub_dir.inode);
    assert_eq!(m2_sub.parent, dir_b.inode);
    let m2_inside = mount2.lookup(sub_dir.inode, "inside.txt").unwrap();
    assert_eq!(m2_inside.inode, inside.inode);
    assert!(matches!(
        mount2.lookup(dir_a.inode, "sub_dir"),
        Err(VolumeClientError::NotFound(_))
    ));

    // Case 5: Rename onto itself (no-op path).
    let moved5 = mount1
        .rename(
            dir_b.inode,
            "cross_moved.txt",
            dir_b.inode,
            "cross_moved.txt",
        )
        .unwrap();
    assert_eq!(moved5.inode, cross.inode);
    assert_eq!(moved5.parent, dir_b.inode);
    let m2_self = mount2.lookup(dir_b.inode, "cross_moved.txt").unwrap();
    assert_eq!(m2_self.inode, cross.inode);
    assert_eq!(m2_self.parent, dir_b.inode);

    // Case 6: Rename of a missing name returns NotFound without panicking.
    let missing_err = mount1.rename(ROOT_INODE, "no_such_file.txt", ROOT_INODE, "never.txt");
    assert!(matches!(missing_err, Err(VolumeClientError::NotFound(_))));
    assert!(matches!(
        mount2.lookup(ROOT_INODE, "never.txt"),
        Err(VolumeClientError::NotFound(_))
    ));

    pager.shutdown();
}

#[test]
fn warden_volume_rename_edge_cases_through_pager_relay_to_real_volume_process() {
    let tmp = TempDir::new("e2e-rename-edges");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("vol-state");
    let cache_dir = tmp.path().join("pager-cache");
    let addr_file = tmp.path().join("volume.addr");
    let pager_sock = tmp.path().join("pager.sock");
    fs::create_dir_all(&blob_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child = Command::new(bin)
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-volume");

    let stdout = child.stdout.take().expect("piped stdout");
    let _guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must start with listening=");
    let vol_addr: SocketAddr = announced.parse().expect("valid SocketAddr");

    let volume_id = 44u64;
    let mut admin_vol = VolumeClient::connect_tcp(vol_addr).unwrap();
    let create_resp = admin_vol
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id,
                config: VolumeConfig {
                    tenant_id: 5,
                    ..VolumeConfig::default()
                },
            },
        )
        .unwrap();
    assert!(matches!(create_resp, VolumeResponse::VolumeCreated { .. }));

    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let pager = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
        .unwrap()
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr.to_string()).unwrap(),
        ));
    let job1 = JobId::new(1, 211);
    let job2 = JobId::new(1, 212);
    for job in [job1, job2] {
        pager
            .register_sandbox(
                SandboxRegistration::new(job, 5, PlacementEpoch(1))
                    .with_volume_allowlist(vec![volume_id]),
            )
            .unwrap();
    }
    pager.bind_unix(&pager_sock).unwrap();

    let make_mount = |job: JobId| {
        let client = Arc::new(Mutex::new(
            PagerClient::connect_unix(job, &pager_sock).unwrap(),
        ));
        let c_tx = Arc::clone(&client);
        let transport = RelayVolumeTransport::new(volume_id, move |vid, seq, frame| {
            let mut c = c_tx.lock().unwrap_or_else(|e| e.into_inner());
            c.volume_relay_call(vid, seq, frame)
                .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
        });
        assert_eq!(
            transport.handshake().unwrap(),
            rvisor_warden_volume::VOLUME_PROTO_VERSION
        );
        let blobs = Arc::new(PagerBlobBridge { client });
        SharedVolumeMount::mount(
            MountConfig::new(volume_id, job, PlacementEpoch(1)),
            transport,
            Arc::clone(&blobs),
            blobs,
        )
        .unwrap()
    };

    let mount1 = make_mount(job1);
    let mount2 = make_mount(job2);

    // Edge case 1: Renaming a directory onto a non-empty directory returns NotEmpty and leaves both intact.
    let src_dir = mount1.mkdir(ROOT_INODE, "src_dir", 0o755, 0, 0).unwrap();
    let non_empty_dst = mount1
        .mkdir(ROOT_INODE, "non_empty_dst", 0o755, 0, 0)
        .unwrap();
    let keep = mount1
        .create(non_empty_dst.inode, "keep.txt", 0o644, 0, 0)
        .unwrap();
    let err = mount1.rename(ROOT_INODE, "src_dir", ROOT_INODE, "non_empty_dst");
    assert!(
        matches!(err, Err(VolumeClientError::NotEmpty(_))),
        "expected NotEmpty, got {err:?}"
    );
    assert_eq!(
        mount2.lookup(ROOT_INODE, "src_dir").unwrap().inode,
        src_dir.inode
    );
    assert_eq!(
        mount2.lookup(ROOT_INODE, "non_empty_dst").unwrap().inode,
        non_empty_dst.inode
    );
    assert_eq!(
        mount2
            .lookup(non_empty_dst.inode, "keep.txt")
            .unwrap()
            .inode,
        keep.inode
    );

    // Edge case 2: Renaming a directory into its own subtree returns LoopDetected and leaves tree intact.
    let ancestor = mount1.mkdir(ROOT_INODE, "ancestor", 0o755, 0, 0).unwrap();
    let child = mount1.mkdir(ancestor.inode, "child", 0o755, 0, 0).unwrap();
    let err = mount1.rename(ROOT_INODE, "ancestor", child.inode, "into_self");
    assert!(
        matches!(err, Err(VolumeClientError::LoopDetected { .. })),
        "expected LoopDetected, got {err:?}"
    );
    assert_eq!(
        mount2.lookup(ROOT_INODE, "ancestor").unwrap().inode,
        ancestor.inode
    );
    assert_eq!(
        mount2.lookup(ancestor.inode, "child").unwrap().inode,
        child.inode
    );
    assert!(matches!(
        mount2.lookup(child.inode, "into_self"),
        Err(VolumeClientError::NotFound(_))
    ));

    // Edge case 3: Renaming a file onto a directory returns IsDir.
    let plain_file = mount1
        .create(ROOT_INODE, "plain_file.txt", 0o644, 0, 0)
        .unwrap();
    let target_dir = mount1.mkdir(ROOT_INODE, "target_dir", 0o755, 0, 0).unwrap();
    let err = mount1.rename(ROOT_INODE, "plain_file.txt", ROOT_INODE, "target_dir");
    assert!(
        matches!(err, Err(VolumeClientError::IsDir(_))),
        "expected IsDir, got {err:?}"
    );
    assert_eq!(
        mount2.lookup(ROOT_INODE, "plain_file.txt").unwrap().inode,
        plain_file.inode
    );
    assert_eq!(
        mount2.lookup(ROOT_INODE, "target_dir").unwrap().inode,
        target_dir.inode
    );

    // Edge case 4: Renaming a directory onto a file returns NotDir.
    let err = mount1.rename(ROOT_INODE, "target_dir", ROOT_INODE, "plain_file.txt");
    assert!(
        matches!(err, Err(VolumeClientError::NotDir(_))),
        "expected NotDir, got {err:?}"
    );
    assert_eq!(
        mount2.lookup(ROOT_INODE, "target_dir").unwrap().inode,
        target_dir.inode
    );
    assert_eq!(
        mount2.lookup(ROOT_INODE, "plain_file.txt").unwrap().inode,
        plain_file.inode
    );

    // Edge case 5: Rename of a file created under an active directory lease and NOT yet flushed
    // succeeds and its written contents are visible at the destination (and absent at source) from mount2.
    let leased_src = mount1.mkdir(ROOT_INODE, "leased_src", 0o755, 0, 0).unwrap();
    let dst_dir = mount1.mkdir(ROOT_INODE, "dst_dir", 0o755, 0, 0).unwrap();
    let dir_ep = mount1.acquire_dir_lease(leased_src.inode).unwrap();

    let unflushed = mount1
        .create(leased_src.inode, "unflushed.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount1.open(unflushed.inode, OpenFlags::READ_WRITE).unwrap();
    let payload = b"unflushed-dir-lease-payload";
    mount1.write(h, 0, payload).unwrap();
    mount1.close(h).unwrap();

    // Rename without manually flushing `leased_src` first: `rename` flushes the leased dir batch
    // and then performs the atomic service rename.
    let moved = mount1
        .rename(
            leased_src.inode,
            "unflushed.txt",
            dst_dir.inode,
            "published_after_rename.txt",
        )
        .unwrap();
    assert_eq!(moved.inode, unflushed.inode);
    assert_eq!(moved.parent, dst_dir.inode);

    let m2_dst = mount2
        .lookup(dst_dir.inode, "published_after_rename.txt")
        .unwrap();
    assert_eq!(m2_dst.inode, unflushed.inode);
    let h2 = mount2.open(m2_dst.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount2.read(h2, 0, payload.len()).unwrap(), payload);
    mount2.close(h2).unwrap();

    // Release `leased_src`'s dir lease so `mount2` can verify absence at the source path directly.
    mount1.handle_dir_recall(leased_src.inode, dir_ep).unwrap();
    assert!(matches!(
        mount2.lookup(leased_src.inode, "unflushed.txt"),
        Err(VolumeClientError::NotFound(_))
    ));

    pager.shutdown();
}

/// Minimal production-like `VolumeLog` adapter proving `advance_term_for_test` is NOT required
/// (seam with `rvisor-infra-log::raft::ReplicatedLog`) and `VolumeError::NotLeader` surfaces cleanly.
struct FollowerOrLeaderLog {
    is_leader: bool,
    inner: LocalWalVolumeLog,
}

impl VolumeLog for FollowerOrLeaderLog {
    fn append(&self, payload: &[u8]) -> Result<u64, VolumeError> {
        if !self.is_leader {
            return Err(VolumeError::NotLeader {
                leader_hint: Some("127.0.0.1:9001".into()),
                term: self.inner.leader_term(),
            });
        }
        self.inner.append(payload)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<LogEntry>, VolumeError> {
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), VolumeError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }
}

#[test]
fn volume_log_default_advance_term_and_not_leader_wire_mapping() {
    let tmp = TempDir::new("raft-seam");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let follower_log = Arc::new(FollowerOrLeaderLog {
        is_leader: false,
        inner: LocalWalVolumeLog::in_memory(),
    });
    assert_eq!(follower_log.advance_term_for_test(), LeaderTerm(1));

    let svc = VolumeService::open(
        store,
        follower_log,
        Arc::new(rvisor_infra_volume::SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();

    let err = svc
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::CreateVolume {
                volume_id: 7,
                config: VolumeConfig::default(),
            },
        })
        .unwrap_err();
    assert!(matches!(err, VolumeError::NotLeader { .. }));
    assert_eq!(err.wire_code(), wire_code::NOT_LEADER);

    let client_err = VolumeClientError::from_wire_error(rvisor_warden_volume::WireVolumeError {
        code: err.wire_code(),
        message: err.to_string(),
    });
    assert!(client_err.is_not_leader());
    assert_eq!(client_err.to_wire_error().code, wire_code::NOT_LEADER);
}

#[test]
fn volume_service_over_real_three_node_raft_cluster_replicates_and_fails_over() {
    use rvisor_blob::{BlobSlice, BlobStore};
    use rvisor_infra_log::raft::{
        BoundRaftNode, ClusterConfig, NodeId, NoopStateMachine, RaftConfig, RaftNode,
        ReplicatedLog, WalDurability,
    };
    use rvisor_infra_volume::{
        ExtentBacking, ExtentDelta, LeaseMode, ROOT_INODE, RaftVolumeLog, VolumeResponse,
    };
    use std::net::SocketAddr;
    use std::thread;
    use std::time::{Duration, Instant};

    struct ClusterGuard(Vec<Arc<RaftNode<NoopStateMachine>>>);
    impl Drop for ClusterGuard {
        fn drop(&mut self) {
            for n in &self.0 {
                n.shutdown();
            }
        }
    }

    let tmp = TempDir::new("raft-3node-vol");
    let shared_blobs = Arc::new(LocalDirStore::open(tmp.path().join("shared-blobs")).unwrap());

    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds: Vec<BoundRaftNode<NoopStateMachine>> = Vec::with_capacity(3);
    let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
    for &id in &ids {
        let b = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        addrs.push((id, b.addr));
        bounds.push(b);
    }
    let cluster_cfg = ClusterConfig::voters_only(addrs);
    let mut nodes = Vec::with_capacity(3);
    for (id, b) in ids.into_iter().zip(bounds) {
        let cfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
        nodes.push(Arc::new(
            RaftNode::spawn(cfg, NoopStateMachine, Some(b)).unwrap(),
        ));
    }
    let cluster = ClusterGuard(nodes);

    let wait_confirmed_leader = |exclude: Option<NodeId>| -> Arc<RaftNode<NoopStateMachine>> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(l) = cluster
                .0
                .iter()
                .filter(|n| Some(n.node_id()) != exclude && n.is_leader())
                .max_by_key(|n| n.leader_term())
                .cloned()
                && l.read_index().is_ok()
            {
                return l;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("3-node Raft cluster did not elect a read_index-confirmed leader in time");
    };

    // 1. Wait for a read_index-confirmed initial leader and confirm follower rejects mutations
    // with NotLeader (wire code 27).
    let leader1 = wait_confirmed_leader(None);
    let follower = cluster
        .0
        .iter()
        .find(|n| n.node_id() != leader1.node_id() && !n.is_leader())
        .cloned()
        .unwrap();

    let follower_log = Arc::new(RaftVolumeLog::new(Arc::clone(&follower)));
    assert_eq!(follower_log.inner().node_id(), follower.node_id());
    let follower_svc = VolumeService::open(
        shared_blobs.clone(),
        follower_log,
        Arc::new(rvisor_infra_volume::SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    let follower_err = follower_svc
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::CreateVolume {
                volume_id: 42,
                config: VolumeConfig::default(),
            },
        })
        .unwrap_err();
    assert!(matches!(follower_err, VolumeError::NotLeader { .. }));
    assert_eq!(follower_err.wire_code(), wire_code::NOT_LEADER);

    // 2. Open VolumeService on Leader 1, create volume + file, write 4 KiB extent, commit to Raft!
    let leader1_log = Arc::new(RaftVolumeLog::new(Arc::clone(&leader1)));
    let leader1_term = leader1_log.leader_term();
    let svc1 = VolumeService::open(
        shared_blobs.clone(),
        leader1_log.clone(),
        Arc::new(rvisor_infra_volume::SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    svc1.create_volume(42, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc1
        .open_session(42, 0, JobId::new(1, 100), PlacementEpoch(1), Vec::new())
        .unwrap();
    let created = match svc1
        .execute(VolumeRequestEnvelope {
            session_id: sess,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "replicated.bin".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("unexpected create response: {other:?}"),
    };
    let lease_epoch = match svc1
        .execute(VolumeRequestEnvelope {
            session_id: sess,
            seq: 2,
            request: VolumeRequest::AcquireLease {
                inode: created.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    };
    let payload = vec![0x5Au8; 4096];
    let (blob_id, _) = shared_blobs.put_data(&payload).unwrap();
    svc1.execute(VolumeRequestEnvelope {
        session_id: sess,
        seq: 3,
        request: VolumeRequest::Publish {
            inode: created.inode,
            lease_epoch,
            deltas: vec![ExtentDelta {
                file_offset: 0,
                len: 4096,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: 4096,
                }),
            }],
            mtime_unix_ms: 12345,
            expected_base_versions: None,
        },
    })
    .unwrap();
    let committed_idx = leader1_log.last_index();
    assert!(
        committed_idx >= 4,
        "expected >= 4 committed Raft entries, got {committed_idx}"
    );

    // 3. Kill Leader 1 -> wait for a read_index-confirmed Leader 2 in a higher term -> verify
    // full state recovery via Raft replay + compaction!
    let dead_id = leader1.node_id();
    leader1.kill();
    let leader2 = wait_confirmed_leader(Some(dead_id));
    assert!(leader2.leader_term() > leader1_term);

    let leader2_log = Arc::new(RaftVolumeLog::new(Arc::clone(&leader2)));
    assert!(leader2_log.last_index() >= committed_idx);
    let svc2 = VolumeService::open(
        shared_blobs.clone(),
        leader2_log.clone(),
        Arc::new(rvisor_infra_volume::SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    let new_term = svc2.on_leader_change().unwrap();
    assert!(new_term > leader1_term && new_term <= leader2.leader_term());

    let recovered = svc2.read_file_bytes(42, created.inode).unwrap();
    assert_eq!(
        recovered, payload,
        "Leader 2 must recover exact replicated volume file bytes after failover"
    );

    // Exercise RaftVolumeLog::compact_up_to cleanly (compacting up to the first committed entry).
    leader2_log.compact_up_to(1).unwrap();
}

#[test]
fn binary_reports_monotonic_version_tag() {
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let expected = format!(
        "rvisor-infra-volume {}\n",
        rvisor_protocol::BINARY_VERSION_TAG
    );
    for flag in ["-V", "--version"] {
        let out = Command::new(bin)
            .arg(flag)
            .stdin(Stdio::null())
            .output()
            .expect("run rvisor-infra-volume version");
        assert!(
            out.status.success(),
            "flag {flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }
}

#[test]
fn relay_enforces_tenant_isolation_against_real_volume_process() {
    let tmp = TempDir::new("relay-tenant");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("state");
    let cache_dir = tmp.path().join("cache");
    let addr_file = tmp.path().join("volume.addr");
    let pager_sock = tmp.path().join("pager.sock");
    fs::create_dir_all(&blob_dir).unwrap();

    // 1. Spawn real rvisor-infra-volume process (capturing stderr for operator log assertions).
    let vol_bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child = Command::new(vol_bin)
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--addr-file")
        .arg(&addr_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-volume binary");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let stderr_bg = Arc::clone(&stderr_buf);
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut r = stderr;
        let mut chunk = [0u8; 4096];
        while let Ok(n) = r.read(&mut chunk) {
            if n == 0 {
                break;
            }
            stderr_bg
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
    });
    let mut guard = Some(ChildGuard(child));

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let vol_addr: SocketAddr = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must start with listening=")
        .parse()
        .expect("valid SocketAddr");

    let vol_t7 = 70u64;
    let vol_t8 = 80u64;
    let mut admin = VolumeClient::connect_tcp(vol_addr).unwrap();
    // Create vol_t8 first; intentionally leave vol_t7 missing to capture the baseline missing-volume reply.
    admin
        .call(
            0,
            2,
            VolumeRequest::CreateVolume {
                volume_id: vol_t8,
                config: VolumeConfig {
                    tenant_id: 8,
                    ..VolumeConfig::default()
                },
            },
        )
        .unwrap();

    // 2. Start PagerDaemon with SocketVolumeRelayBackend pointed at real rvisor-infra-volume.
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let pager = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
        .unwrap()
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr.to_string()).unwrap(),
        ));

    // Tenant 8's job has a tenant-controlled allowlist that names BOTH vol_t8 and tenant 7's vol_t7!
    let job_t8 = JobId::new(1, 801);
    let job_t7 = JobId::new(1, 701);
    pager
        .register_sandbox(
            SandboxRegistration::new(job_t8, 8, PlacementEpoch(1))
                .with_volume_allowlist(vec![vol_t7, vol_t8]),
        )
        .unwrap();
    pager
        .register_sandbox(
            SandboxRegistration::new(job_t7, 7, PlacementEpoch(1))
                .with_volume_allowlist(vec![vol_t7]),
        )
        .unwrap();
    pager.bind_unix(&pager_sock).unwrap();

    let client_t8 = Arc::new(Mutex::new(
        PagerClient::connect_unix(job_t8, &pager_sock).unwrap(),
    ));

    // Capture raw error reply bytes for missing vol_t7 BEFORE creating vol_t7.
    let spoofed_open =
        rvisor_warden_volume::VolumeMessage::Request(rvisor_warden_volume::VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: rvisor_warden_volume::VolumeRequest::OpenSession {
                volume_id: vol_t7,
                tenant_id: 7, // spoofed by sandbox!
                job_id: job_t8,
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: vec![],
            },
        })
        .encode_frame(11)
        .unwrap();
    let missing_reply_bytes = {
        let mut c = client_t8.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vol_t7, 1, &spoofed_open).unwrap()
    };
    let (_, missing_msg) = rvisor_warden_volume::VolumeMessage::decode_frame(&missing_reply_bytes)
        .expect("decode missing reply");
    match missing_msg {
        rvisor_warden_volume::VolumeMessage::Response(Err(err)) => {
            assert_eq!(err.code, wire_code::NO_SUCH_VOLUME);
        }
        other => panic!("expected NO_SUCH_VOLUME for missing vol_t7, got: {other:?}"),
    }

    // Now create volume 70 owned by tenant 7.
    admin
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id: vol_t7,
                config: VolumeConfig {
                    tenant_id: 7,
                    ..VolumeConfig::default()
                },
            },
        )
        .unwrap();

    // 3. Tenant 8 mounting tenant 7's volume through SharedVolumeMount must fail with typed NoSuchVolume.
    let c8_tx = Arc::clone(&client_t8);
    let transport_t8_to_v7 = RelayVolumeTransport::new(vol_t7, move |vid, seq, frame| {
        let mut c = c8_tx.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vid, seq, frame)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
    });
    let blobs_t8 = Arc::new(PagerBlobBridge {
        client: Arc::clone(&client_t8),
    });
    let mount_err = SharedVolumeMount::mount(
        MountConfig::new(vol_t7, job_t8, PlacementEpoch(1)),
        transport_t8_to_v7,
        Arc::clone(&blobs_t8),
        Arc::clone(&blobs_t8),
    )
    .err()
    .expect("tenant 8 must be refused when mounting tenant 7's volume through relay");
    assert_eq!(
        mount_err,
        VolumeClientError::NoSuchVolume(vol_t7),
        "expected typed NoSuchVolume(70) through relay (no existence oracle), got: {mount_err:?}"
    );

    // 4. Even if tenant 8 crafts a raw OpenSession frame claiming tenant_id = 7, the relay
    //    MUST overwrite tenant_id with registration tenant 8, and the real volume service's reply
    //    must be BYTE-IDENTICAL to the missing-volume reply captured above!
    let spoofed_reply_bytes = {
        let mut c = client_t8.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vol_t7, 1, &spoofed_open).unwrap()
    };
    assert_eq!(
        spoofed_reply_bytes, missing_reply_bytes,
        "wrong-tenant OpenSession wire reply must be byte-identical to missing-volume reply"
    );
    let (_, spoofed_msg) = rvisor_warden_volume::VolumeMessage::decode_frame(&spoofed_reply_bytes)
        .expect("decode spoofed reply");
    match spoofed_msg {
        rvisor_warden_volume::VolumeMessage::Response(Err(err)) => assert_eq!(
            err.code,
            wire_code::NO_SUCH_VOLUME,
            "spoofed tenant_id=7 frame must be overwritten to 8 and rejected with NO_SUCH_VOLUME"
        ),
        other => {
            panic!("spoofed OpenSession must be rejected with NO_SUCH_VOLUME, got: {other:?}")
        }
    }

    // 5. Non-session-scoped RPCs (`PollRecalls`, `AnnouncePause`) sent by tenant 8 targeting vol_t7
    //    without an owned session on vol_t7 (both with session_id=0 and with tenant 8's valid
    //    session_id from vol_t8) MUST be rejected by the relay with Unauthorized!
    let c8_tx2 = Arc::clone(&client_t8);
    let transport_t8_to_v8 = RelayVolumeTransport::new(vol_t8, move |vid, seq, frame| {
        let mut c = c8_tx2.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vid, seq, frame)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
    });
    let mount_t8 = SharedVolumeMount::mount(
        MountConfig::new(vol_t8, job_t8, PlacementEpoch(1)),
        transport_t8_to_v8,
        Arc::clone(&blobs_t8),
        blobs_t8,
    )
    .expect("tenant 8 can mount its own volume 80");
    let t8_own_sid = mount_t8.session_info().session_id;

    for sid in [0u64, t8_own_sid] {
        let poll_frame = rvisor_warden_volume::VolumeMessage::Request(
            rvisor_warden_volume::VolumeRequestEnvelope {
                session_id: sid,
                seq: 100 + sid,
                request: rvisor_warden_volume::VolumeRequest::PollRecalls {
                    volume_id: vol_t7,
                    job_id: job_t8,
                },
            },
        )
        .encode_frame(200 + sid)
        .unwrap();
        let mut c = client_t8.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            matches!(
                c.volume_relay_call(vol_t7, 100 + sid, &poll_frame),
                Err(rvisor_worker_pager::PagerError::Unauthorized(_))
            ),
            "PollRecalls against vol_t7 with sid={sid} must be Unauthorized"
        );

        let pause_frame = rvisor_warden_volume::VolumeMessage::Request(
            rvisor_warden_volume::VolumeRequestEnvelope {
                session_id: sid,
                seq: 200 + sid,
                request: rvisor_warden_volume::VolumeRequest::AnnouncePause {
                    job_id: job_t8,
                    until_unix_ms: 9_999_999_999,
                },
            },
        )
        .encode_frame(300 + sid)
        .unwrap();
        assert!(
            matches!(
                c.volume_relay_call(vol_t7, 200 + sid, &pause_frame),
                Err(rvisor_worker_pager::PagerError::Unauthorized(_))
            ),
            "AnnouncePause against vol_t7 with sid={sid} must be Unauthorized"
        );
    }

    // 6. Matching tenant 7 works end-to-end through the relay: open, create, write, read back,
    //    plus PollRecalls and AnnouncePause using tenant 7's owned session on vol_t7!
    let client_t7 = Arc::new(Mutex::new(
        PagerClient::connect_unix(job_t7, &pager_sock).unwrap(),
    ));
    let c7_tx = Arc::clone(&client_t7);
    let transport_t7 = RelayVolumeTransport::new(vol_t7, move |vid, seq, frame| {
        let mut c = c7_tx.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vid, seq, frame)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
    });
    let blobs_t7 = Arc::new(PagerBlobBridge {
        client: Arc::clone(&client_t7),
    });
    let mount_t7 = SharedVolumeMount::mount(
        MountConfig::new(vol_t7, job_t7, PlacementEpoch(1)),
        transport_t7,
        Arc::clone(&blobs_t7),
        blobs_t7,
    )
    .expect("matching tenant 7 must mount vol_t7 through relay");

    let created = mount_t7
        .create(ROOT_INODE, "tenant7.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount_t7.open(created.inode, OpenFlags::READ_WRITE).unwrap();
    let payload = b"hello from tenant 7";
    assert_eq!(mount_t7.write(h, 0, payload).unwrap(), payload.len());
    mount_t7.close(h).unwrap();

    let h_read = mount_t7.open(created.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_t7.read(h_read, 0, payload.len()).unwrap(), payload);
    mount_t7.close(h_read).unwrap();

    // PollRecalls (explicit real wire round-trip through the relay) and AnnouncePause succeed for
    // tenant 7 on its owned session.
    let t7_sid = mount_t7.session_info().session_id;
    let poll_t7_frame =
        rvisor_warden_volume::VolumeMessage::Request(rvisor_warden_volume::VolumeRequestEnvelope {
            session_id: t7_sid,
            seq: 500,
            request: rvisor_warden_volume::VolumeRequest::PollRecalls {
                volume_id: vol_t7,
                job_id: job_t7,
            },
        })
        .encode_frame(500)
        .unwrap();
    let poll_t7_reply_bytes = {
        let mut c = client_t7.lock().unwrap_or_else(|e| e.into_inner());
        c.volume_relay_call(vol_t7, 500, &poll_t7_frame)
            .expect("PollRecalls round-trip for tenant 7 on its owned session must succeed")
    };
    let (poll_hdr, poll_msg) =
        rvisor_warden_volume::VolumeMessage::decode_frame(&poll_t7_reply_bytes)
            .expect("decode PollRecalls reply");
    assert_eq!(poll_hdr.correlation_id, 500);
    assert!(
        matches!(
            poll_msg,
            rvisor_warden_volume::VolumeMessage::Response(Ok(
                rvisor_warden_volume::VolumeResponse::Recalls { ref notices }
            )) if notices.is_empty()
        ),
        "expected empty VolumeResponse::Recalls for tenant 7's owned session, got: {poll_msg:?}"
    );
    mount_t7.announce_pause(9_999_999_999).unwrap();

    drop(mount_t7);
    drop(mount_t8);
    pager.shutdown();
    drop(guard.take());
    let _ = stderr_reader.join();
    let stderr_log = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
    let rejection_lines: Vec<&str> = stderr_log
        .lines()
        .filter(|l| l.contains("OpenSession rejected"))
        .collect();
    assert!(
        !rejection_lines.is_empty(),
        "expected operator stderr log line for rejected wrong-tenant OpenSession, got stderr={stderr_log:?}"
    );
    for line in rejection_lines {
        assert!(
            line.contains("volume=70")
                && line.contains("caller_tenant=8")
                && line.contains("job=(1,801)"),
            "operator log line must name volume, caller tenant, and job: {line:?}"
        );
        assert!(
            !line.contains("owner"),
            "operator log line must not name the owning tenant: {line:?}"
        );
    }
}

/// Real TCP transport to a live `rvisor-infra-volume` server that can swallow one committed reply
/// after reading it from the socket and immediately close the TCP connection.
struct DropNextReplyTcpTransport {
    addr: SocketAddr,
    conn: Mutex<Option<std::net::TcpStream>>,
    next_corr: AtomicU64,
    drop_next_reply: std::sync::atomic::AtomicBool,
    swallowed_replies: Mutex<Vec<rvisor_warden_volume::VolumeResponse>>,
}

impl DropNextReplyTcpTransport {
    fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            conn: Mutex::new(None),
            next_corr: AtomicU64::new(1),
            drop_next_reply: std::sync::atomic::AtomicBool::new(false),
            swallowed_replies: Mutex::new(Vec::new()),
        }
    }

    fn arm_drop_next_reply(&self) {
        self.drop_next_reply.store(true, Ordering::SeqCst);
    }

    fn take_swallowed_replies(&self) -> Vec<rvisor_warden_volume::VolumeResponse> {
        std::mem::take(&mut *self.swallowed_replies.lock().unwrap())
    }

    fn write_frame(
        stream: &mut std::net::TcpStream,
        msg: &rvisor_warden_volume::VolumeMessage,
        corr: u64,
    ) -> Result<(), VolumeClientError> {
        use std::io::Write;
        let frame = msg
            .encode_frame(corr)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        stream
            .write_all(&frame)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
    }

    fn read_frame(
        stream: &mut std::net::TcpStream,
    ) -> Result<
        (
            rvisor_warden_volume::VolumeFrameHeader,
            rvisor_warden_volume::VolumeMessage,
        ),
        VolumeClientError,
    > {
        use std::io::Read;
        let mut hdr_buf = [0u8; rvisor_warden_volume::VolumeFrameHeader::WIRE_LEN];
        stream
            .read_exact(&mut hdr_buf)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        let hdr = rvisor_warden_volume::VolumeFrameHeader::decode(&hdr_buf)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream
            .read_exact(&mut payload)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        let msg = rvisor_warden_volume::VolumeMessage::decode_payload(hdr, &payload)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        Ok((hdr, msg))
    }

    fn connect_and_handshake(&self) -> Result<std::net::TcpStream, VolumeClientError> {
        let mut stream = std::net::TcpStream::connect(self.addr)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        stream
            .set_write_timeout(Some(std::time::Duration::from_secs(10)))
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))?;
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        Self::write_frame(
            &mut stream,
            &rvisor_warden_volume::VolumeMessage::Hello {
                min_version: rvisor_warden_volume::MIN_VOLUME_PROTO_VERSION,
                max_version: rvisor_warden_volume::VOLUME_PROTO_VERSION,
            },
            corr,
        )?;
        match Self::read_frame(&mut stream)? {
            (_, rvisor_warden_volume::VolumeMessage::HelloAck { negotiated_version })
                if negotiated_version == rvisor_warden_volume::VOLUME_PROTO_VERSION =>
            {
                Ok(stream)
            }
            other => Err(VolumeClientError::Disconnected(format!(
                "unexpected handshake reply: {other:?}"
            ))),
        }
    }
}

impl rvisor_warden_volume::VolumeTransport for DropNextReplyTcpTransport {
    fn send_request(
        &self,
        env: rvisor_warden_volume::VolumeRequestEnvelope,
    ) -> Result<rvisor_warden_volume::VolumeResponse, VolumeClientError> {
        let is_open = matches!(
            env.request,
            rvisor_warden_volume::VolumeRequest::OpenSession { .. }
        );
        let mut guard = self.conn.lock().unwrap();
        if guard.is_none() {
            *guard = Some(self.connect_and_handshake()?);
        }
        let stream = guard.as_mut().unwrap();
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = Self::write_frame(
            stream,
            &rvisor_warden_volume::VolumeMessage::Request(env),
            corr,
        ) {
            *guard = None;
            return Err(e);
        }
        let reply = match Self::read_frame(stream) {
            Ok((_, rvisor_warden_volume::VolumeMessage::Response(Ok(resp)))) => Ok(resp),
            Ok((_, rvisor_warden_volume::VolumeMessage::Response(Err(err)))) => {
                Err(VolumeClientError::from_wire_error(err))
            }
            Ok(other) => {
                *guard = None;
                return Err(VolumeClientError::Disconnected(format!(
                    "unexpected reply: {other:?}"
                )));
            }
            Err(e) => {
                *guard = None;
                return Err(e);
            }
        };

        if !is_open
            && let Ok(resp) = &reply
            && self
                .drop_next_reply
                .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            // Reply has committed on the real service; swallow it and drop the TCP connection.
            self.swallowed_replies.lock().unwrap().push(resp.clone());
            *guard = None;
            return Err(VolumeClientError::Disconnected(
                "test proxy swallowed committed reply and closed TCP connection".into(),
            ));
        }
        reply
    }
}

struct NoopBlobStore;

impl BlobUploader for NoopBlobStore {
    fn upload_extent_data(&self, _bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        Err(VolumeClientError::BlobIo("unexpected blob upload".into()))
    }
}

impl BlobReader for NoopBlobStore {
    fn read_extent(
        &self,
        _blob: &BlobId,
        _offset: u32,
        _len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        Err(VolumeClientError::BlobIo("unexpected blob read".into()))
    }
}

#[test]
fn real_volume_process_dropped_reply_create_rename_unlink_replayed_exactly_once() {
    let tmp = TempDir::new("dropped-reply-e2e");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("vol-state");
    fs::create_dir_all(&blob_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child = Command::new(bin)
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-volume");
    let stdout = child.stdout.take().expect("capture stdout");
    let _guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let vol_addr: SocketAddr = loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read stdout");
        assert!(
            n > 0,
            "rvisor-infra-volume exited before printing listening="
        );
        if let Some(rest) = line.trim().strip_prefix("listening=") {
            break rest.parse().expect("parse volume SocketAddr");
        }
    };

    let vol_id = 808u64;
    let mut admin = VolumeClient::connect_tcp(vol_addr).unwrap();
    assert_eq!(
        admin.handshake().unwrap(),
        rvisor_infra_volume::VOLUME_PROTO_VERSION
    );
    admin
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id: vol_id,
                config: VolumeConfig::default(),
            },
        )
        .unwrap();

    let transport = Arc::new(DropNextReplyTcpTransport::new(vol_addr));
    let blobs = Arc::new(NoopBlobStore);
    let mount = SharedVolumeMount::mount(
        MountConfig::new(vol_id, JobId::new(1, 501), PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        blobs,
    )
    .expect("mount against real rvisor-infra-volume");

    let dir_b = mount
        .mkdir(ROOT_INODE, "dst_dir", 0o755, 0, 0)
        .expect("mkdir dst_dir");
    assert_eq!(dir_b.nlink, 2);

    // 1. Exclusive Create with reply dropped + TCP closed -> reopen + replay returns original Attr.
    let sid_before_create = mount.session_info().session_id;
    transport.arm_drop_next_reply();
    let created = mount
        .create(ROOT_INODE, "only_once.txt", 0o644, 0, 0)
        .expect("exclusive create must succeed exactly once across dropped reply");
    let sid_after_create = mount.session_info().session_id;
    assert_ne!(
        sid_after_create, sid_before_create,
        "dropped create reply must trigger a real OpenSession reopen"
    );
    let swallowed_create = transport.take_swallowed_replies();
    assert_eq!(swallowed_create.len(), 1);
    match &swallowed_create[0] {
        rvisor_warden_volume::VolumeResponse::Attr { attr } => {
            assert_eq!(
                attr.inode, created.inode,
                "replayed Create must return original committed inode from dedup table"
            );
            assert_eq!(attr.nlink, 1);
            assert_eq!(created.nlink, 1);
        }
        other => panic!("expected swallowed Attr for Create, got {other:?}"),
    }
    // Creating a second file immediately proves the inode allocator did not advance twice.
    let second = mount
        .create(ROOT_INODE, "next_file.txt", 0o644, 0, 0)
        .expect("create second file");
    assert_eq!(
        second.inode,
        created.inode + 1,
        "replayed Create must not execute twice or skip an inode number"
    );
    let root_entries = mount.readdir(ROOT_INODE).unwrap();
    assert_eq!(
        root_entries
            .iter()
            .filter(|e| e.name == "only_once.txt")
            .count(),
        1
    );

    // 2. Committed Rename with reply dropped + TCP closed -> reopen + replay returns original Attr.
    let sid_before_rename = mount.session_info().session_id;
    transport.arm_drop_next_reply();
    let moved = mount
        .rename(ROOT_INODE, "only_once.txt", dir_b.inode, "moved_once.txt")
        .expect("committed rename must succeed exactly once across dropped reply");
    let sid_after_rename = mount.session_info().session_id;
    assert_ne!(
        sid_after_rename, sid_before_rename,
        "dropped rename reply must trigger a real OpenSession reopen"
    );
    let swallowed_rename = transport.take_swallowed_replies();
    assert_eq!(swallowed_rename.len(), 1);
    match &swallowed_rename[0] {
        rvisor_warden_volume::VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(*attr, moved);
            assert_eq!(*replaced_inode, None);
            assert_eq!(moved.inode, created.inode);
            assert_eq!(moved.parent, dir_b.inode);
            assert_eq!(moved.nlink, 1);
        }
        other => panic!("expected swallowed Renamed for Rename, got {other:?}"),
    }
    assert!(matches!(
        mount.lookup(ROOT_INODE, "only_once.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    let looked_up = mount.lookup(dir_b.inode, "moved_once.txt").unwrap();
    assert_eq!(looked_up.inode, created.inode);
    assert_eq!(looked_up.nlink, 1);
    let dst_entries = mount.readdir(dir_b.inode).unwrap();
    assert_eq!(dst_entries.len(), 1);
    assert_eq!(dst_entries[0].name, "moved_once.txt");

    // 3. Committed Unlink with reply dropped + TCP closed -> reopen + replay returns Unit (not NotFound).
    let sid_before_unlink = mount.session_info().session_id;
    transport.arm_drop_next_reply();
    mount
        .unlink(dir_b.inode, "moved_once.txt", false)
        .expect("committed unlink must succeed exactly once across dropped reply");
    let sid_after_unlink = mount.session_info().session_id;
    assert_ne!(
        sid_after_unlink, sid_before_unlink,
        "dropped unlink reply must trigger a real OpenSession reopen"
    );
    let swallowed_unlink = transport.take_swallowed_replies();
    assert_eq!(swallowed_unlink.len(), 1);
    assert!(matches!(
        swallowed_unlink[0],
        rvisor_warden_volume::VolumeResponse::Unlinked { deleted_inode }
            if deleted_inode == created.inode
    ));
    assert!(matches!(
        mount.lookup(dir_b.inode, "moved_once.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(mount.readdir(dir_b.inode).unwrap().is_empty());
    let dir_b_attr = mount.getattr(dir_b.inode).unwrap();
    assert_eq!(dir_b_attr.nlink, 2);
}

#[test]
fn oversized_extents_publish_and_readback_through_pager_relay() {
    let tmp = TempDir::new("oversized-extents");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("vol-state");
    let cache_dir = tmp.path().join("pager-cache");
    let pager_sock = tmp.path().join("pager.sock");
    fs::create_dir_all(&blob_dir).unwrap();

    // 1. Spawn real `rvisor-infra-volume` binary.
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child = Command::new(bin)
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-volume");
    let stdout = child.stdout.take().expect("piped stdout");
    let _guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let vol_addr: SocketAddr = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must start with listening=")
        .parse()
        .expect("valid SocketAddr");

    let vol_id = 2264u64;
    let mut admin = VolumeClient::connect_tcp(vol_addr).unwrap();
    admin
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id: vol_id,
                config: VolumeConfig {
                    tenant_id: 42,
                    ..VolumeConfig::default()
                },
            },
        )
        .unwrap();

    // 2. Start real `PagerDaemon` with `SocketVolumeRelayBackend` (120 KiB relay frame limit).
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let pager = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
        .unwrap()
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr.to_string()).unwrap(),
        ));

    let job_a = JobId::new(1, 22641);
    let job_b = JobId::new(1, 22642);
    for job in [job_a, job_b] {
        pager
            .register_sandbox(
                SandboxRegistration::new(job, 42, PlacementEpoch(1))
                    .with_volume_allowlist(vec![vol_id]),
            )
            .unwrap();
    }
    pager.bind_unix(&pager_sock).unwrap();

    let make_mount = |job: JobId, policy: ExtentConflictPolicy| {
        let client = Arc::new(Mutex::new(
            PagerClient::connect_unix(job, &pager_sock).unwrap(),
        ));
        let tx_client = Arc::clone(&client);
        let transport = RelayVolumeTransport::new(vol_id, move |vid, seq, frame| {
            let mut c = tx_client.lock().unwrap_or_else(|e| e.into_inner());
            c.volume_relay_call(vid, seq, frame)
                .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
        });
        let blobs = Arc::new(PagerBlobBridge { client });
        SharedVolumeMount::mount(
            MountConfig::new(vol_id, job, PlacementEpoch(1)).with_extent_conflict_policy(policy),
            transport,
            Arc::clone(&blobs),
            blobs,
        )
        .expect("mount volume through pager relay")
    };

    let mount_a = make_mount(job_a, ExtentConflictPolicy::FailClosed);
    let mount_b = make_mount(job_b, ExtentConflictPolicy::FailClosed);

    // Case 1: 2,200-page contiguous leased create (coalesces to 2 blob-cap-bounded ExtentDeltas).
    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let contig_attr = mount_a
        .create(ROOT_INODE, "contig_2200.bin", 0o644, 0, 0)
        .unwrap();
    let h_contig = mount_a
        .open(contig_attr.inode, OpenFlags::WRITE_ONLY)
        .unwrap();
    let mut contig_data = vec![0u8; 2200 * 4096];
    for (page, chunk) in contig_data.chunks_mut(4096).enumerate() {
        chunk.fill((page % 251) as u8);
    }
    assert_eq!(
        mount_a.write(h_contig, 0, &contig_data).unwrap(),
        contig_data.len()
    );
    assert_eq!(mount_a.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount_a.close(h_contig).unwrap();
    mount_a.release_idle_leases().unwrap();

    let b_contig = mount_b.lookup(ROOT_INODE, "contig_2200.bin").unwrap();
    assert_eq!(b_contig.size, contig_data.len() as u64);
    let hb_contig = mount_b.open(b_contig.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(hb_contig, 0, contig_data.len()).unwrap(),
        contig_data
    );
    mount_b.close(hb_contig).unwrap();
    mount_b.release_idle_leases().unwrap();

    // Case 2: 2,200-page sparse non-coalescible leased create + trailing truncate.
    // Publish passes completely through the 120 KiB pager relay (empty CreateFile + frame-bounded
    // continuation Publish RPCs + trailing Truncate, with 8 MiB blob upload batching).
    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let sparse_leased_attr = mount_a
        .create(ROOT_INODE, "sparse_leased_2200.bin", 0o644, 0, 0)
        .unwrap();
    let h_sl = mount_a
        .open(sparse_leased_attr.inode, OpenFlags::WRITE_ONLY)
        .unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h_sl, off, &[(i % 241) as u8; 4096]).unwrap();
    }
    let last_dirty_end = ((num_pages - 1) as u64) * 8192 + 4096;
    let trailing_size = last_dirty_end + 8192;
    mount_a
        .truncate(sparse_leased_attr.inode, trailing_size)
        .unwrap();
    assert_eq!(mount_a.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount_a.close(h_sl).unwrap();
    mount_a.release_idle_leases().unwrap();

    // Verify via direct Getattr that pagination actually triggers (has_more_extents == true),
    // and read back the ENTIRE 2,200-extent sparse file through `mount_b` over the real 120 KiB
    // PagerDaemon relay — exercising both `Getattr` + `GetExtents` (READ_ONLY) and `AcquireLease`
    // + `GetExtents` (EXCLUSIVE_WRITE) pagination end-to-end!
    let mut admin_session_client = VolumeClient::connect_tcp(vol_addr).unwrap();
    let admin_sid = match admin_session_client
        .call(
            0,
            1,
            VolumeRequest::OpenSession {
                volume_id: vol_id,
                tenant_id: 42,
                job_id: JobId::new(1, 22649),
                placement_epoch: PlacementEpoch(1),
                client_instance: 1,
                held_leases: Vec::new(),
            },
        )
        .unwrap()
    {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("unexpected OpenSession response: {other:?}"),
    };
    let mut admin_seq = 2u64;
    let mut assert_paginated_on_service = |inode: u64, expected_size: u64| {
        match admin_session_client
            .call(admin_sid, admin_seq, VolumeRequest::Getattr { inode })
            .unwrap()
        {
            VolumeResponse::Getattr {
                attr,
                extents,
                has_more_extents,
            } => {
                assert_eq!(attr.size, expected_size);
                assert!(
                    has_more_extents,
                    "2,200-extent file must paginate Getattr within the 120 KiB relay budget"
                );
                assert!(extents.len() < num_pages);
            }
            other => panic!("unexpected Getattr response: {other:?}"),
        }
        admin_seq += 1;
    };
    assert_paginated_on_service(sparse_leased_attr.inode, trailing_size);

    let verify_sparse_via_relay =
        |mount: &SharedVolumeMount<_, _, _>, name: &str, expected_size: u64, modulus: usize| {
            let attr = mount.lookup(ROOT_INODE, name).unwrap();
            assert_eq!(attr.size, expected_size);
            let h = mount.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
            let all = mount.read(h, 0, expected_size as usize).unwrap();
            assert_eq!(all.len(), expected_size as usize);
            for i in 0..num_pages {
                let page_start = i * 8192;
                assert_eq!(
                    &all[page_start..page_start + 4096],
                    &vec![(i % modulus) as u8; 4096][..],
                    "sparse data page {i} mismatch through pager relay"
                );
                let hole_end = (page_start + 8192).min(expected_size as usize);
                if hole_end > page_start + 4096 {
                    assert!(
                        all[page_start + 4096..hole_end].iter().all(|&b| b == 0),
                        "sparse hole after page {i} must be zero"
                    );
                }
            }
            if expected_size as usize > last_dirty_end as usize {
                assert!(
                    all[last_dirty_end as usize..].iter().all(|&b| b == 0),
                    "trailing truncated region must be zero"
                );
            }
            mount.close(h).unwrap();
            mount.release_idle_leases().unwrap();
            attr.inode
        };

    let b_leased_ino =
        verify_sparse_via_relay(&mount_b, "sparse_leased_2200.bin", trailing_size, 241);

    // Also exercise `AcquireLease` + `GetExtents` pagination over the real 120 KiB pager relay by
    // opening the 2,200-extent file for exclusive write on `mount_b`, overwriting the last extent,
    // publishing, and verifying `mount_a` reads the updated tail through the relay.
    let hb_write = mount_b
        .open(b_leased_ino, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let tail_off = ((num_pages - 1) as u64) * 8192;
    let updated_tail = [0xEEu8; 4096];
    assert_eq!(
        mount_b.write(hb_write, tail_off, &updated_tail).unwrap(),
        4096
    );
    mount_b.publish_dirty(b_leased_ino).unwrap();
    mount_b.close(hb_write).unwrap();
    mount_b.release_idle_leases().unwrap();

    let ha_check = mount_a.open(b_leased_ino, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_a.read(ha_check, tail_off, 4096).unwrap(),
        updated_tail.to_vec()
    );
    mount_a.close(ha_check).unwrap();
    mount_a.release_idle_leases().unwrap();

    // Case 3: 2,200-page sparse non-coalescible unleased `publish_dirty` (with expected_base_versions).
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    let sparse_unleased_attr = mount_a
        .create(ROOT_INODE, "sparse_unleased_2200.bin", 0o644, 0, 0)
        .unwrap();
    let h_su = mount_a
        .open(sparse_unleased_attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h_su, off, &[(i % 239) as u8; 4096]).unwrap();
    }
    assert_eq!(
        mount_a.publish_dirty(sparse_unleased_attr.inode).unwrap(),
        (num_pages * 4096) as u64
    );
    mount_a.close(h_su).unwrap();
    mount_a.release_idle_leases().unwrap();

    assert_paginated_on_service(sparse_unleased_attr.inode, last_dirty_end);
    verify_sparse_via_relay(&mount_b, "sparse_unleased_2200.bin", last_dirty_end, 239);

    drop(mount_b);
    drop(mount_a);
    pager.shutdown();
}

#[repr(C, align(4096))]
#[derive(Clone)]
struct SeamAlignedPage([u8; 4096]);

struct SeamTestHost {
    next_id: AtomicU64,
    monotonic_ns: AtomicU64,
    regions: Mutex<std::collections::HashMap<rvisor_kernel_core::RegionId, Box<[SeamAlignedPage]>>>,
}

impl SeamTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            monotonic_ns: AtomicU64::new(1_000_000_000),
            regions: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl rvisor_kernel_core::Host for SeamTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(
        &self,
        len: usize,
    ) -> Result<rvisor_kernel_core::HostRegion, rvisor_kernel_core::HostError> {
        if len == 0 {
            return Err(rvisor_kernel_core::HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![SeamAlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = rvisor_kernel_core::RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(rvisor_kernel_core::HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(
        &self,
        len: usize,
    ) -> Result<rvisor_kernel_core::HostRegion, rvisor_kernel_core::HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<rvisor_kernel_core::HostRegion, rvisor_kernel_core::HostError> {
        Err(rvisor_kernel_core::HostError::Unsupported)
    }

    fn release_region(
        &self,
        region: rvisor_kernel_core::RegionId,
    ) -> Result<(), rvisor_kernel_core::HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(rvisor_kernel_core::HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: rvisor_kernel_core::RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), rvisor_kernel_core::HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: rvisor_kernel_core::RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, rvisor_kernel_core::HostError> {
        Err(rvisor_kernel_core::HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), rvisor_kernel_core::HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.monotonic_ns.fetch_add(1_000_000, Ordering::AcqRel)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_seam_test_host() {
    static HOST: std::sync::OnceLock<SeamTestHost> = std::sync::OnceLock::new();
    let h = HOST.get_or_init(SeamTestHost::new);
    let _ = rvisor_kernel_core::init_host(h);
}

#[test]
fn volume_fs_recall_retry_end_to_end_through_pager_relay_and_real_volume_process() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::Duration;

    use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags as FsOpenFlags, Vfs};
    use rvisor_kernel_table::QuiescenceDomain;
    use rvisor_warden_volume::{VolumeFs, VolumeFsConfig, VolumeFsRegistry};

    ensure_seam_test_host();

    let tmp = TempDir::new("vfs-recall-retry");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("vol-state");
    let cache_dir = tmp.path().join("pager-cache");
    let addr_file = tmp.path().join("volume.addr");
    let pager_sock = tmp.path().join("pager.sock");
    fs::create_dir_all(&blob_dir).unwrap();

    // 1. Spawn the real `rvisor-infra-volume` binary.
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child = Command::new(bin)
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-volume");

    let stdout = child.stdout.take().expect("piped stdout");
    let _child_guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must start with listening=");
    let vol_addr: SocketAddr = announced.parse().expect("valid SocketAddr");

    let volume_id = 420u64;
    let mut admin_vol = VolumeClient::connect_tcp(vol_addr).unwrap();
    let create_resp = admin_vol
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id,
                config: VolumeConfig {
                    tenant_id: 9,
                    ..VolumeConfig::default()
                },
            },
        )
        .unwrap();
    assert!(matches!(create_resp, VolumeResponse::VolumeCreated { .. }));

    // 2. Start PagerDaemon wired to the real volume service.
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let pager = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
        .unwrap()
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr.to_string()).unwrap(),
        ));
    let job_a = JobId::new(4, 201);
    let job_b = JobId::new(4, 202);
    pager
        .register_sandbox(
            SandboxRegistration::new(job_a, 9, PlacementEpoch(1))
                .with_volume_allowlist(vec![volume_id]),
        )
        .unwrap();
    pager
        .register_sandbox(
            SandboxRegistration::new(job_b, 9, PlacementEpoch(1))
                .with_volume_allowlist(vec![volume_id]),
        )
        .unwrap();
    pager.bind_unix(&pager_sock).unwrap();

    // 3. Connect two SharedVolumeMounts through PagerDaemon relay and mount both as VolumeFs.
    let make_mount = |job_id: JobId| {
        let client = Arc::new(Mutex::new(
            PagerClient::connect_unix(job_id, &pager_sock).unwrap(),
        ));
        let tx_client = Arc::clone(&client);
        let transport = RelayVolumeTransport::new(volume_id, move |vid, seq, frame| {
            let mut c = tx_client.lock().unwrap_or_else(|e| e.into_inner());
            c.volume_relay_call(vid, seq, frame)
                .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
        });
        let uploader = PagerBlobBridge {
            client: Arc::clone(&client),
        };
        let reader_bridge = PagerBlobBridge { client };
        Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(volume_id, job_id, PlacementEpoch(1)),
                transport,
                uploader,
                reader_bridge,
            )
            .unwrap(),
        )
    };

    let mount_a = make_mount(job_a);
    let mount_b = make_mount(job_b);

    let make_vfs = || {
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        vfs.mkdir(&thread, ctx, b"/vol", 0o755).unwrap();
        (domain, thread, vfs, root_mem, ctx, fds)
    };

    let (_dom_a, thread_a, vfs_a, _mem_a, ctx_a, fds_a) = make_vfs();
    let (_dom_b, thread_b, vfs_b, _mem_b, ctx_b, fds_b) = make_vfs();

    let handle_a = VolumeFs::mount_shared_at(
        &vfs_a,
        &thread_a,
        ctx_a,
        b"/vol",
        Arc::clone(&mount_a),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        VolumeFsRegistry::global(),
    )
    .unwrap();
    let _handle_b = VolumeFs::mount_shared_at(
        &vfs_b,
        &thread_b,
        ctx_b,
        b"/vol",
        Arc::clone(&mount_b),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        VolumeFsRegistry::global(),
    )
    .unwrap();

    // 4. Spawn a 25 ms recall poll loop on Mount A with RAII stop+join guard.
    struct PollerGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for PollerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let handled = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let handled_bg = Arc::clone(&handled);
    let vol_fs_a = Arc::clone(handle_a.volume_fs());
    let _poller = PollerGuard {
        stop,
        handle: Some(std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                if let Ok(outcomes) = vol_fs_a.poll_and_handle_recalls(true)
                    && !outcomes.is_empty()
                {
                    handled_bg.fetch_add(outcomes.len(), Ordering::AcqRel);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        })),
    };

    // 5. File lease contention: Mount A opens and writes `/vol/contend.txt` (holding Exclusive),
    //    Mount B opens for WRONLY with ZERO EAGAIN errors.
    let fd_a = vfs_a
        .open(
            &thread_a,
            ctx_a,
            &fds_a,
            b"/vol/contend.txt",
            FsOpenFlags::CREAT | FsOpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    vfs_a
        .write(&thread_a, &fds_a, fd_a, b"payload-from-a")
        .unwrap();

    let fd_b = vfs_b
        .open(
            &thread_b,
            ctx_b,
            &fds_b,
            b"/vol/contend.txt",
            FsOpenFlags::WRONLY,
            0,
        )
        .expect("Mount B open(WRONLY) must retry transparently across real file lease recall");
    vfs_b
        .write(&thread_b, &fds_b, fd_b, b"updated-by-b!!")
        .unwrap();
    vfs_b.close(&thread_b, &fds_b, fd_b).unwrap();

    let rfd_b = vfs_b
        .open(
            &thread_b,
            ctx_b,
            &fds_b,
            b"/vol/contend.txt",
            FsOpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut buf = [0u8; 64];
    let n = vfs_b.read(&thread_b, &fds_b, rfd_b, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"updated-by-b!!");
    vfs_b.close(&thread_b, &fds_b, rfd_b).unwrap();

    // 6. Dir lease contention: Mount A holds a dir lease on `/vol/work` with a buffered file;
    //    Mount B performs create, mkdir, rename, and unlink with ZERO EAGAIN errors.
    vfs_a.mkdir(&thread_a, ctx_a, b"/vol/work", 0o755).unwrap();
    let work_ino = handle_a
        .resolve_vol_ino(vfs_a.stat(&thread_a, ctx_a, b"/vol/work").unwrap().ino)
        .unwrap();
    mount_a.acquire_dir_lease(work_ino).unwrap();
    let fd_dir_a = vfs_a
        .open(
            &thread_a,
            ctx_a,
            &fds_a,
            b"/vol/work/from_a.txt",
            FsOpenFlags::CREAT | FsOpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    vfs_a
        .write(&thread_a, &fds_a, fd_dir_a, b"from-a-dir-lease")
        .unwrap();
    vfs_a.close(&thread_a, &fds_a, fd_dir_a).unwrap();

    let fd_create_b = vfs_b
        .open(
            &thread_b,
            ctx_b,
            &fds_b,
            b"/vol/work/from_b.txt",
            FsOpenFlags::CREAT | FsOpenFlags::WRONLY,
            0o644,
        )
        .expect("Mount B create must retry transparently across real dir lease recall");
    vfs_b
        .write(&thread_b, &fds_b, fd_create_b, b"b-data")
        .unwrap();
    vfs_b.close(&thread_b, &fds_b, fd_create_b).unwrap();

    mount_a.acquire_dir_lease(work_ino).unwrap();
    vfs_b
        .mkdir(&thread_b, ctx_b, b"/vol/work/sub", 0o755)
        .expect("Mount B mkdir must retry transparently across real dir lease recall");

    mount_a.acquire_dir_lease(work_ino).unwrap();
    vfs_b
        .rename(
            &thread_b,
            ctx_b,
            b"/vol/work/from_b.txt",
            b"/vol/work/renamed_b.txt",
            0,
        )
        .expect("Mount B rename must retry transparently across real dir lease recall");

    mount_a.acquire_dir_lease(work_ino).unwrap();
    vfs_b
        .unlink(&thread_b, ctx_b, b"/vol/work/renamed_b.txt")
        .expect("Mount B unlink must retry transparently across real dir lease recall");

    // Verify Mount B observes Mount A's flushed dir-lease file.
    let rfd_dir = vfs_b
        .open(
            &thread_b,
            ctx_b,
            &fds_b,
            b"/vol/work/from_a.txt",
            FsOpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let n2 = vfs_b.read(&thread_b, &fds_b, rfd_dir, &mut buf).unwrap();
    assert_eq!(&buf[..n2], b"from-a-dir-lease");
    vfs_b.close(&thread_b, &fds_b, rfd_dir).unwrap();

    assert!(
        handled.load(Ordering::Acquire) >= 2,
        "Mount A recall poller must have handled file and dir recalls against real service"
    );

    let _ = vfs_a.close(&thread_a, &fds_a, fd_a);
}
