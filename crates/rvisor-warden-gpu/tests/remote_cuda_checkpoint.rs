#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

//! End-to-end integration tests for `RemoteCudaCheckpointDriver` against the
//! real `rvisor-gpu-checkpoint serve` child process and hostile peer threads.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_warden_gpu::cuda_checkpoint::{
    CheckpointChannel, CuCheckpointState, RemoteCheckpointTimeouts, RemoteCudaCheckpointDriver,
};
use rvisor_warden_gpu::nvidia::{GateState, GpuUuid, HostGpuConfig, MockNvidiaBroker, NvidiaProxy};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::CapabilityMask;
use rvisor_warden_gpu::pinned::{InMemoryExtentBacking, PinnedExtentTracker};
use rvisor_warden_gpu::snapshot::{
    CheckpointArtifact, CheckpointStorageMode, CudaCheckpointDriver, CudaDriverError,
    DeviceRemapping, GpuSnapshotOrchestrator, MockSandboxProcessControl, SandboxProcessControl,
    SnapshotConfig, TaskInfo,
};
use rvisor_warden_gpuio::checkpoint_caller::{
    CHECKPOINT_CALLER_VERSION, CheckpointOp, FRAME_HEADER_LEN, FrameHeader, MAX_PAYLOAD_LEN,
    MessageKind, Request, Response, ResponseBody, ResponseStatus,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static CALLEE_BIN: OnceLock<PathBuf> = OnceLock::new();

struct UniqueTempDir {
    path: PathBuf,
}

impl UniqueTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }
}

impl Drop for UniqueTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn test_hooks_target_dir() -> PathBuf {
    let base = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            // Test executable lives at `<target_dir>/<profile>/deps/<bin>` (or
            // `<target_dir>/<triple>/<profile>/deps/<bin>`). Stepping above
            // `<profile>/deps` keeps the isolated build inside the active target tree.
            let exe = std::env::current_exe().ok()?;
            let deps = exe.parent()?;
            if deps.file_name() == Some(std::ffi::OsStr::new("deps")) {
                deps.parent()?.parent().map(Path::to_path_buf)
            } else {
                None
            }
        })
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    base.join("gpu-checkpoint-test-hooks")
}

fn callee_binary() -> &'static Path {
    CALLEE_BIN
        .get_or_init(|| {
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            // Build the `test-hooks` binary into a dedicated target directory so
            // multi-package / workspace `cargo test` runs never overwrite the
            // production `target/<profile>/rvisor-gpu-checkpoint` binary.
            let target_dir = test_hooks_target_dir();
            let mut build = Command::new(cargo);
            build
                .args([
                    "build",
                    "--quiet",
                    "-p",
                    "rvisor-warden-gpuio",
                    "--features",
                    "test-hooks",
                    "--bin",
                    "rvisor-gpu-checkpoint",
                    "--message-format=json",
                ])
                .arg("--target-dir")
                .arg(&target_dir)
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if !cfg!(debug_assertions) {
                build.arg("--release");
            }
            let output = build
                .output()
                .expect("spawn cargo build --bin rvisor-gpu-checkpoint");
            assert!(
                output.status.success(),
                "cargo build --bin rvisor-gpu-checkpoint failed: {}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            let bin = stdout
                .lines()
                .filter(|line| line.contains("\"executable\":"))
                .flat_map(|line| line.split('"'))
                .find(|s| s.ends_with("/rvisor-gpu-checkpoint"))
                .expect("cargo JSON output must report rvisor-gpu-checkpoint path");
            PathBuf::from(bin)
        })
        .as_path()
}

fn spawn_scripted_callee(sock_path: &Path, extra_args: &[&str]) -> Reaped {
    let mut args = vec!["--scripted"];
    args.extend_from_slice(extra_args);
    spawn_callee(sock_path, &args)
}

fn spawn_callee(sock_path: &Path, args: &[&str]) -> Reaped {
    let mut cmd = Command::new(callee_binary());
    cmd.arg("serve")
        .arg("--socket")
        .arg(sock_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Reaped(cmd.spawn().expect("spawn rvisor-gpu-checkpoint serve"));
    let stdout = child.0.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let res = BufReader::new(stdout)
            .read_line(&mut line)
            .map(|n| (n, line));
        let _ = tx.send(res);
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok((n, line))) => assert!(
            n > 0 && line.trim() == "READY",
            "callee failed to signal READY (got `{line}`)"
        ),
        Ok(Err(err)) => panic!("read READY line from callee: {err}"),
        Err(_) => panic!("timed out waiting for callee READY"),
    }
    child
}

fn uuid_from_seed(seed: u8) -> GpuUuid {
    GpuUuid::from_bytes([
        seed,
        seed.wrapping_add(1),
        seed.wrapping_add(2),
        seed.wrapping_add(3),
        seed.wrapping_add(4),
        seed.wrapping_add(5),
        seed.wrapping_add(6),
        seed.wrapping_add(7),
        seed.wrapping_add(8),
        seed.wrapping_add(9),
        seed.wrapping_add(10),
        seed.wrapping_add(11),
        seed.wrapping_add(12),
        seed.wrapping_add(13),
        seed.wrapping_add(14),
        seed.wrapping_add(15),
    ])
}

fn hex_uuid(u: GpuUuid) -> String {
    let mut s = String::with_capacity(32);
    for b in u.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[test]
fn scripted_child_full_cycle_with_uuid_remap_and_state_checks() {
    let tmp = UniqueTempDir::new("remote-ckpt-cycle");
    let sock = tmp.path.join("callee.sock");
    let record = tmp.path.join("restore.log");
    let record_str = record.to_str().unwrap();

    let _child = spawn_scripted_callee(&sock, &["--record-file", record_str]);
    let stream = UnixStream::connect(&sock).expect("connect to callee socket");
    let mut driver = RemoteCudaCheckpointDriver::new(stream);
    assert!(!driver.uses_job_file_ipc());
    assert!(!driver.is_poisoned());

    let pid = 1234u32;
    let mut ctrl = MockSandboxProcessControl::new(0, 0);

    assert_eq!(driver.get_state(pid).unwrap(), CuCheckpointState::Running);
    assert_eq!(driver.get_restore_thread_id(pid).unwrap(), Some(11234));

    // Lock: Running -> Locked.
    driver
        .lock_process(pid, Duration::from_millis(2000))
        .unwrap();
    assert_eq!(driver.get_state(pid).unwrap(), CuCheckpointState::Locked);

    // CustomStorage is refused locally without poisoning the driver.
    let err = driver
        .checkpoint_process(pid, CheckpointStorageMode::CustomStorage, &mut ctrl, None)
        .unwrap_err();
    assert!(matches!(err, CudaDriverError::StorageError(_)));
    assert!(!driver.is_poisoned());

    // Checkpoint: Locked -> Checkpointed, guest_ram_bytes == 0.
    let artifact = driver
        .checkpoint_process(pid, CheckpointStorageMode::GuestRam, &mut ctrl, None)
        .unwrap();
    assert_eq!(artifact.tgid, pid);
    assert_eq!(artifact.guest_ram_bytes, 0);
    assert!(artifact.opaque_driver_bytes.is_empty());
    assert!(artifact.custom_extents.is_empty());
    assert_eq!(
        driver.get_state(pid).unwrap(),
        CuCheckpointState::Checkpointed
    );

    // Mismatched artifact tgid is rejected locally without poisoning.
    let wrong_art = CheckpointArtifact {
        tgid: 9999,
        opaque_driver_bytes: Vec::new(),
        guest_ram_bytes: 0,
        custom_extents: Vec::new(),
    };
    assert!(matches!(
        driver.restore_process(
            pid,
            &wrong_art,
            &DeviceRemapping::default(),
            &mut ctrl,
            None
        ),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
    assert!(!driver.is_poisoned());

    // Restore with non-identity UUID remap: Checkpointed -> Locked.
    let old_u = uuid_from_seed(0x10);
    let new_u = uuid_from_seed(0x90);
    let mut uuid_map = BTreeMap::new();
    uuid_map.insert(old_u, new_u);
    let remapping = DeviceRemapping { uuid_map };
    driver
        .restore_process(pid, &artifact, &remapping, &mut ctrl, None)
        .unwrap();
    assert_eq!(driver.get_state(pid).unwrap(), CuCheckpointState::Locked);

    // Unlock: Locked -> Running.
    driver.unlock_process(pid).unwrap();
    assert_eq!(driver.get_state(pid).unwrap(), CuCheckpointState::Running);
    assert!(!driver.is_poisoned());

    // Verify the child process received the exact remapped UUID bytes over the socket.
    let recorded = fs::read_to_string(&record).expect("read restore record file");
    let expected_pair = format!("{}={}", hex_uuid(old_u), hex_uuid(new_u));
    assert!(
        recorded.contains(&format!("restore {pid} {expected_pair}")),
        "expected `{expected_pair}` in record file, got `{recorded}`"
    );
}

#[test]
fn scripted_child_lock_timeout_and_out_of_order_calls() {
    let tmp = UniqueTempDir::new("remote-ckpt-errors");
    let sock = tmp.path.join("callee.sock");

    let _child = spawn_scripted_callee(&sock, &["--timeout-pid", "200"]);
    let stream = UnixStream::connect(&sock).expect("connect to callee socket");
    let mut driver = RemoteCudaCheckpointDriver::new(stream);
    let mut ctrl = MockSandboxProcessControl::new(0, 0);

    // Lock timeout maps to LockTimeout and leaves driver healthy (not poisoned).
    assert_eq!(
        driver.lock_process(200, Duration::from_millis(500)),
        Err(CudaDriverError::LockTimeout { tgid: 200 })
    );
    assert!(!driver.is_poisoned());

    let pid = 300u32;
    let art = CheckpointArtifact {
        tgid: pid,
        opaque_driver_bytes: Vec::new(),
        guest_ram_bytes: 0,
        custom_extents: Vec::new(),
    };

    // Out-of-order while Running.
    assert!(matches!(
        driver.checkpoint_process(pid, CheckpointStorageMode::GuestRam, &mut ctrl, None),
        Err(CudaDriverError::InvalidState { tgid: 300, .. })
    ));
    assert!(matches!(
        driver.restore_process(pid, &art, &DeviceRemapping::default(), &mut ctrl, None),
        Err(CudaDriverError::InvalidState { tgid: 300, .. })
    ));
    assert!(matches!(
        driver.unlock_process(pid),
        Err(CudaDriverError::InvalidState { tgid: 300, .. })
    ));
    assert!(!driver.is_poisoned());

    // Lock, then reject double lock and premature restore.
    driver
        .lock_process(pid, Duration::from_millis(1000))
        .unwrap();
    assert!(matches!(
        driver.lock_process(pid, Duration::from_millis(1000)),
        Err(CudaDriverError::InvalidState { tgid: 300, .. })
    ));
    assert!(matches!(
        driver.restore_process(pid, &art, &DeviceRemapping::default(), &mut ctrl, None),
        Err(CudaDriverError::InvalidState { tgid: 300, .. })
    ));

    // Checkpoint, then reject unlock while Checkpointed.
    let art = driver
        .checkpoint_process(pid, CheckpointStorageMode::GuestRam, &mut ctrl, None)
        .unwrap();
    assert!(matches!(
        driver.unlock_process(pid),
        Err(CudaDriverError::InvalidState { tgid: 300, .. })
    ));
    assert!(!driver.is_poisoned());

    // Complete restore + unlock cleanly on the same connection.
    driver
        .restore_process(pid, &art, &DeviceRemapping::default(), &mut ctrl, None)
        .unwrap();
    driver.unlock_process(pid).unwrap();
    assert_eq!(driver.get_state(pid).unwrap(), CuCheckpointState::Running);
    assert!(!driver.is_poisoned());
}

#[test]
fn callee_exits_mid_call_returns_error_within_deadline_and_poisons() {
    let tmp = UniqueTempDir::new("remote-ckpt-crash");
    let sock = tmp.path.join("callee.sock");

    let _child = spawn_scripted_callee(&sock, &["--exit-on-op", "checkpoint"]);
    let stream = UnixStream::connect(&sock).expect("connect to callee socket");
    let timeouts = RemoteCheckpointTimeouts {
        checkpoint: Duration::from_secs(2),
        ..RemoteCheckpointTimeouts::default()
    };
    let mut driver = RemoteCudaCheckpointDriver::with_timeouts(stream, timeouts);
    let mut ctrl = MockSandboxProcessControl::new(0, 0);

    driver
        .lock_process(400, Duration::from_millis(500))
        .unwrap();
    assert!(!driver.is_poisoned());

    let t0 = Instant::now();
    let err = driver
        .checkpoint_process(400, CheckpointStorageMode::GuestRam, &mut ctrl, None)
        .unwrap_err();
    let elapsed = t0.elapsed();
    assert!(
        matches!(err, CudaDriverError::OperationFailed { tgid: 400, .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "EOF on callee exit should return well before deadline, took {elapsed:?}"
    );
    assert!(driver.is_poisoned());

    // Subsequent calls fail fast without touching the dead channel.
    let t1 = Instant::now();
    assert!(matches!(
        driver.get_state(400),
        Err(CudaDriverError::OperationFailed { tgid: 400, .. })
    ));
    assert!(matches!(
        driver.unlock_process(400),
        Err(CudaDriverError::OperationFailed { tgid: 400, .. })
    ));
    assert!(t1.elapsed() < Duration::from_millis(50));
}

fn read_one_request(stream: &mut UnixStream) -> Request {
    let mut hdr_buf = [0u8; FRAME_HEADER_LEN];
    stream.read_exact(&mut hdr_buf).unwrap();
    let hdr = FrameHeader::decode(&hdr_buf).unwrap();
    let mut frame = vec![0u8; FRAME_HEADER_LEN + hdr.payload_len as usize];
    frame[..FRAME_HEADER_LEN].copy_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        stream.read_exact(&mut frame[FRAME_HEADER_LEN..]).unwrap();
    }
    Request::decode(&frame).unwrap()
}

#[test]
fn hostile_callee_protocol_violations_and_timeout_poison_driver() {
    // 1. Wrong sequence number.
    {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let req = read_one_request(&mut server);
            let bad = Response {
                seq: req.seq.wrapping_add(1),
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Running),
            }
            .encode()
            .unwrap();
            let _ = server.write_all(&bad);
        });
        let driver = RemoteCudaCheckpointDriver::new(client);
        assert!(driver.get_state(10).is_err());
        assert!(driver.is_poisoned());
        assert!(driver.get_state(10).is_err());
        handle.join().unwrap();
    }

    // 2. Oversize declared payload length (must fail without allocating).
    for bad_len in [(MAX_PAYLOAD_LEN + 1) as u32, u32::MAX] {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let req = read_one_request(&mut server);
            let mut hdr = FrameHeader {
                version: CHECKPOINT_CALLER_VERSION,
                msg_kind: MessageKind::Response,
                raw_op: CheckpointOp::GetState as u8,
                seq: req.seq,
                payload_len: 0,
            }
            .encode();
            hdr[16..20].copy_from_slice(&bad_len.to_le_bytes());
            let _ = server.write_all(&hdr);
        });
        let driver = RemoteCudaCheckpointDriver::new(client);
        assert!(driver.get_state(10).is_err());
        assert!(driver.is_poisoned());
        assert!(driver.get_state(10).is_err());
        handle.join().unwrap();
    }

    // 3. Garbage bytes (bad magic).
    {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let _ = read_one_request(&mut server);
            let _ = server.write_all(b"NOT_RVGC_GARBAGE_BYTES!!");
        });
        let driver = RemoteCudaCheckpointDriver::new(client);
        assert!(driver.get_state(10).is_err());
        assert!(driver.is_poisoned());
        assert!(driver.get_state(10).is_err());
        handle.join().unwrap();
    }

    // 4. Response for a different op.
    {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let req = read_one_request(&mut server);
            let wrong_op = Response {
                seq: req.seq,
                op: Some(CheckpointOp::Unlock),
                body: ResponseBody::Ack,
            }
            .encode()
            .unwrap();
            let _ = server.write_all(&wrong_op);
        });
        let driver = RemoteCudaCheckpointDriver::new(client);
        assert!(driver.get_state(10).is_err());
        assert!(driver.is_poisoned());
        assert!(driver.get_state(10).is_err());
        handle.join().unwrap();
    }

    // 5. Never answers -> deadline fires, driver is poisoned, next call fails fast.
    {
        let (client, mut server) = UnixStream::pair().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            let _ = read_one_request(&mut server);
            // Hold the socket open without answering until the test finishes.
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });
        let timeouts = RemoteCheckpointTimeouts {
            get_state: Duration::from_millis(80),
            ..RemoteCheckpointTimeouts::default()
        };
        let driver = RemoteCudaCheckpointDriver::with_timeouts(client, timeouts);

        let t0 = Instant::now();
        let err = driver.get_state(10).unwrap_err();
        let elapsed = t0.elapsed();
        assert!(matches!(
            err,
            CudaDriverError::OperationFailed { tgid: 10, .. }
        ));
        assert!(
            elapsed >= Duration::from_millis(60) && elapsed < Duration::from_secs(1),
            "expected deadline around 80ms, got {elapsed:?}"
        );
        assert!(driver.is_poisoned());

        // Poisoned driver must fail fast immediately instead of waiting another 80ms.
        let t1 = Instant::now();
        assert!(driver.get_state(10).is_err());
        assert!(
            t1.elapsed() < Duration::from_millis(50),
            "poisoned call should fail fast, took {:?}",
            t1.elapsed()
        );

        let _ = done_tx.send(());
        handle.join().unwrap();
    }

    // 6. Late response from a channel that ignores the deadline is rejected and poisons.
    {
        struct LateChannel;
        impl CheckpointChannel for LateChannel {
            fn round_trip(&mut self, request: &[u8], deadline: Instant) -> io::Result<Vec<u8>> {
                let req = Request::decode(request).unwrap();
                let wait = deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_add(Duration::from_millis(15));
                thread::sleep(wait);
                Ok(Response {
                    seq: req.seq,
                    op: Some(CheckpointOp::GetState),
                    body: ResponseBody::State(CuCheckpointState::Running),
                }
                .encode()
                .unwrap())
            }
        }

        let timeouts = RemoteCheckpointTimeouts {
            get_state: Duration::from_millis(10),
            ..RemoteCheckpointTimeouts::default()
        };
        let driver = RemoteCudaCheckpointDriver::with_timeouts(LateChannel, timeouts);
        assert!(driver.get_state(10).is_err());
        assert!(driver.is_poisoned());
    }
}

fn h100_gpu(host_minor: u32, host_gpu_id: u32, uuid_byte: u8) -> HostGpuConfig {
    HostGpuConfig {
        host_minor,
        host_gpu_id,
        pci_domain: 0,
        pci_bus: 0x40 + host_minor as u8,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2330,
        model_name: "NVIDIA H100 80GB HBM3".into(),
        driver_version: "580.65.06".into(),
        uuid: GpuUuid([uuid_byte; 16]),
        total_vram_bytes: 80 * 1024 * 1024 * 1024,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    }
}

fn seed_vram(proxy: &NvidiaProxy<MockNvidiaBroker>, client: u32, vram_bytes: u64) {
    proxy.with_object_tree_mut(|tree| {
        let c = RmClientHandle(client);
        let root = RmObjectHandle(client);
        tree.create_client(c).unwrap();
        let dev = RmObjectHandle(client + 1);
        tree.alloc_object(
            c,
            root,
            dev,
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
        tree.alloc_object(
            c,
            dev,
            RmObjectHandle(client + 2),
            RmObjectKind::ComputeContext,
        )
        .unwrap();
        tree.alloc_object(
            c,
            dev,
            RmObjectHandle(client + 3),
            RmObjectKind::DeviceMemory { bytes: vram_bytes },
        )
        .unwrap();
    });
}

#[test]
fn snapshot_orchestrator_runs_over_remote_driver() {
    const MIB: u64 = 1024 * 1024;
    let tmp = UniqueTempDir::new("remote-ckpt-orch");
    let sock = tmp.path.join("callee.sock");
    let record = tmp.path.join("restore.log");
    let record_str = record.to_str().unwrap();

    let _child = spawn_scripted_callee(&sock, &["--record-file", record_str]);
    let stream = UnixStream::connect(&sock).expect("connect to callee socket");
    let mut driver = RemoteCudaCheckpointDriver::new(stream);

    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_vram(&src_proxy, 0xC100, 4 * MIB);

    let mut ctrl = MockSandboxProcessControl::new(16 * MIB, 2 * MIB);
    ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    ctrl.add_task(TaskInfo {
        tid: 200,
        tgid: 200,
        is_leader: true,
        open_device_fds: vec![],
    });

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());

    // 1. Live snapshot + source resume over the remote callee.
    let (live_img, resume_report) = orch
        .live_snapshot_and_resume(
            &src_proxy,
            &PinnedExtentTracker::new(),
            &InMemoryExtentBacking::new(),
            &mut ctrl,
            &mut driver,
            None,
        )
        .unwrap();
    assert_eq!(live_img.state.guest_ram_checkpoint_bytes, 0);
    assert_eq!(resume_report.restored_tgids, vec![100]);
    assert_eq!(driver.get_state(100).unwrap(), CuCheckpointState::Running);
    assert_eq!(src_proxy.gate().state(), GateState::Open);
    assert_eq!(ctrl.memory_headroom_bytes(), 0);

    // 2. Take snapshot (callee stays Checkpointed) then restore onto a different GPU UUID.
    let frozen_img = orch
        .take_snapshot(
            &src_proxy,
            &PinnedExtentTracker::new(),
            &InMemoryExtentBacking::new(),
            &mut ctrl,
            &mut driver,
            None,
        )
        .unwrap();
    assert_eq!(
        driver.get_state(100).unwrap(),
        CuCheckpointState::Checkpointed
    );

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_uuid = dst_gpu.uuid;
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let mut dst_ctrl = MockSandboxProcessControl::new(16 * MIB, 2 * MIB);
    let restore_report = orch
        .restore_from_snapshot(&frozen_img, &dst_proxy, &mut dst_ctrl, &mut driver, None)
        .unwrap();
    assert_eq!(restore_report.remapping.map_uuid(src_uuid), Some(dst_uuid));
    assert_eq!(driver.get_state(100).unwrap(), CuCheckpointState::Running);
    assert!(!driver.is_poisoned());

    let recorded = fs::read_to_string(&record).expect("read restore record file");
    let expected_pair = format!("{}={}", hex_uuid(src_uuid), hex_uuid(dst_uuid));
    assert!(
        recorded.contains(&format!("restore 100 {expected_pair}")),
        "expected `{expected_pair}` in record file, got `{recorded}`"
    );
}

#[test]
fn lock_timeout_on_get_state_poisons_driver() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let handle = thread::spawn(move || {
        let req = read_one_request(&mut server);
        // Craft a wire response carrying LockTimeout for GetState (rejected by Response::decode).
        let detail = b"bogus";
        let payload_len = (1 + 2 + detail.len()) as u32;
        let hdr = FrameHeader {
            version: CHECKPOINT_CALLER_VERSION,
            msg_kind: MessageKind::Response,
            raw_op: CheckpointOp::GetState as u8,
            seq: req.seq,
            payload_len,
        }
        .encode();
        let mut frame = hdr.to_vec();
        frame.push(ResponseStatus::LockTimeout as u8);
        frame.extend_from_slice(&(detail.len() as u16).to_le_bytes());
        frame.extend_from_slice(detail);
        let _ = server.write_all(&frame);
    });

    let driver = RemoteCudaCheckpointDriver::new(client);
    assert!(matches!(
        driver.get_state(10),
        Err(CudaDriverError::OperationFailed { tgid: 10, .. })
    ));
    assert!(driver.is_poisoned());
    assert!(matches!(
        driver.get_state(10),
        Err(CudaDriverError::OperationFailed { tgid: 10, ref reason }) if reason.contains("poisoned")
    ));
    drop(driver);
    handle.join().unwrap();
}

#[test]
fn protocol_errors_report_detail_and_unsupported_op_does_not_poison() {
    // UnsupportedOp with op: None names the callee's error and leaves the connection healthy.
    {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let req1 = read_one_request(&mut server);
            let err_resp = Response {
                seq: req1.seq,
                op: None,
                body: ResponseBody::UnsupportedOp {
                    detail: "unsupported op 99".into(),
                },
            }
            .encode()
            .unwrap();
            server.write_all(&err_resp).unwrap();

            let req2 = read_one_request(&mut server);
            let ok_resp = Response {
                seq: req2.seq,
                op: Some(CheckpointOp::GetState),
                body: ResponseBody::State(CuCheckpointState::Running),
            }
            .encode()
            .unwrap();
            server.write_all(&ok_resp).unwrap();
        });

        let driver = RemoteCudaCheckpointDriver::new(client);
        let err = driver.get_state(10).unwrap_err();
        assert!(
            matches!(
                &err,
                CudaDriverError::OperationFailed { tgid: 10, reason }
                    if reason.contains("unsupported op 99") && !reason.contains("op mismatch")
            ),
            "unexpected error: {err:?}"
        );
        assert!(!driver.is_poisoned());
        assert_eq!(driver.get_state(10).unwrap(), CuCheckpointState::Running);
        assert!(!driver.is_poisoned());
        handle.join().unwrap();
    }

    // MalformedRequest and UnsupportedVersion with op: None report detail and poison the driver.
    for (body, expected_detail) in [
        (
            ResponseBody::MalformedRequest {
                detail: "bad payload".into(),
            },
            "bad payload",
        ),
        (
            ResponseBody::UnsupportedVersion {
                detail: "unsupported version 9".into(),
            },
            "unsupported version 9",
        ),
    ] {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let req = read_one_request(&mut server);
            let resp = Response {
                seq: req.seq,
                op: None,
                body,
            }
            .encode()
            .unwrap();
            let _ = server.write_all(&resp);
        });

        let driver = RemoteCudaCheckpointDriver::new(client);
        let err = driver.get_state(10).unwrap_err();
        assert!(
            matches!(
                &err,
                CudaDriverError::OperationFailed { tgid: 10, reason }
                    if reason.contains(expected_detail) && !reason.contains("op mismatch")
            ),
            "unexpected error: {err:?}"
        );
        assert!(driver.is_poisoned());
        assert!(driver.get_state(10).is_err());
        handle.join().unwrap();
    }
}

#[test]
fn nonblocking_unix_stream_round_trips_normally() {
    let (client, mut server) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        let req = read_one_request(&mut server);
        thread::sleep(Duration::from_millis(15));
        let resp = Response {
            seq: req.seq,
            op: Some(CheckpointOp::GetState),
            body: ResponseBody::State(CuCheckpointState::Running),
        }
        .encode()
        .unwrap();
        server.write_all(&resp).unwrap();
    });

    let timeouts = RemoteCheckpointTimeouts {
        get_state: Duration::from_millis(500),
        ..RemoteCheckpointTimeouts::default()
    };
    let driver = RemoteCudaCheckpointDriver::with_timeouts(client, timeouts);
    assert_eq!(driver.get_state(10).unwrap(), CuCheckpointState::Running);
    assert!(!driver.is_poisoned());
    handle.join().unwrap();
}

#[test]
fn slowloris_trickle_exceeds_deadline_and_poisons() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let handle = thread::spawn(move || {
        let req = read_one_request(&mut server);
        let resp = Response {
            seq: req.seq,
            op: Some(CheckpointOp::GetState),
            body: ResponseBody::State(CuCheckpointState::Running),
        }
        .encode()
        .unwrap();
        for b in &resp {
            if server.write_all(&[*b]).is_err() {
                break;
            }
            if done_rx.recv_timeout(Duration::from_millis(10)).is_ok() {
                break;
            }
        }
    });

    let timeouts = RemoteCheckpointTimeouts {
        get_state: Duration::from_millis(60),
        ..RemoteCheckpointTimeouts::default()
    };
    let driver = RemoteCudaCheckpointDriver::with_timeouts(client, timeouts);
    let t0 = Instant::now();
    let err = driver.get_state(10).unwrap_err();
    let elapsed = t0.elapsed();
    assert!(matches!(
        err,
        CudaDriverError::OperationFailed { tgid: 10, .. }
    ));
    assert!(
        elapsed >= Duration::from_millis(45) && elapsed < Duration::from_secs(1),
        "expected trickle deadline around 60ms, got {elapsed:?}"
    );
    assert!(driver.is_poisoned());

    let t1 = Instant::now();
    assert!(driver.get_state(10).is_err());
    assert!(t1.elapsed() < Duration::from_millis(50));

    let _ = done_tx.send(());
    drop(driver);
    handle.join().unwrap();
}

#[test]
fn write_timeout_when_peer_never_reads_poisons() {
    let (mut client, _server) = UnixStream::pair().unwrap();
    // Fill the socket send buffer completely so the request write blocks until the deadline.
    client.set_nonblocking(true).unwrap();
    let chunk = [0xAAu8; 65536];
    loop {
        match client.write(&chunk) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("prefill write failed: {e}"),
        }
    }
    loop {
        match client.write(&[0xAA]) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("prefill tail write failed: {e}"),
        }
    }
    client.set_nonblocking(false).unwrap();

    let timeouts = RemoteCheckpointTimeouts {
        get_state: Duration::from_millis(60),
        ..RemoteCheckpointTimeouts::default()
    };
    let driver = RemoteCudaCheckpointDriver::with_timeouts(client, timeouts);
    let t0 = Instant::now();
    let err = driver.get_state(10).unwrap_err();
    let elapsed = t0.elapsed();
    assert!(
        matches!(
            &err,
            CudaDriverError::OperationFailed { tgid: 10, reason }
                if reason.contains("write timed out")
        ),
        "unexpected error: {err:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(45) && elapsed < Duration::from_secs(1),
        "expected write timeout around 60ms, got {elapsed:?}"
    );
    assert!(driver.is_poisoned());

    let t1 = Instant::now();
    assert!(driver.get_state(10).is_err());
    assert!(t1.elapsed() < Duration::from_millis(50));
}

#[test]
fn restore_thread_id_none_over_the_wire() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let handle = thread::spawn(move || {
        let req = read_one_request(&mut server);
        let resp = Response {
            seq: req.seq,
            op: Some(CheckpointOp::GetRestoreThreadId),
            body: ResponseBody::RestoreThreadId(None),
        }
        .encode()
        .unwrap();
        server.write_all(&resp).unwrap();
    });

    let driver = RemoteCudaCheckpointDriver::new(client);
    assert_eq!(driver.get_restore_thread_id(10).unwrap(), None);
    assert!(!driver.is_poisoned());
    handle.join().unwrap();
}

fn live_cycle(
    driver: &mut RemoteCudaCheckpointDriver<UnixStream>,
    pid: u32,
) -> Result<u32, String> {
    let mut ctrl = MockSandboxProcessControl::new(0, 0);
    let expect = |driver: &RemoteCudaCheckpointDriver<UnixStream>, want| match driver.get_state(pid)
    {
        Ok(state) if state == want => Ok(()),
        other => Err(format!("expected {want:?}, got {other:?}")),
    };
    expect(driver, CuCheckpointState::Running)?;
    driver
        .lock_process(pid, Duration::from_secs(10))
        .map_err(|e| format!("lock: {e:?}"))?;
    expect(driver, CuCheckpointState::Locked)?;
    let restore_tid = driver
        .get_restore_thread_id(pid)
        .map_err(|e| format!("restore thread id: {e:?}"))?
        .ok_or("no restore thread id")?;
    let artifact = driver
        .checkpoint_process(pid, CheckpointStorageMode::GuestRam, &mut ctrl, None)
        .map_err(|e| format!("checkpoint: {e:?}"))?;
    if artifact.tgid != pid || artifact.guest_ram_bytes != 0 {
        return Err(format!("unexpected artifact {artifact:?}"));
    }
    expect(driver, CuCheckpointState::Checkpointed)?;
    driver
        .restore_process(pid, &artifact, &DeviceRemapping::default(), &mut ctrl, None)
        .map_err(|e| format!("restore: {e:?}"))?;
    expect(driver, CuCheckpointState::Locked)?;
    driver
        .unlock_process(pid)
        .map_err(|e| format!("unlock: {e:?}"))?;
    expect(driver, CuCheckpointState::Running)?;
    Ok(restore_tid)
}

fn live_rescue(sock: &Path, pid: u32) {
    let stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("live_rescue: connect to {} failed: {err}", sock.display());
            return;
        }
    };
    let mut driver = RemoteCudaCheckpointDriver::new(stream);
    let mut ctrl = MockSandboxProcessControl::new(0, 0);
    let state = match driver.get_state(pid) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("live_rescue: get_state({pid}) failed: {err:?}");
            return;
        }
    };
    match state {
        CuCheckpointState::Checkpointed => {
            let artifact = CheckpointArtifact {
                tgid: pid,
                opaque_driver_bytes: Vec::new(),
                guest_ram_bytes: 0,
                custom_extents: Vec::new(),
            };
            if let Err(err) =
                driver.restore_process(pid, &artifact, &DeviceRemapping::default(), &mut ctrl, None)
            {
                eprintln!("live_rescue: restore({pid}) failed: {err:?}");
                return;
            }
            if let Err(err) = driver.unlock_process(pid) {
                eprintln!("live_rescue: unlock({pid}) failed: {err:?}");
            }
        }
        CuCheckpointState::Locked => {
            if let Err(err) = driver.unlock_process(pid) {
                eprintln!("live_rescue: unlock({pid}) failed: {err:?}");
            }
        }
        CuCheckpointState::Running => {}
        CuCheckpointState::Failed => {
            eprintln!("live_rescue: pid {pid} is in Failed state; cannot restore or unlock");
        }
    }
}

struct LiveRescueGuard<'a> {
    sock: &'a Path,
    pid: u32,
    armed: bool,
}

impl Drop for LiveRescueGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            live_rescue(self.sock, self.pid);
        }
    }
}

/// Live test gated by `RVISOR_REQUIRE_CUDA_CHECKPOINT=1` and `RVISOR_CUDA_CHECKPOINT_PID=<pid>`:
/// the callee process issues the calls through the real `libcuda.so.1`. A failed or panicking
/// cycle restores and unlocks the target over a fresh connection before the test finishes.
#[test]
fn live_real_callee_roundtrip() {
    if std::env::var_os("RVISOR_REQUIRE_CUDA_CHECKPOINT").is_none_or(|v| v != "1") {
        println!("skipping live_real_callee_roundtrip (RVISOR_REQUIRE_CUDA_CHECKPOINT != 1)");
        return;
    }
    let pid: u32 = std::env::var("RVISOR_CUDA_CHECKPOINT_PID")
        .expect("RVISOR_REQUIRE_CUDA_CHECKPOINT=1 requires RVISOR_CUDA_CHECKPOINT_PID")
        .trim()
        .parse()
        .expect("RVISOR_CUDA_CHECKPOINT_PID must be a valid u32");

    let tmp = UniqueTempDir::new("remote-ckpt-live");
    let sock = tmp.path.join("callee.sock");
    let _child = spawn_callee(&sock, &[]);
    let mut rescue = LiveRescueGuard {
        sock: &sock,
        pid,
        armed: true,
    };
    let stream = UnixStream::connect(&sock).expect("connect to callee socket");
    let mut driver = RemoteCudaCheckpointDriver::new(stream);

    let pause = Instant::now();
    let result = live_cycle(&mut driver, pid);
    let pause_ms = pause.elapsed().as_secs_f64() * 1000.0;
    let poisoned = driver.is_poisoned();
    drop(driver);
    if result.is_ok() {
        rescue.armed = false;
    }
    drop(rescue);
    let restore_tid = result.expect("live cycle");
    assert!(!poisoned);
    println!(
        "live remote cycle on pid {pid}: get-state->get-state {pause_ms:.2} ms, restore thread Some({restore_tid})"
    );
}
