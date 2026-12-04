use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobMeta, BlobStore, ColdBootSpec, IndexEnvelope, IndexKind,
    LocalDirStore,
};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_kernel_abi::errno::Errno;
use rvisor_protocol::{
    Attempt, BlobId, JobId, PlacementEpoch, SnapshotMode, SnapshotParts, SpawnMode,
    WardenControlMessage, WardenExec, WardenExecResult, WardenSnapshot, WardenStartFromManifest,
};
use rvisor_warden_control::{
    DEFAULT_MAX_FRAME_PAYLOAD_LEN, WardenControlServer, read_frame, write_frame,
};
use rvisor_warden_gpu::nvidia::GateState;
use rvisor_warden_gpu::passthrough::PassthroughError;
use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxGpus};
use rvisor_warden_gpuio::cli::parse_cli_args;
use rvisor_warden_gpuio::server::{BrokerServer, BrokerShutdownHandle, FnExecutor};

use super::{
    SandboxEnding, SnapshotReply, SupervisorWake, start_sandbox_from_manifest, take_snapshot,
    take_snapshot_with_store,
};
use crate::cli::ControlSocketArgs;
use crate::error::warden_error_codes;
use crate::fs_mount::SandboxFsConfig;
use crate::gpu_snapshot::GPU_RESUME_STALL_TIMEOUT_MS;
use crate::image::resolve_cold_boot_from_store;
use crate::runtime::{PlatformBackend, RunningSandbox, ensure_host_initialized};

#[cfg(target_arch = "x86_64")]
const GUEST_TARGET: &str = "x86_64-unknown-linux-musl";
#[cfg(target_arch = "aarch64")]
const GUEST_TARGET: &str = "aarch64-unknown-linux-musl";

static BROKER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-warden-fence-{label}-{}-{id}",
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

fn build_stub_elf(tmp: &TempDir) -> PathBuf {
    static BIN_BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    let bytes = BIN_BYTES.get_or_init(|| {
        let build_dir = TempDir::new("stub-build");
        let out = build_dir.path().join("gpu_ckpt_stub");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/gpu_ckpt_stub.rs");
        let status = Command::new("rustc")
            .args(["--edition=2024", "--target", GUEST_TARGET])
            .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
            .args(["-C", "relocation-model=static", "-O", "-o"])
            .arg(&out)
            .arg(&src)
            .stdin(Stdio::null())
            .status()
            .expect("run rustc for gpu_ckpt_stub");
        assert!(status.success(), "rustc failed building gpu_ckpt_stub");
        fs::read(&out).expect("read compiled gpu_ckpt_stub")
    });
    let dst = tmp.path().join("gpu_ckpt_stub");
    fs::write(&dst, bytes).expect("write gpu_ckpt_stub");
    dst
}

fn standin_card_info(fd: i32, request: u64, block: &mut [u8]) -> Result<i32, i32> {
    const CARD_INFO_SIZE: usize = 72;
    let node = fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|_| Errno::ENOTTY.raw())?;
    let card_info = (3 << 30) | ((32 * CARD_INFO_SIZE as u64) << 16) | (0x46 << 8) | 0xC8;
    if !node.ends_with("nvidiactl") {
        return Err(Errno::ENOTTY.raw());
    }
    if request != card_info {
        return rvisor_warden_gpu::sandbox::standin_uuid_check(
            request,
            block,
            0x300,
            "GPU-0a0b0c0d-0e0f-1011-1213-141516171819",
        );
    }
    if block.len() != 32 * CARD_INFO_SIZE {
        return Err(Errno::ENOTTY.raw());
    }
    block.fill(0);
    let e = &mut block[0..CARD_INFO_SIZE];
    e[0] = 1;
    e[8] = 3;
    e[12..14].copy_from_slice(&0x10DEu16.to_le_bytes());
    e[14..16].copy_from_slice(&0x2330u16.to_le_bytes());
    e[16..20].copy_from_slice(&0x300u32.to_le_bytes());
    e[20..22].copy_from_slice(&43u16.to_le_bytes());
    e[48..56].copy_from_slice(&(80u64 << 30).to_le_bytes());
    e[56..60].copy_from_slice(&3u32.to_le_bytes());
    e[60..65].copy_from_slice(b"nvhst");
    Ok(0)
}

struct StandinBroker {
    gpus: SandboxGpus,
    shutdown: BrokerShutdownHandle,
    broker_thread: Option<thread::JoinHandle<()>>,
}

impl Drop for StandinBroker {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.broker_thread.take() {
            let _ = t.join();
        }
    }
}

struct StandinGpuEnv {
    tmp: TempDir,
    dev: PathBuf,
    blobs: PathBuf,
}

impl StandinGpuEnv {
    fn spawn_broker(tmp: &Path, dev: &Path, sock_name: &str) -> StandinBroker {
        // Give each stand-in broker a distinct fixed arena base (matching `tests/gpu_snapshot.rs`
        // and `tests/gpu_handover.rs`) so sequential in-process brokers never collide at
        // `DEFAULT_ARENA_BASE` on arm64/x86_64.
        static NEXT_ARENA_BASE: AtomicU64 = AtomicU64::new(0x0000_3100_0000_0000);
        let arena_base = NEXT_ARENA_BASE.fetch_add(4 << 20, Ordering::Relaxed);
        let arena_base_str = arena_base.to_string();
        let sock = tmp.join(sock_name);
        let opts = parse_cli_args([
            "--socket",
            sock.to_str().unwrap(),
            "--arena-base",
            &arena_base_str,
            "--arena-size",
            "4194304",
            "--workers",
            "2",
            "--allow-prefix",
            dev.to_str().unwrap(),
        ])
        .unwrap()
        .unwrap();
        let server =
            BrokerServer::bind_with_executor(opts.config, Arc::new(FnExecutor(standin_card_info)))
                .expect("bind stand-in broker");
        let shutdown = server.shutdown_handle();
        let broker_thread = thread::spawn(move || {
            let _ = server.run();
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(Instant::now() < deadline, "broker socket did not appear");
            thread::sleep(Duration::from_millis(5));
        }

        let mut flags = GpuFlags::default();
        flags
            .set("--gpu-broker", sock.to_str().unwrap().into())
            .unwrap();
        flags.set("--nvidia-driver", "580.196.11".into()).unwrap();
        flags
            .set("--nvidia-dev-dir", dev.to_str().unwrap().into())
            .unwrap();
        flags
            .set(
                "--nvidia-gpu",
                "minor=3,id=0x300,uuid=GPU-0a0b0c0d-0e0f-1011-1213-141516171819,pci=0000:03:00.0,pci-id=10de:2330,vram=85899345920,model=NVIDIA H100 80GB HBM3".into(),
            )
            .unwrap();
        let gpus = flags.resolve().unwrap().unwrap();

        StandinBroker {
            gpus,
            shutdown,
            broker_thread: Some(broker_thread),
        }
    }

    fn fresh_broker(&self, sock_name: &str) -> StandinBroker {
        Self::spawn_broker(self.tmp.path(), &self.dev, sock_name)
    }

    fn launch_sandbox_with_gpus(
        &self,
        gpus: &SandboxGpus,
        init_mode: &str,
        quiesce_cfg: &str,
        resume_cfg: &str,
    ) -> RunningSandbox {
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&self.blobs).unwrap());
        let root = self.tmp.path().join("rootfs");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("tmp")).unwrap();
        let elf = build_stub_elf(&self.tmp);
        for rel in ["bin/init", "usr/bin/rvisor-gpu-checkpoint"] {
            let dst = root.join(rel);
            fs::copy(&elf, &dst).unwrap();
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("etc/ckpt-quiesce"), quiesce_cfg).unwrap();
        fs::write(root.join("etc/ckpt-resume"), resume_cfg).unwrap();

        let image = ingest_dir(
            store.as_ref(),
            &root,
            ImageConfig::default(),
            &IngestOptions::default(),
        )
        .expect("ingest stub rootfs")
        .image_id;
        let spec_blob = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["/bin/init".into(), init_mode.into()],
                env: vec!["PATH=/usr/bin:/bin".into()],
                tty: false,
                options: Default::default(),
            })
            .unwrap()
            .0;

        let (boot, _) = resolve_cold_boot_from_store(&store, &spec_blob, false).unwrap();
        let sandbox = RunningSandbox::launch_with_fs(
            PlatformBackend::host_default(),
            boot,
            SandboxFsConfig {
                gpus: Some(gpus.clone()),
                ..SandboxFsConfig::default()
            },
        )
        .expect("launch sandbox");

        if init_mode == "hold-gpu-fd" {
            let proxy = sandbox
                .installed_gpus_weak()
                .expect("installed_gpus")
                .upgrade()
                .expect("live gpus")
                .nvidia_proxy()
                .expect("nvidia_proxy")
                .clone();
            let deadline = Instant::now() + Duration::from_secs(10);
            while proxy.passthrough().open_fds().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "guest did not open /dev/nvidiactl"
                );
                thread::sleep(Duration::from_millis(5));
            }
        } else {
            let probe = sandbox.executor.exec(WardenExec {
                argv: vec!["rvisor-gpu-checkpoint".into(), "probe-gpu-open".into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: 5_000,
            });
            assert!(
                matches!(probe, WardenExecResult::Exited { exit_code: 0, .. }),
                "pre-fence open must succeed: {probe:?}"
            );
        }

        sandbox
    }

    fn new(label: &str) -> Self {
        let _ = ensure_host_initialized();
        let tmp = TempDir::new(label);
        let dev = tmp.path().join("dev");
        fs::create_dir_all(&dev).unwrap();
        for name in ["nvidiactl", "nvidia-uvm", "nvidia3"] {
            let status = Command::new("mkfifo").arg(dev.join(name)).status().unwrap();
            assert!(status.success(), "mkfifo {name}");
        }
        let blobs = tmp.path().join("blobs");

        Self { tmp, dev, blobs }
    }
}

fn run_fence_case(
    label: &str,
    init_mode: &str,
    quiesce_cfg: &str,
    resume_cfg: &str,
) -> (
    SnapshotReply,
    GateState,
    bool,
    rvisor_kernel_sys::TaskExit,
    bool,
) {
    let _guard = BROKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = StandinGpuEnv::new(label);
    let broker = env.fresh_broker("gpuio.sock");
    let sandbox = env.launch_sandbox_with_gpus(&broker.gpus, init_mode, quiesce_cfg, resume_cfg);

    let proxy = sandbox
        .installed_gpus_weak()
        .expect("installed_gpus")
        .upgrade()
        .expect("live gpus")
        .nvidia_proxy()
        .expect("nvidia_proxy")
        .clone();

    let snapshotter = sandbox.live_snapshotter();
    let ending = SandboxEnding::default();
    let wake = SupervisorWake::default();
    let mut reply_slot: Option<SnapshotReply> = None;
    take_snapshot(
        &env.blobs,
        &snapshotter,
        &sandbox.executor,
        Some(&broker.gpus),
        &sandbox.installed_gpus_weak(),
        JobId::new(21, 1),
        WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
        },
        &ending,
        &wake,
        &sandbox.console_output(),
        &mut |r| reply_slot = Some(r),
    );

    let gate_state = proxy.gate().state();
    let open_ctl_fenced = matches!(proxy.open_ctl(2), Err(PassthroughError::Fenced));
    let guest_exit = sandbox
        .task_control()
        .wait_exit(Duration::from_secs(5))
        .expect("failed resume must kill init");
    let forced_terminate = wake.take_events().forced_terminate;

    let _ = sandbox.send_sigkill();
    drop(sandbox);

    (
        reply_slot.expect("take_snapshot must reply"),
        gate_state,
        open_ctl_fenced,
        guest_exit,
        forced_terminate,
    )
}

fn assert_fenced_and_terminated(
    gate_state: GateState,
    open_ctl_fenced: bool,
    guest_exit: rvisor_kernel_sys::TaskExit,
    forced_terminate: bool,
) {
    assert_eq!(gate_state, GateState::Fenced, "proxy gate must be fenced");
    assert!(open_ctl_fenced, "proxy.open_ctl must fail with Fenced");
    assert_eq!(
        guest_exit,
        rvisor_kernel_sys::TaskExit::Signaled {
            signo: rvisor_kernel_abi::signal::SIGKILL,
            core_dump: false,
        }
    );
    assert!(
        forced_terminate,
        "fence_and_terminate_sandbox must request forced termination"
    );
}

#[test]
fn gpu_take_snapshot_fences_proxy_on_live_resume_failure() {
    let (reply, gate, ctl_fenced, guest_exit, term) = run_fence_case(
        "live-resume-fail",
        "idle",
        "0\nok: quiesce\n",
        "1\nfailed: live resume error\n",
    );
    let (code, msg) = reply.expect_err("expected snapshot error");
    assert_eq!(code, warden_error_codes::SNAPSHOT_FAILED);
    assert!(
        msg.contains("resume") && msg.contains("failed: live resume error"),
        "{msg}"
    );
    assert_fenced_and_terminated(gate, ctl_fenced, guest_exit, term);
}

#[test]
fn gpu_take_snapshot_fences_proxy_on_rollback_resume_failure() {
    let (reply, gate, ctl_fenced, guest_exit, term) = run_fence_case(
        "rollback-resume-fail",
        "hold-gpu-fd",
        "0\nok: quiesce\n",
        "1\nfailed: rollback resume error\n",
    );
    let (code, msg) = reply.expect_err("expected snapshot+rollback error");
    assert_eq!(code, warden_error_codes::SNAPSHOT_FAILED);
    assert!(
        msg.contains("refused") || msg.contains("unsupported"),
        "missing snapshot error: {msg}"
    );
    assert!(
        msg.contains("rollback") && msg.contains("failed: rollback resume error"),
        "missing rollback error: {msg}"
    );
    assert_fenced_and_terminated(gate, ctl_fenced, guest_exit, term);
}

#[test]
fn gpu_take_snapshot_fences_proxy_on_quiesce_exit1_rollback_failure() {
    let (reply, gate, ctl_fenced, guest_exit, term) = run_fence_case(
        "quiesce-exit1-rollback-fail",
        "idle",
        "1\nfailed: partial quiesce\n",
        "1\nfailed: resume after partial quiesce\n",
    );
    let (code, msg) = reply.expect_err("expected quiesce+rollback error");
    assert_eq!(code, warden_error_codes::SNAPSHOT_FAILED);
    assert!(
        msg.contains("quiesce") && msg.contains("failed: partial quiesce"),
        "missing quiesce error: {msg}"
    );
    assert!(
        msg.contains("rollback") && msg.contains("failed: resume after partial quiesce"),
        "missing rollback error: {msg}"
    );
    assert_fenced_and_terminated(gate, ctl_fenced, guest_exit, term);
}

#[test]
fn gpu_take_snapshot_fork_with_mounted_volumes_refuses_before_quiesce() {
    let _guard = BROKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = StandinGpuEnv::new("gpu-vol-fork-precheck");
    let broker = env.fresh_broker("gpuio.sock");
    let sandbox = env.launch_sandbox_with_gpus(
        &broker.gpus,
        "idle",
        "1\nfailed: quiesce must not run\n",
        "1\nfailed: resume must not run\n",
    );
    let proxy = sandbox
        .installed_gpus_weak()
        .expect("installed_gpus")
        .upgrade()
        .expect("live gpus")
        .nvidia_proxy()
        .expect("nvidia_proxy")
        .clone();

    let snapshotter = sandbox.live_snapshotter().with_mounted_volumes_for_test();
    let ending = SandboxEnding::default();
    let wake = SupervisorWake::default();
    let mut reply_slot: Option<SnapshotReply> = None;
    take_snapshot(
        &env.blobs,
        &snapshotter,
        &sandbox.executor,
        Some(&broker.gpus),
        &sandbox.installed_gpus_weak(),
        JobId::new(22, 1),
        WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
        },
        &ending,
        &wake,
        &sandbox.console_output(),
        &mut |r| reply_slot = Some(r),
    );

    let (code, msg) = reply_slot
        .expect("take_snapshot must reply")
        .expect_err("Fork snapshot with mounted volumes must be refused");
    assert_eq!(code, warden_error_codes::SNAPSHOT_FAILED);
    assert!(
        msg.contains("mounted shared volumes"),
        "expected mounted shared volumes refusal, got: {msg}"
    );
    assert!(
        !msg.contains("quiesce must not run"),
        "GPU quiesce must not run before volume mode refusal: {msg}"
    );
    assert_eq!(
        proxy.gate().state(),
        GateState::Open,
        "GPU proxy must remain open when Fork is refused pre-quiesce"
    );

    // Confirm `rvisor-gpu-checkpoint quiesce` never ran inside the guest.
    let probe = sandbox.executor.exec(WardenExec {
        argv: vec!["rvisor-gpu-checkpoint".into(), "probe-helper-log".into()],
        env: Vec::new(),
        workdir: None,
        timeout_ms: 5_000,
    });
    assert!(
        matches!(probe, WardenExecResult::Exited { exit_code: 0, .. }),
        "rvisor-gpu-checkpoint quiesce must not have been invoked: {probe:?}"
    );

    let _ = sandbox.send_sigkill();
    drop(sandbox);
}

#[test]
fn gpu_restore_defers_guestfs_events_until_resume_succeeds() {
    let _guard = BROKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = StandinGpuEnv::new("gpu-defer-guestfs-events");

    let capture_manifest = |tag: &str, resume_cfg: &str, job_id: JobId| {
        let broker = env.fresh_broker(&format!("gpuio-cap-{tag}.sock"));
        let sandbox =
            env.launch_sandbox_with_gpus(&broker.gpus, "idle", "0\nok: quiesce\n", resume_cfg);
        let snapshotter = sandbox.live_snapshotter();
        let ending = SandboxEnding::default();
        let wake = SupervisorWake::default();
        let mut reply_slot: Option<SnapshotReply> = None;
        take_snapshot(
            &env.blobs,
            &snapshotter,
            &sandbox.executor,
            Some(&broker.gpus),
            &sandbox.installed_gpus_weak(),
            job_id,
            WardenSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
            },
            &ending,
            &wake,
            &sandbox.console_output(),
            &mut |r| {
                reply_slot = Some(r);
                ending.request();
            },
        );
        let committed = reply_slot
            .expect("take_snapshot must reply")
            .expect("Stop GPU snapshot must succeed");
        let gpus_weak = sandbox.installed_gpus_weak().expect("installed_gpus");
        let _ = sandbox.send_sigkill();
        drop(snapshotter);
        drop(sandbox);
        assert!(
            gpus_weak.upgrade().is_none(),
            "InstalledSandboxGpus leaked after drop(sandbox) in capture_manifest({tag})"
        );
        drop(broker);
        committed.manifest
    };

    let make_args = |sock: PathBuf, gpus: SandboxGpus| ControlSocketArgs {
        control_socket: sock,
        blob_dir: env.blobs.clone(),
        exit_journal: env.tmp.path().join("exit.journal"),
        pager_socket: None,
        platform: PlatformBackend::host_default(),
        nic_socket: None,
        net_policy_enforced: false,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: Some(gpus),
        gpu_resume_stall_ms: GPU_RESUME_STALL_TIMEOUT_MS,
        export_root: None,
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: Vec::new(),
    };

    let admit_start_req =
        |server: &WardenControlServer, client: &mut UnixStream, req: &WardenStartFromManifest| {
            write_frame(client, 1, &WardenControlMessage::StartFromManifest(*req))
                .expect("send StartFromManifest");
            let _ = server
                .recv_command_timeout(Duration::from_secs(3))
                .expect("recv start")
                .expect("start request");
        };

    let orig_job = JobId::new(23, 1);
    let clone_job = JobId::new(23, 2);

    // 1. Failed GPU checkpoint resume must NOT fire `record_resume` or `record_clone`.
    let fail_manifest = capture_manifest("fail", "check-events-and-fail\n", orig_job);
    for (label, mode, target_job) in [
        ("resume-fail", SpawnMode::Resume, orig_job),
        ("clone-fail", SpawnMode::Clone, clone_job),
    ] {
        let broker = env.fresh_broker(&format!("gpuio-{label}.sock"));
        let sock = env.tmp.path().join(format!("ctrl-{label}.sock"));
        let server = WardenControlServer::bind(&sock).expect("bind control server");
        let mut client = UnixStream::connect(server.socket_path()).expect("connect control");
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let req = WardenStartFromManifest {
            job_id: target_job,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(2),
            manifest: fail_manifest,
            spec_blob: BlobId::ZERO,
            mode,
            lease_deadline_ms: 30_000,
        };
        admit_start_req(&server, &mut client, &req);
        let args = make_args(sock, broker.gpus.clone());
        let res = start_sandbox_from_manifest(&args, &req, &None, &server, &|| false)
            .expect("failed GPU resume reports via control server and returns Ok(None)");
        assert!(
            res.is_none(),
            "{label}: expected Ok(None) on GPU resume failure"
        );

        let (_hdr, msg) = read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .expect("read Error frame")
            .expect("Error frame present");
        let WardenControlMessage::Error { message, .. } = msg else {
            panic!("{label}: expected Error frame, got {msg:?}");
        };
        assert!(
            message.contains("cloned 0") && message.contains("resumed 0"),
            "{label}: guestfs events must stay 0 before GPU resume completes, got: {message}"
        );
        server.shutdown();
        drop(broker);
    }

    // 2. Successful GPU checkpoint resume keeps events at 0 during `rvisor-gpu-checkpoint resume`
    //    and fires `record_resume` / `record_clone` once GPU resume returns Ok.
    let ok_manifest = capture_manifest("ok", "check-events-and-succeed\n", orig_job);
    for (label, mode, target_job, expected_resumed, expected_cloned) in [
        ("resume-ok", SpawnMode::Resume, orig_job, 1u64, 0u64),
        ("clone-ok", SpawnMode::Clone, clone_job, 0u64, 1u64),
    ] {
        let broker = env.fresh_broker(&format!("gpuio-{label}.sock"));
        let sock = env.tmp.path().join(format!("ctrl-{label}.sock"));
        let server = WardenControlServer::bind(&sock).expect("bind control server");
        let req = WardenStartFromManifest {
            job_id: target_job,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(2),
            manifest: ok_manifest,
            spec_blob: BlobId::ZERO,
            mode,
            lease_deadline_ms: 30_000,
        };
        let args = make_args(sock, broker.gpus.clone());
        let sandbox = start_sandbox_from_manifest(&args, &req, &None, &server, &|| false)
            .expect("successful GPU resume must return Ok")
            .expect("successful GPU resume must return Some(sandbox)");
        let events = sandbox.guestfs().events_snapshot();
        assert_eq!(
            events.resumed, expected_resumed,
            "{label}: unexpected resumed counter: {events:?}"
        );
        assert_eq!(
            events.cloned, expected_cloned,
            "{label}: unexpected cloned counter: {events:?}"
        );
        let gpus_weak = sandbox.installed_gpus_weak().expect("installed_gpus");
        let _ = sandbox.send_sigkill();
        drop(sandbox);
        assert!(
            gpus_weak.upgrade().is_none(),
            "InstalledSandboxGpus leaked after drop(sandbox) in {label}"
        );
        server.shutdown();
        drop(broker);
    }
}

struct TestGate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl TestGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            open: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn open(&self) {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }

    fn wait(&self, timeout: Duration, label: &str) {
        let mut g = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while !*g {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for gate `{label}`");
            let (next, _) = self
                .cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
    }
}

/// Deterministic Phase 2 `BlobStore` wrapper for GPU Fork snapshot overlap and
/// error-path tests. Passes `pack_gpu_snapshot_meta` (`put_data`) and Phase 1
/// image exports through untouched while gating or failing a specific Phase 2
/// `IndexKind` (`TableImage` or `SnapshotManifest`).
struct GatedPhase2BlobStore {
    inner: LocalDirStore,
    block_on_kind: Option<IndexKind>,
    fail_on_kind: Option<IndexKind>,
    entered: Arc<TestGate>,
    release: Arc<TestGate>,
    manifest_puts: Arc<AtomicUsize>,
}

impl BlobStore for GatedPhase2BlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if id.tag.class() == BlobClass::Index
            && let Ok(env) = IndexEnvelope::decode(data)
        {
            if env.kind == IndexKind::Manifest {
                self.manifest_puts.fetch_add(1, Ordering::Relaxed);
            }
            if self.block_on_kind == Some(env.kind) {
                self.entered.open();
                self.release
                    .wait(Duration::from_secs(10), "release_phase2_store");
            }
            if self.fail_on_kind == Some(env.kind) {
                return Err(BlobError::Io(std::io::Error::other(
                    "injected phase2 disk full",
                )));
            }
        }
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

fn read_helper_log(sandbox: &RunningSandbox) -> Option<String> {
    let probe = sandbox.executor.exec(WardenExec {
        argv: vec!["rvisor-gpu-checkpoint".into(), "probe-helper-log".into()],
        env: Vec::new(),
        workdir: None,
        timeout_ms: 5_000,
    });
    match probe {
        WardenExecResult::Exited {
            exit_code: 1,
            stdout,
            ..
        } => {
            let text = String::from_utf8_lossy(&stdout);
            text.lines()
                .find_map(|l| l.strip_prefix("HELPER_LOG_PRESENT:"))
                .map(str::to_owned)
        }
        WardenExecResult::Exited { exit_code: 0, .. } => None,
        other => panic!("unexpected probe-helper-log result: {other:?}"),
    }
}

#[test]
fn gpu_fork_snapshot_resumes_gpu_before_phase2_blob_writes_finish() {
    let _guard = BROKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = StandinGpuEnv::new("gpu-fork-overlap");
    let broker = env.fresh_broker("gpuio.sock");
    let sandbox =
        env.launch_sandbox_with_gpus(&broker.gpus, "idle", "0\nok: quiesce\n", "0\nok: resume\n");
    let gpus_weak = sandbox.installed_gpus_weak().expect("installed_gpus");
    let proxy = gpus_weak
        .upgrade()
        .expect("live gpus")
        .nvidia_proxy()
        .expect("nvidia_proxy")
        .clone();

    let entered = TestGate::new();
    let release = TestGate::new();
    let manifest_puts = Arc::new(AtomicUsize::new(0));
    let slow_store: Arc<dyn BlobStore> = Arc::new(GatedPhase2BlobStore {
        inner: LocalDirStore::open(&env.blobs).unwrap(),
        block_on_kind: Some(IndexKind::Manifest),
        fail_on_kind: None,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        manifest_puts: Arc::clone(&manifest_puts),
    });

    let snapshotter = sandbox.live_snapshotter();
    let executor = sandbox.executor.clone();
    let gpus_for_snap = broker.gpus.clone();
    let installed_for_snap = sandbox.installed_gpus_weak();
    let console_output = sandbox.console_output();
    let ending = Arc::new(SandboxEnding::default());
    let wake = Arc::new(SupervisorWake::default());
    let (reply_tx, reply_rx) = mpsc::channel::<SnapshotReply>();

    let snap_thread = {
        let ending = Arc::clone(&ending);
        let wake = Arc::clone(&wake);
        thread::spawn(move || {
            take_snapshot_with_store(
                slow_store,
                &snapshotter,
                &executor,
                Some(&gpus_for_snap),
                &installed_for_snap,
                JobId::new(24, 1),
                WardenSnapshot {
                    epoch: PlacementEpoch(1),
                    mode: SnapshotMode::Fork,
                    parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
                },
                &ending,
                &wake,
                &console_output,
                &mut |r| {
                    let _ = reply_tx.send(r);
                },
            );
        })
    };

    // Wait until Phase 2 is actively blocked on the slow BlobStore manifest write.
    entered.wait(Duration::from_secs(10), "phase2_manifest_blocked");

    // While Phase 2 is STILL blocked, `rvisor-gpu-checkpoint resume` must already
    // run inside the guest (overlapping GPU resume/execution with Phase 2).
    let deadline = Instant::now() + Duration::from_secs(10);
    let log_during_phase2 = loop {
        if let Some(log) = read_helper_log(&sandbox)
            && log.contains("quiesce")
            && log.contains("resume")
        {
            break log;
        }
        assert!(
            Instant::now() < deadline,
            "run_gpu_checkpoint_resume did not run while Phase 2 BlobStore write was blocked"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(
        log_during_phase2.contains("resume"),
        "expected resume call while Phase 2 blocked: {log_during_phase2}"
    );
    // SnapshotCommitted must NOT be acknowledged until Phase 2 actually commits.
    assert!(
        matches!(reply_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "SnapshotCommitted must wait for Phase 2 durability"
    );

    // Unblock Phase 2 and verify SnapshotCommitted succeeds without double-resuming.
    release.open();
    let reply = reply_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("take_snapshot must reply after Phase 2 unblocks");
    snap_thread.join().expect("snapshot thread panicked");
    assert!(reply.is_ok(), "Fork GPU snapshot must succeed: {reply:?}");
    assert_eq!(manifest_puts.load(Ordering::Relaxed), 1);

    let final_log = read_helper_log(&sandbox).expect("helper log must exist");
    let resume_count = final_log
        .split(';')
        .filter(|entry| entry.starts_with("resume"))
        .count();
    assert_eq!(
        resume_count, 1,
        "GPU resume must run exactly once (no double-resume): {final_log}"
    );
    assert_eq!(proxy.gate().state(), GateState::Open);
    assert!(!wake.take_events().forced_terminate);

    drop(proxy);
    let _ = sandbox.send_sigkill();
    drop(sandbox);
    assert!(
        gpus_weak.upgrade().is_none(),
        "InstalledSandboxGpus leaked after drop(sandbox)"
    );
}

#[test]
fn gpu_fork_snapshot_phase2_error_after_gpu_resumed_keeps_sandbox_healthy_without_double_resume() {
    let _guard = BROKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = StandinGpuEnv::new("gpu-fork-phase2-err");
    let broker = env.fresh_broker("gpuio.sock");
    let sandbox =
        env.launch_sandbox_with_gpus(&broker.gpus, "idle", "0\nok: quiesce\n", "0\nok: resume\n");
    let gpus_weak = sandbox.installed_gpus_weak().expect("installed_gpus");
    let proxy = gpus_weak
        .upgrade()
        .expect("live gpus")
        .nvidia_proxy()
        .expect("nvidia_proxy")
        .clone();

    let entered = TestGate::new();
    let release = TestGate::new();
    release.open();
    let fail_store: Arc<dyn BlobStore> = Arc::new(GatedPhase2BlobStore {
        inner: LocalDirStore::open(&env.blobs).unwrap(),
        block_on_kind: None,
        fail_on_kind: Some(IndexKind::Manifest),
        entered,
        release,
        manifest_puts: Arc::new(AtomicUsize::new(0)),
    });

    let snapshotter = sandbox.live_snapshotter();
    let ending = SandboxEnding::default();
    let wake = SupervisorWake::default();
    let mut reply_slot: Option<SnapshotReply> = None;
    take_snapshot_with_store(
        fail_store,
        &snapshotter,
        &sandbox.executor,
        Some(&broker.gpus),
        &sandbox.installed_gpus_weak(),
        JobId::new(24, 2),
        WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
        },
        &ending,
        &wake,
        &sandbox.console_output(),
        &mut |r| reply_slot = Some(r),
    );

    let (code, msg) = reply_slot
        .expect("take_snapshot must reply")
        .expect_err("Phase 2 store error must return snapshot error");
    assert_eq!(code, warden_error_codes::SNAPSHOT_FAILED);
    assert!(
        msg.contains("injected phase2 disk full"),
        "expected Phase 2 store error, got: {msg}"
    );
    assert!(
        !msg.contains("rollback"),
        "must not run rollback resume after GPU already resumed: {msg}"
    );

    // Sandbox must remain healthy, unfenced, and running with exactly one resume call.
    assert_eq!(proxy.gate().state(), GateState::Open);
    assert!(!wake.take_events().forced_terminate);
    let probe = sandbox.executor.exec(WardenExec {
        argv: vec!["rvisor-gpu-checkpoint".into(), "probe-gpu-open".into()],
        env: Vec::new(),
        workdir: None,
        timeout_ms: 5_000,
    });
    assert!(
        matches!(probe, WardenExecResult::Exited { exit_code: 0, .. }),
        "healthy sandbox must still open /dev/nvidiactl after Phase 2 error: {probe:?}"
    );
    let log = read_helper_log(&sandbox).expect("helper log must exist");
    let resume_count = log
        .split(';')
        .filter(|entry| entry.starts_with("resume"))
        .count();
    assert_eq!(
        resume_count, 1,
        "GPU resume must have run exactly once (no double-resume): {log}"
    );

    // Subsequent healthy Fork snapshot onto the real LocalDirStore must succeed.
    let mut retry_reply: Option<SnapshotReply> = None;
    take_snapshot(
        &env.blobs,
        &snapshotter,
        &sandbox.executor,
        Some(&broker.gpus),
        &sandbox.installed_gpus_weak(),
        JobId::new(24, 2),
        WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
        },
        &ending,
        &wake,
        &sandbox.console_output(),
        &mut |r| retry_reply = Some(r),
    );
    assert!(
        retry_reply.expect("retry reply").is_ok(),
        "subsequent Fork GPU snapshot must succeed after Phase 2 failure"
    );

    drop(proxy);
    drop(snapshotter);
    let _ = sandbox.send_sigkill();
    drop(sandbox);
    assert!(
        gpus_weak.upgrade().is_none(),
        "InstalledSandboxGpus leaked after drop(sandbox)"
    );
}

#[test]
fn gpu_fork_snapshot_resume_failure_fences_while_phase2_blocked_and_discards_snapshot() {
    let _guard = BROKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = StandinGpuEnv::new("gpu-fork-resume-fail");
    let broker = env.fresh_broker("gpuio.sock");
    let sandbox = env.launch_sandbox_with_gpus(
        &broker.gpus,
        "idle",
        "0\nok: quiesce\n",
        "1\nfailed: overlap resume error\n",
    );
    let gpus_weak = sandbox.installed_gpus_weak().expect("installed_gpus");
    let proxy = gpus_weak
        .upgrade()
        .expect("live gpus")
        .nvidia_proxy()
        .expect("nvidia_proxy")
        .clone();

    let entered = TestGate::new();
    let release = TestGate::new();
    let manifest_puts = Arc::new(AtomicUsize::new(0));
    let slow_store: Arc<dyn BlobStore> = Arc::new(GatedPhase2BlobStore {
        inner: LocalDirStore::open(&env.blobs).unwrap(),
        block_on_kind: Some(IndexKind::TableImageIndex),
        fail_on_kind: None,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        manifest_puts: Arc::clone(&manifest_puts),
    });

    let snapshotter = sandbox.live_snapshotter();
    let executor = sandbox.executor.clone();
    let gpus_for_snap = broker.gpus.clone();
    let installed_for_snap = sandbox.installed_gpus_weak();
    let console_output = sandbox.console_output();
    let ending = Arc::new(SandboxEnding::default());
    let wake = Arc::new(SupervisorWake::default());
    let (reply_tx, reply_rx) = mpsc::channel::<SnapshotReply>();

    let snap_thread = {
        let ending = Arc::clone(&ending);
        let wake = Arc::clone(&wake);
        thread::spawn(move || {
            take_snapshot_with_store(
                slow_store,
                &snapshotter,
                &executor,
                Some(&gpus_for_snap),
                &installed_for_snap,
                JobId::new(24, 3),
                WardenSnapshot {
                    epoch: PlacementEpoch(1),
                    mode: SnapshotMode::Fork,
                    parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
                },
                &ending,
                &wake,
                &console_output,
                &mut |r| {
                    let _ = reply_tx.send(r);
                },
            );
        })
    };

    // Wait for GPU resume failure to fence the proxy immediately (even if Phase 2
    // is still blocked in TableImage). Because `cancelled = true` happens-before
    // `fence_and_terminate_sandbox`, opening `release` afterwards is guaranteed to
    // abort Phase 2 before `SnapshotManifest` is ever written.
    let deadline = Instant::now() + Duration::from_secs(10);
    while proxy.gate().state() != GateState::Fenced {
        assert!(
            Instant::now() < deadline,
            "failed GPU resume must fence proxy even while Phase 2 is blocked"
        );
        thread::sleep(Duration::from_millis(5));
    }
    release.open();

    let reply = reply_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("take_snapshot must reply after resume failure");
    snap_thread.join().expect("snapshot thread panicked");

    let (code, msg) = reply.expect_err("failed GPU resume must return error");
    assert_eq!(code, warden_error_codes::SNAPSHOT_FAILED);
    assert!(
        msg.contains("resume") && msg.contains("failed: overlap resume error"),
        "expected resume error, got: {msg}"
    );
    assert_eq!(
        manifest_puts.load(Ordering::Relaxed),
        0,
        "aborted snapshot must not commit a SnapshotManifest"
    );

    let gate_state = proxy.gate().state();
    let open_ctl_fenced = matches!(proxy.open_ctl(2), Err(PassthroughError::Fenced));
    let guest_exit = sandbox
        .task_control()
        .wait_exit(Duration::from_secs(5))
        .expect("failed resume must kill init");
    let forced_terminate = wake.take_events().forced_terminate;
    assert_fenced_and_terminated(gate_state, open_ctl_fenced, guest_exit, forced_terminate);

    drop(proxy);
    let _ = sandbox.send_sigkill();
    drop(sandbox);
    assert!(
        gpus_weak.upgrade().is_none(),
        "InstalledSandboxGpus leaked after drop(sandbox)"
    );
}
