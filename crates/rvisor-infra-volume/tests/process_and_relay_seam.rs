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
    BlobReader, BlobUploader, FileKind, LockKind, LockResult, MountConfig, OpenFlags,
    RelayVolumeTransport, SharedVolumeMount, VolumeClientError, wire_code,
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
                config: VolumeConfig::default(),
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
    assert_eq!(transport1.handshake().unwrap(), 1);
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
                config: VolumeConfig::default(),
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
        assert_eq!(transport.handshake().unwrap(), 1);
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
        .open_session(42, JobId::new(1, 100), PlacementEpoch(1), Vec::new())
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
