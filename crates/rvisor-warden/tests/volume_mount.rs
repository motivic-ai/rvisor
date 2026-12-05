#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for shared volume mounts in `rvisor-warden`.
//!
//! Exercises the full path:
//! guest syscall -> `VolumeFs` in warden `Vfs` -> `SharedVolumeMount` ->
//! `RelayVolumeTransport` over `WardenPagerBlobStore::volume_relay_call` ->
//! `PagerDaemon` with `SocketVolumeRelayBackend` -> real `rvisor-infra-volume` process.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobId, BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore, VolumeMountSpec, hex_encode,
};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_infra_volume::{VolumeClient, VolumeConfig, VolumeRequest, VolumeResponse};
use rvisor_kernel_abi::signal::SIGTERM;
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, PlacementEpoch,
    RuntimeControlMessage, RuntimeSnapshot, RuntimeStartColdBoot, RuntimeStartFromManifest,
    RuntimeStatus, RuntimeTerminate, SnapshotMode, SnapshotParts as ProtoSnapshotParts, SpawnMode,
};
use rvisor_warden::fs_mount::SandboxFsConfig;
use rvisor_warden::image::resolve_image_boot;
use rvisor_warden::pager_session::{
    WardenPagerBlobStore, WardenPagerBudget, WardenPagerReconnectConfig,
};
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};
use rvisor_warden_control::{ExitJournal, error_codes};
use rvisor_warden_snapshot::{
    CaptureOptions, RestoreOptions, SnapshotError, SnapshotManifest, SnapshotParts,
    VolumeMountManifestEntry,
};
use rvisor_worker_pager::{
    PagerBlobStore, PagerConfig, PagerDaemon, SandboxRegistration, SocketVolumeRelayBackend,
};

const CHILD_TIMEOUT: Duration = Duration::from_secs(60);
const PATTERN_LEN: usize = 300_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-warden-vol-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn spawn_piped(mut cmd: Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child");
        Self(Some(child))
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn wait_output(mut self, timeout: Duration) -> Output {
        let deadline = Instant::now() + timeout;
        let mut child = self.0.take().expect("child running");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let out_t = thread::spawn(move || {
            let mut v = Vec::new();
            let _ = stdout.read_to_end(&mut v);
            v
        });
        let err_t = thread::spawn(move || {
            let mut v = Vec::new();
            let _ = stderr.read_to_end(&mut v);
            v
        });
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child timed out after {timeout:?}");
            }
            thread::sleep(Duration::from_millis(2));
        };
        Output {
            status,
            stdout: out_t.join().unwrap_or_default(),
            stderr: err_t.join().unwrap_or_default(),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn volume_io_fixture() -> PathBuf {
    let subdir = if cfg!(target_arch = "x86_64") {
        "x86_64-linux-musl"
    } else {
        "aarch64-linux-musl"
    };
    let path = workspace_root()
        .join("target")
        .join("fixtures")
        .join(subdir)
        .join("volume-io");
    assert!(
        path.is_file(),
        "missing fixture {}: run `cargo xtask fixtures` (or `cargo xtask linux-test rvisor-warden volume_mount`)",
        path.display()
    );
    path
}

fn volume_server_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let warden_bin = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"));
        let target_profile_dir = warden_bin
            .parent()
            .expect("CARGO_BIN_EXE_rvisor-warden parent")
            .to_path_buf();
        let bin_path = target_profile_dir.join("rvisor-infra-volume");
        let is_release = target_profile_dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| name == "release");

        let mut cmd = Command::new(env!("CARGO"));
        cmd.current_dir(workspace_root()).args([
            "build",
            "-p",
            "rvisor-infra-volume",
            "--bin",
            "rvisor-infra-volume",
        ]);
        if is_release {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("build rvisor-infra-volume binary");
        assert!(
            status.success(),
            "failed to build rvisor-infra-volume: {status}"
        );
        assert!(
            bin_path.is_file(),
            "expected built binary at {}",
            bin_path.display()
        );
        bin_path
    })
}

struct TestCluster {
    blob_dir: PathBuf,
    cache_dir: PathBuf,
    pager_sock: PathBuf,
    vol_addr: SocketAddr,
    store: Arc<LocalDirStore>,
    pager: Option<PagerDaemon>,
    volume_proc: ChildGuard,
    image_id: BlobId,
    volume_id: u64,
    // Dropped last so child processes and pager close before deleting the temp directory.
    _tmp: TempDir,
}

impl TestCluster {
    fn start(label: &str, volume_id: u64) -> Self {
        let tmp = TempDir::new(label);
        let blob_dir = tmp.path().join("blobs");
        let state_dir = tmp.path().join("vol-state");
        let cache_dir = tmp.path().join("pager-cache");
        let addr_file = tmp.path().join("volume.addr");
        let pager_sock = tmp.path().join("pager.sock");
        fs::create_dir_all(&blob_dir).expect("create blob_dir");

        // Build an RVIM image containing `/bin/volume-io`.
        let root = tmp.path().join("rootfs");
        for d in ["bin", "tmp", "mnt"] {
            fs::create_dir_all(root.join(d)).expect("create rootfs dir");
        }
        let fixture = volume_io_fixture();
        let guest_bin = root.join("bin/volume-io");
        fs::copy(&fixture, &guest_bin).expect("copy volume-io fixture");
        fs::set_permissions(&guest_bin, fs::Permissions::from_mode(0o755)).expect("chmod fixture");

        let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
        let image_id = ingest_dir(
            store.as_ref(),
            &root,
            ImageConfig {
                env: vec!["PATH=/bin".into()],
                ..ImageConfig::default()
            },
            &IngestOptions::default(),
        )
        .expect("ingest image")
        .image_id;

        // Spawn real `rvisor-infra-volume` listening on port 0.
        let mut child = Command::new(volume_server_bin())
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
        let volume_proc = ChildGuard::new(child);

        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read rvisor-infra-volume listening line");
        let vol_addr: SocketAddr = line
            .trim()
            .strip_prefix("listening=")
            .unwrap_or_else(|| panic!("unexpected volume server stdout: {line:?}"))
            .parse()
            .expect("valid SocketAddr");

        // Create the shared volume via VolumeClient.
        let mut admin = VolumeClient::connect_tcp(vol_addr).expect("connect VolumeClient");
        let resp = admin
            .call(
                0,
                1,
                VolumeRequest::CreateVolume {
                    volume_id,
                    config: VolumeConfig {
                        tenant_id: 1,
                        ..VolumeConfig::default()
                    },
                },
            )
            .expect("CreateVolume RPC");
        assert!(matches!(resp, VolumeResponse::VolumeCreated { .. }));

        // Start in-test PagerDaemon with SocketVolumeRelayBackend pointing at the real volume server.
        let pager = PagerDaemon::new(
            PagerConfig::new(&cache_dir),
            Arc::clone(&store) as Arc<dyn PagerBlobStore>,
        )
        .expect("start PagerDaemon")
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr.to_string()).expect("parse relay addr"),
        ));
        pager.bind_unix(&pager_sock).expect("bind pager unix sock");

        Self {
            blob_dir,
            cache_dir,
            pager_sock,
            vol_addr,
            store,
            pager: Some(pager),
            volume_proc,
            image_id,
            volume_id,
            _tmp: tmp,
        }
    }

    fn register_job(&self, job: JobId, allow_volume: bool) {
        self.register_job_at_epoch(job, PlacementEpoch(1), allow_volume);
    }

    fn register_job_at_epoch(&self, job: JobId, epoch: PlacementEpoch, allow_volume: bool) {
        let pager = self.pager.as_ref().expect("pager running");
        pager.unregister_sandbox(job);
        let mut reg = SandboxRegistration::new(job, 1, epoch);
        if allow_volume {
            reg = reg.with_volume_allowlist(vec![self.volume_id]);
        }
        pager.register_sandbox(reg).expect("register sandbox");
    }

    fn restart_pager(&mut self, jobs: &[(JobId, bool)]) {
        if let Some(old) = self.pager.take() {
            old.shutdown();
            drop(old);
        }
        let pager = PagerDaemon::new(
            PagerConfig::new(&self.cache_dir),
            Arc::clone(&self.store) as Arc<dyn PagerBlobStore>,
        )
        .expect("restart PagerDaemon")
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&self.vol_addr.to_string()).expect("parse relay addr"),
        ));
        for &(job, allow_volume) in jobs {
            let mut reg = SandboxRegistration::new(job, 1, PlacementEpoch(1));
            if allow_volume {
                reg = reg.with_volume_allowlist(vec![self.volume_id]);
            }
            pager.register_sandbox(reg).expect("re-register sandbox");
        }
        pager
            .bind_unix(&self.pager_sock)
            .expect("rebind pager unix sock");
        self.pager = Some(pager);
    }

    fn warden_cmd(&self, job: JobId, volume_spec: &str, guest_args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
        cmd.args([
            "--image",
            &hex_encode(&self.image_id.to_bytes()),
            "--pager-socket",
            self.pager_sock.to_str().unwrap(),
            "--job-id",
            &job.to_string(),
            "--volume",
            volume_spec,
            "--",
            "/bin/volume-io",
        ]);
        cmd.args(guest_args);
        cmd
    }

    fn run_guest(&self, job: JobId, volume_spec: &str, guest_args: &[&str]) -> Output {
        ChildGuard::spawn_piped(self.warden_cmd(job, volume_spec, guest_args))
            .wait_output(CHILD_TIMEOUT)
    }

    fn put_spec(&self, guest_args: &[&str]) -> BlobId {
        self.put_spec_with_options(guest_args, ColdBootOptions::default())
    }

    fn put_spec_with_options(&self, guest_args: &[&str], options: ColdBootOptions) -> BlobId {
        let mut argv = Vec::with_capacity(guest_args.len() + 1);
        argv.push("/bin/volume-io".to_owned());
        argv.extend(guest_args.iter().map(|s| (*s).to_owned()));
        let spec = ColdBootSpec {
            image: self.image_id,
            argv,
            env: vec![],
            tty: false,
            options,
        };
        let (spec_id, _) = self
            .store
            .put_cold_boot_spec(&spec)
            .expect("put cold boot spec");
        spec_id
    }
}

fn assert_ok(label: &str, out: &Output) {
    assert!(
        out.status.success(),
        "{label} failed: status={}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn guest_write_read_stat_readdir_and_readonly_across_wardens() {
    let cluster = TestCluster::start("rw-ro", 42);
    let job_a = JobId::new(1, 101);
    let job_b = JobId::new(1, 102);
    let job_c = JobId::new(1, 103);
    cluster.register_job(job_a, true);
    cluster.register_job(job_b, true);
    cluster.register_job(job_c, true);

    let rw_spec = format!("{},/mnt/vol", cluster.volume_id);
    let ro_spec = format!("{},/mnt/vol,ro", cluster.volume_id);
    let len_str = PATTERN_LEN.to_string();

    // Guest A creates a directory and writes a >1 extent pattern file, closes it, and exits 0.
    let out_a = cluster.run_guest(
        job_a,
        &rw_spec,
        &["write-pattern", "/mnt/vol/sub", "big.bin", &len_str],
    );
    assert_ok("guest A write-pattern", &out_a);

    // Guest B (different job id) verifies stat size, readdir, and exact bytes.
    let out_b = cluster.run_guest(
        job_b,
        &rw_spec,
        &["verify-pattern", "/mnt/vol/sub", "big.bin", &len_str],
    );
    assert_ok("guest B verify-pattern", &out_b);

    // Guest C with `,ro` can read but writes/creates fail with EROFS.
    let out_c = cluster.run_guest(
        job_c,
        &ro_spec,
        &["check-ro", "/mnt/vol/sub/big.bin", "/mnt/vol/sub/nope.bin"],
    );
    assert_ok("guest C check-ro", &out_c);
}

#[test]
fn unallowed_job_fails_to_mount_before_running_guest() {
    let cluster = TestCluster::start("unallowed", 43);
    let denied_job = JobId::new(1, 201);
    cluster.register_job(denied_job, false);

    let spec = format!("{},/mnt/vol", cluster.volume_id);
    let out = cluster.run_guest(denied_job, &spec, &["ready-sleep"]);
    assert!(
        !out.status.success(),
        "expected unallowed job to fail before running guest"
    );
    assert!(
        out.stdout.is_empty(),
        "guest must not have run when mount failed; stdout={:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("volume")
            && (stderr.contains("permission")
                || stderr.contains("denied")
                || stderr.contains("not authorized")
                || stderr.contains("allowlist")),
        "expected clear authorization error on stderr, got: {stderr:?}"
    );
}

#[test]
fn unlink_observed_across_wardens() {
    // Note: `rename(2)` against a real `rvisor-infra-volume` currently returns `EIO` because
    // `rvisor-infra-volume` replies `VolumeResponse::Unit` while `rvisor-warden-volume` expects
    // `VolumeResponse::Attr` (outside this crate's scope); test `unlink` end-to-end here.
    let cluster = TestCluster::start("unlink", 44);
    let job_a = JobId::new(1, 301);
    let job_b = JobId::new(1, 302);
    cluster.register_job(job_a, true);
    cluster.register_job(job_b, true);

    let spec = format!("{},/mnt/vol", cluster.volume_id);
    let len_str = "65537";

    let out_keep = cluster.run_guest(
        job_a,
        &spec,
        &["write-pattern", "/mnt/vol/ops", "keep.bin", len_str],
    );
    assert_ok("write keep.bin", &out_keep);

    let out_drop = cluster.run_guest(
        job_a,
        &spec,
        &["write-pattern", "/mnt/vol/ops", "drop.tmp", "4096"],
    );
    assert_ok("write drop.tmp", &out_drop);

    let out_unlink = cluster.run_guest(job_a, &spec, &["unlink-file", "/mnt/vol/ops/drop.tmp"]);
    assert_ok("unlink drop.tmp", &out_unlink);

    let out_verify = cluster.run_guest(
        job_b,
        &spec,
        &[
            "verify-absent",
            "/mnt/vol/ops",
            "drop.tmp",
            "keep.bin",
            len_str,
        ],
    );
    assert_ok("verify unlink across wardens", &out_verify);
}

#[test]
fn concurrent_writer_and_reader_and_two_concurrent_writers() {
    let cluster = TestCluster::start("concurrent", 45);
    let job_writer = JobId::new(1, 401);
    let job_reader = JobId::new(1, 402);
    let job_check = JobId::new(1, 403);
    let job_w1 = JobId::new(1, 404);
    let job_w2 = JobId::new(1, 405);
    for j in [job_writer, job_reader, job_check, job_w1, job_w2] {
        cluster.register_job(j, true);
    }

    let spec = format!("{},/mnt/vol", cluster.volume_id);

    // Part 1: writer A appends records while reader B repeatedly opens, reads, and closes.
    let writer_child = ChildGuard::spawn_piped(cluster.warden_cmd(
        job_writer,
        &spec,
        &[
            "append-writer",
            "/mnt/vol/stream.log",
            "1",
            "20",
            "15",
            "--done",
            "/mnt/vol/stream.done",
        ],
    ));
    let reader_child = ChildGuard::spawn_piped(cluster.warden_cmd(
        job_reader,
        &spec,
        &[
            "poll-reader",
            "/mnt/vol/stream.log",
            "/mnt/vol/stream.done",
            "2",
        ],
    ));

    let out_writer = writer_child.wait_output(CHILD_TIMEOUT);
    let out_reader = reader_child.wait_output(CHILD_TIMEOUT);
    assert_ok("concurrent writer A", &out_writer);
    assert_ok("concurrent reader B", &out_reader);

    let out_final = cluster.run_guest(
        job_check,
        &spec,
        &["verify-records", "/mnt/vol/stream.log", "1", "20"],
    );
    assert_ok("final reader after writer A", &out_final);

    // Part 2: two concurrent writers appending to the same file at once.
    // Note: `rvisor-kernel-fs` `flock`/`fcntl` locks are sandbox-local only and not wired to
    // `VolumeFs`/`SharedVolumeMount::lock` yet, so the two writers serialize each append with a
    // volume-backed `O_CREAT|O_EXCL` lockfile to exercise cross-mount writes and lease recalls.
    let w1_child = ChildGuard::spawn_piped(cluster.warden_cmd(
        job_w1,
        &spec,
        &[
            "append-writer",
            "/mnt/vol/shared.log",
            "1",
            "15",
            "0",
            "/mnt/vol/shared.lock",
        ],
    ));
    let w2_child = ChildGuard::spawn_piped(cluster.warden_cmd(
        job_w2,
        &spec,
        &[
            "append-writer",
            "/mnt/vol/shared.log",
            "2",
            "15",
            "0",
            "/mnt/vol/shared.lock",
        ],
    ));
    let out_w1 = w1_child.wait_output(CHILD_TIMEOUT);
    let out_w2 = w2_child.wait_output(CHILD_TIMEOUT);
    assert_ok("concurrent writer 1", &out_w1);
    assert_ok("concurrent writer 2", &out_w2);

    let out_verify = cluster.run_guest(
        job_check,
        &spec,
        &["verify-records", "/mnt/vol/shared.log", "1,2", "15"],
    );
    assert_ok("verify two concurrent writers", &out_verify);
}

#[test]
fn failed_final_publish_makes_direct_warden_exit_nonzero() {
    let mut cluster = TestCluster::start("publish-fail", 46);
    let job = JobId::new(1, 501);
    cluster.register_job(job, true);

    let spec = format!("{},/mnt/vol", cluster.volume_id);
    let mut child = cluster
        .warden_cmd(
            job,
            &spec,
            &["write-unclosed-wait", "/mnt/vol/unclosed.bin"],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn warden");

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut guard = ChildGuard::new(child);

    // Wait until the guest has written dirty data to its open volume file and printed `ready`.
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read ready line");
    assert_eq!(line.trim(), "ready");

    // Kill the volume service while the guest holds dirty unpublished data, then let the guest exit.
    cluster.volume_proc.kill_and_reap();
    let _ = stdin.write_all(b"go\n");
    drop(stdin);

    let err_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let deadline = Instant::now() + CHILD_TIMEOUT;
    let status = loop {
        if let Some(st) = guard.0.as_mut().unwrap().try_wait().expect("try_wait") {
            let _ = guard.0.take();
            break st;
        }
        assert!(Instant::now() < deadline, "warden did not exit");
        thread::sleep(Duration::from_millis(5));
    };
    let stderr_text = err_t.join().unwrap_or_default();

    assert!(
        !status.success(),
        "direct warden must exit non-zero when final volume publish fails; stderr={stderr_text:?}"
    );
    assert!(
        stderr_text.contains("publish") || stderr_text.contains("sync_mount"),
        "expected publish failure diagnostic on stderr, got: {stderr_text:?}"
    );
}

#[test]
fn live_snapshot_refused_while_volume_mounted() {
    let cluster = TestCluster::start("snap-refuse", 47);
    let job = JobId::new(1, 601);
    cluster.register_job(job, true);

    let pager = Arc::new(
        WardenPagerBlobStore::connect_unix(
            job,
            &cluster.pager_sock,
            WardenPagerBudget::default(),
            WardenPagerReconnectConfig::default(),
        )
        .expect("connect WardenPagerBlobStore"),
    );
    let store: Arc<dyn BlobStore> = pager.clone();
    let boot = resolve_image_boot(
        &store,
        &cluster.image_id,
        vec!["/bin/volume-io".into(), "ready-sleep".into()],
        &[],
    )
    .expect("resolve image boot");

    let fs = SandboxFsConfig {
        volume_mounts: vec![VolumeMountSpec {
            volume_id: cluster.volume_id,
            path: "/mnt/vol".into(),
            read_only: false,
        }],
        volume_pager: Some(pager),
        volume_placement_epoch: PlacementEpoch(1),
        ..SandboxFsConfig::for_job(job)
    };
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs).expect("launch sandbox");

    let snap_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&cluster.blob_dir).expect("open snap store"));
    let arch = if cfg!(target_arch = "x86_64") {
        HostArch::X86_64
    } else {
        HostArch::Arm64
    };

    let combinations = [
        SnapshotParts::MEMORY,
        SnapshotParts::FS_AND_MEMORY,
        SnapshotParts(SnapshotParts::MEMORY.0 | SnapshotParts::GPU.0),
        SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
        SnapshotParts::FILESYSTEM,
    ];
    for parts in combinations {
        let mut opts = CaptureOptions::durable_full(job, arch);
        opts.parts = parts;
        let err = sandbox
            .snapshot_live(&snap_store, opts)
            .expect_err(&format!("snapshot must fail closed for parts={parts:?}"));
        if parts.contains(SnapshotParts::MEMORY) && !parts.contains(SnapshotParts::GPU) {
            assert!(
                matches!(
                    err,
                    rvisor_warden::error::WardenError::Snapshot(SnapshotError::InvalidArgument(
                        ref msg
                    )) if msg.contains("mounted shared volumes")
                ),
                "expected mounted shared volumes refusal for parts={parts:?}, got {err:?}"
            );
        } else {
            // `GPU` without `gpu_meta` or `FILESYSTEM` without `MEMORY` fails closed earlier;
            // `FsSnapshotGuard` unit tests cover `check_for_parts` directly for every bitmask.
            assert!(
                matches!(err, rvisor_warden::error::WardenError::Snapshot(_)),
                "expected snapshot refusal for parts={parts:?}, got {err:?}"
            );
        }
    }

    let _ = sandbox.send_sigkill();
    let comp = sandbox
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("sandbox exited after SIGKILL");
    assert_eq!(comp.live_frames_after_teardown, 0);
}

#[test]
fn pager_restart_survives_mid_volume_io() {
    let mut cluster = TestCluster::start("pager-restart", 48);
    let job_a = JobId::new(1, 701);
    let job_b = JobId::new(1, 702);
    cluster.register_job(job_a, true);

    let spec = format!("{},/mnt/vol", cluster.volume_id);
    let len_str = PATTERN_LEN.to_string();
    let mut child = cluster
        .warden_cmd(
            job_a,
            &spec,
            &[
                "pager-restart-io",
                "/mnt/vol/restart",
                "part1.bin",
                &len_str,
                "part2.bin",
                &len_str,
            ],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn warden");

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut guard = ChildGuard::new(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read ready line");
    assert_eq!(line.trim(), "ready");

    // Restart PagerDaemon on the same Unix socket while the guest holds an open dirty file.
    cluster.restart_pager(&[(job_a, true), (job_b, true)]);
    let _ = stdin.write_all(b"go\n");
    drop(stdin);

    let err_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + CHILD_TIMEOUT;
    let status = loop {
        if let Some(st) = guard.0.as_mut().unwrap().try_wait().expect("try_wait") {
            let _ = guard.0.take();
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "warden did not exit after pager restart"
        );
        thread::sleep(Duration::from_millis(5));
    };
    let stderr_text = err_t.join().unwrap_or_default();
    assert!(
        status.success(),
        "guest volume I/O must survive pager restart; status={status}, stderr={stderr_text:?}"
    );

    // Second warden verifies both pre-restart and post-restart files published cleanly.
    let out1 = cluster.run_guest(
        job_b,
        &spec,
        &["verify-pattern", "/mnt/vol/restart", "part1.bin", &len_str],
    );
    assert_ok("verify part1.bin after pager restart", &out1);
    let out2 = cluster.run_guest(
        job_b,
        &spec,
        &["verify-pattern", "/mnt/vol/restart", "part2.bin", &len_str],
    );
    assert_ok("verify part2.bin after pager restart", &out2);
}

#[test]
fn symlink_mountpoint_into_reserved_path_refused_before_guest_runs() {
    let cluster = TestCluster::start("symlink-mount", 49);
    let job = JobId::new(1, 801);
    cluster.register_job(job, true);

    // Build an RVIM image containing `/mnt/safe -> /run/rvisor`.
    let root = cluster._tmp.path().join("symlink-rootfs");
    for d in ["bin", "tmp", "mnt"] {
        fs::create_dir_all(root.join(d)).expect("create rootfs dir");
    }
    let guest_bin = root.join("bin/volume-io");
    fs::copy(volume_io_fixture(), &guest_bin).expect("copy volume-io fixture");
    fs::set_permissions(&guest_bin, fs::Permissions::from_mode(0o755)).expect("chmod fixture");
    symlink("/run/rvisor", root.join("mnt/safe")).expect("create symlink /mnt/safe -> /run/rvisor");

    let symlink_image_id = ingest_dir(
        cluster.store.as_ref(),
        &root,
        ImageConfig {
            env: vec!["PATH=/bin".into()],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest symlink image")
    .image_id;

    for mount_path in ["/mnt/safe", "/mnt/safe/sub"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
        cmd.args([
            "--image",
            &hex_encode(&symlink_image_id.to_bytes()),
            "--pager-socket",
            cluster.pager_sock.to_str().unwrap(),
            "--job-id",
            &job.to_string(),
            "--volume",
            &format!("{},{mount_path}", cluster.volume_id),
            "--",
            "/bin/volume-io",
            "ready-sleep",
        ]);
        let out = ChildGuard::spawn_piped(cmd).wait_output(CHILD_TIMEOUT);
        assert!(
            !out.status.success(),
            "mount on {mount_path} traversing symlink must be refused"
        );
        assert!(
            out.stdout.is_empty(),
            "guest must not run when mount on {mount_path} is refused; stdout={:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("symlink"),
            "expected symlink refusal on stderr for {mount_path}, got: {stderr:?}"
        );
    }
}

#[test]
fn restore_with_fs_refuses_non_empty_volume_mounts() {
    let cluster = TestCluster::start("restore-vol-refuse", 50);
    let job = JobId::new(1, 901);
    let store: Arc<dyn BlobStore> = Arc::clone(&cluster.store) as Arc<dyn BlobStore>;
    let boot = resolve_image_boot(
        &store,
        &cluster.image_id,
        vec!["/bin/volume-io".into(), "ready-sleep".into()],
        &[],
    )
    .expect("resolve image boot");

    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, SandboxFsConfig::for_job(job))
            .expect("launch sandbox without volumes");

    let arch = if cfg!(target_arch = "x86_64") {
        HostArch::X86_64
    } else {
        HostArch::Arm64
    };
    let snap = sandbox
        .snapshot_live(&store, CaptureOptions::durable_full(job, arch))
        .expect("capture live snapshot");

    let fs_override = SandboxFsConfig {
        volume_mounts: vec![VolumeMountSpec {
            volume_id: cluster.volume_id,
            path: "/mnt/vol".into(),
            read_only: false,
        }],
        ..SandboxFsConfig::for_job(job)
    };
    let err = RunningSandbox::restore_on_backend_with_fs(
        PlatformBackend::Auto,
        &store,
        &snap.manifest_id,
        RestoreOptions::resume(1),
        fs_override,
    )
    .err()
    .expect("restore_on_backend_with_fs must refuse non-empty volume_mounts");
    assert!(
        matches!(
            err,
            rvisor_warden::error::WardenError::Snapshot(SnapshotError::InvalidArgument(ref msg))
                if msg.contains("mounted shared volumes")
        ),
        "expected SnapshotError::InvalidArgument for mounted shared volumes, got {err:?}"
    );

    let _ = sandbox.send_sigkill();
    let comp = sandbox
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("sandbox exited after SIGKILL");
    assert_eq!(comp.live_frames_after_teardown, 0);
}

fn connect_control_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => {
                s.set_read_timeout(Some(CHILD_TIMEOUT)).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("connect {} timed out: {e}", sock.display()),
        }
    }
}

fn read_control_frame(stream: &mut UnixStream) -> (FrameHeader, RuntimeControlMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
    }
    RuntimeControlMessage::decode_frame(&full).expect("decode warden frame")
}

struct ControlWarden {
    child: ChildGuard,
    conn: Option<UnixStream>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    stderr_thread: Option<JoinHandle<String>>,
    exit_journal: PathBuf,
}

impl ControlWarden {
    fn spawn(cluster: &TestCluster, tag: &str, volume_spec: &str) -> Self {
        Self::spawn_with_volumes(cluster, tag, &[volume_spec])
    }

    fn spawn_with_volumes(cluster: &TestCluster, tag: &str, volume_specs: &[&str]) -> Self {
        let mut extra = Vec::with_capacity(volume_specs.len() * 2);
        for spec in volume_specs {
            extra.push("--volume");
            extra.push(spec);
        }
        Self::spawn_custom(cluster, tag, true, false, &extra)
    }

    fn spawn_custom(
        cluster: &TestCluster,
        tag: &str,
        with_pager: bool,
        use_job_dir: bool,
        extra_args: &[&str],
    ) -> Self {
        let dir = cluster._tmp.path().join(format!("ctl-{tag}"));
        fs::create_dir_all(&dir).expect("create control job dir");
        let sock = dir.join("warden.sock");
        let exit_journal = dir.join("exit.journal");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
        if use_job_dir {
            cmd.args([
                "--job-dir",
                dir.to_str().unwrap(),
                "--blob-dir",
                cluster.blob_dir.to_str().unwrap(),
            ]);
        } else {
            cmd.args([
                "--control-socket",
                sock.to_str().unwrap(),
                "--blob-dir",
                cluster.blob_dir.to_str().unwrap(),
                "--exit-journal",
                exit_journal.to_str().unwrap(),
            ]);
        }
        if with_pager {
            cmd.args(["--pager-socket", cluster.pager_sock.to_str().unwrap()]);
        }
        cmd.args(extra_args);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn control-socket rvisor-warden");

        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut stderr = child.stderr.take().expect("piped stderr");
        let stderr_thread = thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });
        let guard = ChildGuard::new(child);
        let conn = connect_control_with_retry(&sock, Duration::from_secs(10));

        Self {
            child: guard,
            conn: Some(conn),
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr_thread: Some(stderr_thread),
            exit_journal,
        }
    }

    fn send(&mut self, msg: &RuntimeControlMessage, corr: u64) {
        let frame = msg.encode_frame(corr).expect("encode control frame");
        self.conn
            .as_mut()
            .expect("control socket open")
            .write_all(&frame)
            .expect("write control frame");
    }

    fn recv(&mut self) -> (FrameHeader, RuntimeControlMessage) {
        read_control_frame(self.conn.as_mut().expect("control socket open"))
    }

    fn start_cold_boot(&mut self, job_id: JobId, spec_blob: BlobId, corr: u64) {
        self.send(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob,
                lease_deadline_ms: 60_000,
            }),
            corr,
        );
        let (hdr, reply) = self.recv();
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(reply, RuntimeControlMessage::Ready);
    }

    fn wait_guest_ready_line(&mut self) {
        self.wait_guest_line("ready");
    }

    fn wait_guest_line(&mut self, expected: &str) {
        let mut line = String::new();
        self.stdout
            .as_mut()
            .expect("stdout available")
            .read_line(&mut line)
            .expect("read guest line");
        assert_eq!(line.trim(), expected);
    }

    fn send_stdin_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).expect("write stdin line");
        stdin.flush().expect("flush stdin");
    }

    fn send_stdin_go_and_close(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"go\n");
        }
    }

    fn start_from_manifest(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        manifest: BlobId,
        mode: SpawnMode,
        corr: u64,
    ) -> RuntimeControlMessage {
        self.send(
            &RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch,
                manifest,
                spec_blob: BlobId::ZERO,
                mode,
                lease_deadline_ms: 60_000,
            }),
            corr,
        );
        let (hdr, reply) = self.recv();
        assert_eq!(hdr.correlation_id, corr);
        reply
    }

    fn snapshot(
        &mut self,
        epoch: PlacementEpoch,
        mode: SnapshotMode,
        corr: u64,
    ) -> RuntimeControlMessage {
        self.send(
            &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch,
                mode,
                parts: ProtoSnapshotParts::FS_AND_MEMORY,
            }),
            corr,
        );
        let (hdr, reply) = self.recv();
        assert_eq!(hdr.correlation_id, corr);
        reply
    }

    fn terminate(&mut self, corr: u64) {
        self.send(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 1_000 }),
            corr,
        );
    }

    fn recv_exited_and_verify_journal(&mut self) -> ExitRecord {
        let (_, msg) = self.recv();
        let rec = match msg {
            RuntimeControlMessage::Exited(rec) => rec,
            other => panic!("expected Exited, got {other:?}"),
        };
        // Read the journal while the control socket is still connected to prove it was
        // persisted before Exited was emitted.
        let journal = ExitJournal::read_file(&self.exit_journal)
            .expect("exit journal must exist before Exited is observed");
        assert_eq!(journal, rec);
        rec
    }

    fn finish(mut self) -> (ExitStatus, String, String) {
        self.conn.take();
        self.stdin.take();
        let stdout_thread = self.stdout.take().map(|mut reader| {
            thread::spawn(move || {
                let mut s = String::new();
                let _ = reader.read_to_string(&mut s);
                s
            })
        });
        let deadline = Instant::now() + CHILD_TIMEOUT;
        let status = loop {
            if let Some(st) = self
                .child
                .0
                .as_mut()
                .expect("child running")
                .try_wait()
                .expect("try_wait")
            {
                let _ = self.child.0.take();
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "control-socket warden timed out after {CHILD_TIMEOUT:?}"
            );
            thread::sleep(Duration::from_millis(5));
        };
        let stdout = stdout_thread
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        (status, stdout, stderr)
    }
}

impl Drop for ControlWarden {
    fn drop(&mut self) {
        self.conn.take();
        self.stdin.take();
        self.child.kill_and_reap();
        if let Some(h) = self.stderr_thread.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn control_socket_write_read_and_readonly_volume() {
    let cluster = TestCluster::start("ctl-rw-ro", 51);
    let job_a = JobId::new(1, 1001);
    let job_b = JobId::new(1, 1002);
    let job_c = JobId::new(1, 1003);
    for job in [job_a, job_b, job_c] {
        cluster.register_job(job, true);
    }

    let rw_spec = format!("{},/mnt/vol", cluster.volume_id);
    let ro_spec = format!("{},/mnt/vol,ro", cluster.volume_id);
    let len_str = PATTERN_LEN.to_string();

    // Warden A writes a multi-extent pattern over control-socket mode and exits 0.
    let spec_a = cluster.put_spec(&["write-pattern", "/mnt/vol/sub", "big.bin", &len_str]);
    let mut wa = ControlWarden::spawn(&cluster, "write", &rw_spec);
    wa.start_cold_boot(job_a, spec_a, 1);
    let rec_a = wa.recv_exited_and_verify_journal();
    assert_eq!(rec_a.job_id, job_a);
    assert_eq!((rec_a.reason, rec_a.exit_code), (ExitReason::Exited, 0));
    let (st_a, out_a, err_a) = wa.finish();
    assert!(
        st_a.success(),
        "warden A failed: stdout={out_a:?} stderr={err_a:?}"
    );

    // Warden B (different job id, control-socket mode) reads the pattern back byte-exact.
    let spec_b = cluster.put_spec(&["verify-pattern", "/mnt/vol/sub", "big.bin", &len_str]);
    let mut wb = ControlWarden::spawn(&cluster, "verify", &rw_spec);
    wb.start_cold_boot(job_b, spec_b, 1);
    let rec_b = wb.recv_exited_and_verify_journal();
    assert_eq!(rec_b.job_id, job_b);
    assert_eq!((rec_b.reason, rec_b.exit_code), (ExitReason::Exited, 0));
    let (st_b, out_b, err_b) = wb.finish();
    assert!(
        st_b.success(),
        "warden B failed: stdout={out_b:?} stderr={err_b:?}"
    );

    // Warden C mounts read-only in control-socket mode and confirms writes fail with EROFS.
    let spec_c = cluster.put_spec(&["check-ro", "/mnt/vol/sub/big.bin", "/mnt/vol/sub/nope.bin"]);
    let mut wc = ControlWarden::spawn(&cluster, "ro", &ro_spec);
    wc.start_cold_boot(job_c, spec_c, 1);
    let rec_c = wc.recv_exited_and_verify_journal();
    assert_eq!(rec_c.job_id, job_c);
    assert_eq!((rec_c.reason, rec_c.exit_code), (ExitReason::Exited, 0));
    let (st_c, out_c, err_c) = wc.finish();
    assert!(
        st_c.success(),
        "warden C failed: stdout={out_c:?} stderr={err_c:?}"
    );
}

#[test]
fn control_socket_failed_final_publish_reports_failed_minus_one() {
    let mut cluster = TestCluster::start("ctl-pub-fail", 52);
    let job = JobId::new(1, 1101);
    cluster.register_job(job, true);

    let spec = format!("{},/mnt/vol", cluster.volume_id);
    let boot_spec = cluster.put_spec(&["write-unclosed-wait", "/mnt/vol/unclosed.bin"]);
    let mut warden = ControlWarden::spawn(&cluster, "pub-fail", &spec);
    warden.start_cold_boot(job, boot_spec, 1);
    warden.wait_guest_ready_line();
    assert!(
        !warden.exit_journal.exists(),
        "exit journal must not exist while guest is running"
    );

    // Kill the volume service while the guest holds dirty unpublished data, then let it exit 0.
    cluster.volume_proc.kill_and_reap();
    warden.send_stdin_go_and_close();

    let rec = warden.recv_exited_and_verify_journal();
    assert_eq!(rec.job_id, job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Failed, -1));

    let (status, _stdout, stderr) = warden.finish();
    assert!(
        status.success(),
        "control warden exited {status}; stderr={stderr:?}"
    );
    let vol_tag = format!("volume {} (/mnt/vol)", cluster.volume_id);
    assert!(
        stderr.contains(&vol_tag) && (stderr.contains("publish") || stderr.contains("sync_mount")),
        "expected stderr naming {vol_tag:?} and publish failure, got: {stderr:?}"
    );
}

#[test]
fn control_socket_signaled_guest_with_publish_failure_reports_signaled() {
    let mut cluster = TestCluster::start("ctl-sig-pub-fail", 53);
    let job = JobId::new(1, 1201);
    cluster.register_job(job, true);

    let spec = format!("{},/mnt/vol", cluster.volume_id);
    let boot_spec = cluster.put_spec(&["write-unclosed-wait", "/mnt/vol/unclosed.bin"]);
    let mut warden = ControlWarden::spawn(&cluster, "sig-pub-fail", &spec);
    warden.start_cold_boot(job, boot_spec, 1);
    warden.wait_guest_ready_line();

    // Kill the volume service while the guest holds dirty unpublished data, then send SIGTERM
    // via Terminate with non-zero grace so the guest dies by signal while teardown publish fails.
    cluster.volume_proc.kill_and_reap();
    warden.send(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 5_000 }),
        2,
    );

    let rec = warden.recv_exited_and_verify_journal();
    assert_eq!(rec.job_id, job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Signaled, SIGTERM));

    let (status, _stdout, stderr) = warden.finish();
    assert!(
        status.success(),
        "control warden exited {status}; stderr={stderr:?}"
    );
    let vol_tag = format!("volume {} (/mnt/vol)", cluster.volume_id);
    assert!(
        stderr.contains(&vol_tag) && (stderr.contains("publish") || stderr.contains("sync_mount")),
        "expected publish failure diagnostic naming {vol_tag:?} on stderr, got: {stderr:?}"
    );
}

#[test]
fn control_socket_refuses_manifest_restore_and_live_snapshot_with_volume() {
    let cluster = TestCluster::start("ctl-snap-restore", 54);
    let job_snap = JobId::new(1, 1301);
    let job_vol = JobId::new(1, 1302);
    let job_verify = JobId::new(1, 1303);
    for job in [job_snap, job_vol, job_verify] {
        cluster.register_job(job, true);
    }

    // Capture a real manifest from a non-volume sandbox so StartFromManifest fails on volume
    // refusal rather than missing manifest.
    let store: Arc<dyn BlobStore> = Arc::clone(&cluster.store) as Arc<dyn BlobStore>;
    let boot = resolve_image_boot(
        &store,
        &cluster.image_id,
        vec!["/bin/volume-io".into(), "ready-sleep".into()],
        &[],
    )
    .expect("resolve image boot");
    let mut seed_sandbox = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        boot,
        SandboxFsConfig::for_job(job_snap),
    )
    .expect("launch seed sandbox");
    let arch = if cfg!(target_arch = "x86_64") {
        HostArch::X86_64
    } else {
        HostArch::Arm64
    };
    let snap = seed_sandbox
        .snapshot_live(&store, CaptureOptions::durable_full(job_snap, arch))
        .expect("capture seed snapshot");
    let _ = seed_sandbox.send_sigkill();
    let comp = seed_sandbox
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("seed sandbox exited");
    assert_eq!(comp.live_frames_after_teardown, 0);

    let vol_spec = format!("{},/mnt/vol", cluster.volume_id);
    let mut warden = ControlWarden::spawn(&cluster, "snap-restore", &vol_spec);

    // 1. StartFromManifest with --volume is refused and leaves the warden Idle.
    warden.send(
        &RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id: job_snap,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            manifest: snap.manifest_id,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Resume,
            lease_deadline_ms: 60_000,
        }),
        1,
    );
    let (hdr, reply) = warden.recv();
    assert_eq!(hdr.correlation_id, 1);
    match reply {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(code, error_codes::SNAPSHOT_FAILED);
            assert!(
                message.contains("mounted shared volumes"),
                "unexpected restore refusal: {message:?}"
            );
        }
        other => panic!("expected Error for StartFromManifest with volume, got {other:?}"),
    }

    warden.send(&RuntimeControlMessage::QueryStatus, 2);
    let (hdr, status) = warden.recv();
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(status, RuntimeControlMessage::Status(RuntimeStatus::Idle));

    // 2. Cold boot with --volume, then refuse Fork/Pass (blanket) and Stop (open regular file).
    let boot_spec = cluster.put_spec(&["write-unclosed-wait", "/mnt/vol/alive.bin"]);
    warden.start_cold_boot(job_vol, boot_spec, 3);
    warden.wait_guest_ready_line();

    for (corr, mode, expected_substr) in [
        (
            4,
            SnapshotMode::Fork,
            "the sandbox has mounted shared volumes",
        ),
        (
            5,
            SnapshotMode::Pass,
            "the sandbox has mounted shared volumes",
        ),
        (6, SnapshotMode::Stop, "open regular file"),
    ] {
        let reply = warden.snapshot(PlacementEpoch(1), mode, corr);
        match reply {
            RuntimeControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::SNAPSHOT_FAILED);
                assert!(
                    message.contains(expected_substr),
                    "unexpected snapshot refusal for mode={mode:?}: {message:?}"
                );
                if mode == SnapshotMode::Stop {
                    assert!(
                        message.contains("/mnt/vol"),
                        "Stop refusal should name mount path: {message:?}"
                    );
                }
            }
            other => panic!("expected snapshot refusal Error for mode={mode:?}, got {other:?}"),
        }
    }

    // Sandbox stays Running and completes normally after the refused snapshots.
    warden.send(&RuntimeControlMessage::QueryStatus, 7);
    let (hdr, status) = warden.recv();
    assert_eq!(hdr.correlation_id, 7);
    assert_eq!(
        status,
        RuntimeControlMessage::Status(RuntimeStatus::Running)
    );

    warden.send_stdin_go_and_close();
    let rec = warden.recv_exited_and_verify_journal();
    assert_eq!(rec.job_id, job_vol);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));

    let (status, out, err) = warden.finish();
    assert!(
        status.success(),
        "warden failed: stdout={out:?} stderr={err:?}"
    );

    let out_verify = cluster.run_guest(
        job_verify,
        &vol_spec,
        &["verify-pattern", "/mnt/vol", "alive.bin", "8192"],
    );
    assert_ok("verify alive.bin after refused snapshots", &out_verify);
}

struct CountingTcpProxy {
    addr: SocketAddr,
    c2s_bytes: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl CountingTcpProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy listener");
        let addr = listener.local_addr().expect("proxy local addr");
        listener
            .set_nonblocking(true)
            .expect("proxy nonblocking accept");
        let c2s_bytes = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let bytes_ref = Arc::clone(&c2s_bytes);
        let stop_ref = Arc::clone(&stop);
        let accept_thread = thread::spawn(move || {
            while !stop_ref.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(server) = TcpStream::connect(upstream) else {
                            continue;
                        };
                        let _ = client.set_nonblocking(false);
                        let _ = server.set_nonblocking(false);
                        let Ok(mut c_in) = client.try_clone() else {
                            continue;
                        };
                        let Ok(mut s_out) = server.try_clone() else {
                            continue;
                        };
                        let bytes = Arc::clone(&bytes_ref);
                        thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while let Ok(n) = c_in.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                bytes.fetch_add(n, Ordering::SeqCst);
                                if s_out.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                            let _ = s_out.shutdown(std::net::Shutdown::Write);
                        });
                        let mut s_in = server;
                        let mut c_out = client;
                        thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while let Ok(n) = s_in.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                if c_out.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                            let _ = c_out.shutdown(std::net::Shutdown::Write);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            c2s_bytes,
            stop,
            accept_thread: Some(accept_thread),
        }
    }

    fn client_to_server_bytes(&self) -> usize {
        self.c2s_bytes.load(Ordering::SeqCst)
    }
}

impl Drop for CountingTcpProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

fn run_volume_ending_snapshot_and_resume(label: &str, volume_id: u64, mode: SnapshotMode) {
    let cluster = TestCluster::start(label, volume_id);
    let job = JobId::new(9, volume_id);
    let job_verify = JobId::new(9, volume_id + 100);
    cluster.register_job_at_epoch(job, PlacementEpoch(1), true);
    cluster.register_job_at_epoch(job_verify, PlacementEpoch(1), true);
    let vol_spec = format!("{volume_id},/mnt/vol");

    let boot_spec = cluster.put_spec(&[
        "stop-resume",
        "/mnt/vol/work",
        "before.bin",
        "16384",
        "after.bin",
        "12288",
    ]);

    // 1. Source warden writes before.bin, closes it, and waits.
    let mut source = ControlWarden::spawn(&cluster, "src", &vol_spec);
    source.start_cold_boot(job, boot_spec, 1);
    source.wait_guest_ready_line();

    let committed = match source.snapshot(PlacementEpoch(1), mode, 2) {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        other => panic!("expected SnapshotCommitted for mode={mode:?}, got {other:?}"),
    };

    // Manifest must be v4 carrying the volume mount list with empty state_blob.
    let manifest =
        SnapshotManifest::load(cluster.store.as_ref(), &committed.manifest).expect("load manifest");
    assert_eq!(manifest.format_version, 4);
    assert_eq!(
        manifest.volume_mounts,
        vec![VolumeMountManifestEntry {
            volume_id,
            mount_path: "/mnt/vol".into(),
            read_only: false,
            state_blob: None,
        }]
    );

    source.terminate(3);
    let rec1 = source.recv_exited_and_verify_journal();
    assert_eq!(rec1.job_id, job);
    assert_eq!(rec1.epoch, PlacementEpoch(1));
    assert_eq!((rec1.reason, rec1.exit_code), (ExitReason::Moved, 0));
    let (st1, _out1, err1) = source.finish();
    assert!(
        st1.success(),
        "source warden exited non-zero: stderr={err1:?}"
    );

    // 2. Resume in a fresh warden process at PlacementEpoch(2).
    cluster.register_job_at_epoch(job, PlacementEpoch(2), true);
    let mut resumed = ControlWarden::spawn(&cluster, "resumed", &vol_spec);
    let reply = resumed.start_from_manifest(
        job,
        PlacementEpoch(2),
        committed.manifest,
        SpawnMode::Resume,
        10,
    );
    assert_eq!(reply, RuntimeControlMessage::Ready);

    resumed.send_stdin_go_and_close();
    resumed.wait_guest_line("resumed-ok");
    let rec2 = resumed.recv_exited_and_verify_journal();
    assert_eq!(rec2.job_id, job);
    assert_eq!(rec2.epoch, PlacementEpoch(2));
    assert_eq!((rec2.reason, rec2.exit_code), (ExitReason::Exited, 0));
    let (st2, _out2, err2) = resumed.finish();
    assert!(
        st2.success(),
        "resumed warden exited non-zero: stderr={err2:?}"
    );

    // 3. A third warden (different job) sees both files byte-exact.
    let out_before = cluster.run_guest(
        job_verify,
        &vol_spec,
        &["verify-pattern", "/mnt/vol/work", "before.bin", "16384"],
    );
    assert_ok("verify before.bin in third warden", &out_before);
    let out_after = cluster.run_guest(
        job_verify,
        &vol_spec,
        &["verify-pattern", "/mnt/vol/work", "after.bin", "12288"],
    );
    assert_ok("verify after.bin in third warden", &out_after);
}

#[test]
fn volume_stop_and_resume_preserves_data_and_inode_at_next_epoch() {
    run_volume_ending_snapshot_and_resume("vol-stop-resume", 71, SnapshotMode::Stop);
}

#[test]
fn volume_move_and_resume_preserves_data_and_inode_at_next_epoch() {
    run_volume_ending_snapshot_and_resume("vol-move-resume", 72, SnapshotMode::Move);
}

#[test]
fn volume_stop_refuses_each_held_resource_and_succeeds_after_release() {
    let cluster = TestCluster::start("vol-hold-refuse", 73);
    let vol_spec = format!("{},/mnt/vol", cluster.volume_id);

    let cases = [
        ("file", "open regular file", 1u64),
        ("dir", "open directory", 2u64),
        ("cwd", "current working directory", 3u64),
        ("lock", "advisory lock", 4u64),
    ];

    for (kind, expected_reason, seq) in cases {
        let job = JobId::new(10, seq);
        let dir = format!("/mnt/vol/case-{kind}");
        cluster.register_job_at_epoch(job, PlacementEpoch(1), true);
        let boot_spec = cluster.put_spec(&["hold-and-release", kind, &dir]);

        let mut warden = ControlWarden::spawn(&cluster, &format!("hold-{kind}"), &vol_spec);
        warden.start_cold_boot(job, boot_spec, 1);
        warden.wait_guest_ready_line();

        // First Stop snapshot must refuse and name both what is held and the mount path.
        match warden.snapshot(PlacementEpoch(1), SnapshotMode::Stop, 2) {
            RuntimeControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::SNAPSHOT_FAILED);
                assert!(
                    message.contains(expected_reason) && message.contains("/mnt/vol"),
                    "kind={kind}: expected refusal mentioning {expected_reason:?} and \"/mnt/vol\", got {message:?}"
                );
            }
            other => panic!("kind={kind}: expected Error refusal, got {other:?}"),
        }

        // Sandbox must remain Running.
        warden.send(&RuntimeControlMessage::QueryStatus, 3);
        let (hdr, status) = warden.recv();
        assert_eq!(hdr.correlation_id, 3);
        assert_eq!(
            status,
            RuntimeControlMessage::Status(RuntimeStatus::Running)
        );

        // Wake guest: it writes a new probe file on the volume, releases its hold, and signals.
        warden.send_stdin_line("go\n");
        warden.wait_guest_line("released");

        // Second Stop snapshot must now succeed.
        let committed = match warden.snapshot(PlacementEpoch(1), SnapshotMode::Stop, 4) {
            RuntimeControlMessage::SnapshotCommitted(c) => c,
            other => panic!("kind={kind}: second Stop snapshot should succeed, got {other:?}"),
        };
        warden.terminate(5);
        let rec1 = warden.recv_exited_and_verify_journal();
        assert_eq!((rec1.reason, rec1.exit_code), (ExitReason::Moved, 0));
        let (st1, _out1, err1) = warden.finish();
        assert!(st1.success(), "kind={kind}: source exit failed: {err1:?}");

        // Resume at epoch 2 and finish cleanly (guest reads back the probe written after refusal).
        cluster.register_job_at_epoch(job, PlacementEpoch(2), true);
        let mut resumed = ControlWarden::spawn(&cluster, &format!("resume-{kind}"), &vol_spec);
        let reply = resumed.start_from_manifest(
            job,
            PlacementEpoch(2),
            committed.manifest,
            SpawnMode::Resume,
            10,
        );
        assert_eq!(reply, RuntimeControlMessage::Ready);
        resumed.send_stdin_go_and_close();
        let rec2 = resumed.recv_exited_and_verify_journal();
        assert_eq!((rec2.reason, rec2.exit_code), (ExitReason::Exited, 0));
        let (st2, _out2, err2) = resumed.finish();
        assert!(st2.success(), "kind={kind}: resumed exit failed: {err2:?}");
    }
}

#[test]
fn volume_stop_commits_with_a_symlink() {
    let cluster = TestCluster::start("stop-symlink", 73);
    let job = JobId::new(10, 5);
    cluster.register_job_at_epoch(job, PlacementEpoch(1), true);
    let boot = cluster.put_spec(&["hold-and-release", "symlink", "/mnt/vol/case-symlink"]);
    let spec = format!("{},/mnt/vol", cluster.volume_id);
    let mut warden = ControlWarden::spawn(&cluster, "symlink", &spec);
    warden.start_cold_boot(job, boot, 1);
    warden.wait_guest_ready_line();
    let result = warden.snapshot(PlacementEpoch(1), SnapshotMode::Stop, 2);
    assert!(
        matches!(result, RuntimeControlMessage::SnapshotCommitted(_)),
        "{result:?}"
    );
    warden.terminate(3);
    let rec = warden.recv_exited_and_verify_journal();
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Moved, 0));
    let (status, _, stderr) = warden.finish();
    assert!(status.success(), "{stderr}");
}

#[test]
fn volume_committed_stop_sends_zero_teardown_traffic_to_volume_service() {
    let mut cluster = TestCluster::start("vol-stop-silent-teardown", 74);
    let proxy = CountingTcpProxy::start(cluster.vol_addr);

    // Point a fresh pager at the real volume service through the counting TCP proxy.
    if let Some(old) = cluster.pager.take() {
        old.shutdown();
        drop(old);
    }
    let proxied_cache_dir = cluster._tmp.path().join("pager-cache-proxied");
    let proxied_pager_sock = cluster._tmp.path().join("pager-proxied.sock");
    let pager = PagerDaemon::new(
        PagerConfig::new(&proxied_cache_dir),
        Arc::clone(&cluster.store) as Arc<dyn PagerBlobStore>,
    )
    .expect("start proxied PagerDaemon")
    .with_volume_relay(Arc::new(
        SocketVolumeRelayBackend::parse(&proxy.addr.to_string()).expect("parse proxy addr"),
    ));
    pager
        .bind_unix(&proxied_pager_sock)
        .expect("bind proxied pager unix sock");
    cluster.pager_sock = proxied_pager_sock;
    cluster.pager = Some(pager);

    let job = JobId::new(11, 74);
    cluster.register_job_at_epoch(job, PlacementEpoch(1), true);
    let vol_spec = format!("{},/mnt/vol", cluster.volume_id);
    let boot_spec = cluster.put_spec(&[
        "stop-resume",
        "/mnt/vol/silent",
        "before.bin",
        "8192",
        "after.bin",
        "4096",
    ]);

    let mut source = ControlWarden::spawn(&cluster, "silent-src", &vol_spec);
    source.start_cold_boot(job, boot_spec, 1);
    source.wait_guest_ready_line();

    let committed = match source.snapshot(PlacementEpoch(1), SnapshotMode::Stop, 2) {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };
    assert_ne!(committed.manifest, BlobId::ZERO);

    let bytes_at_commit = proxy.client_to_server_bytes();
    assert!(
        bytes_at_commit > 0,
        "expected volume RPC traffic before SnapshotCommitted"
    );

    // Wait several recall-poll intervals while source sits in STOP_HOLD: recalls must stay paused.
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        proxy.client_to_server_bytes(),
        bytes_at_commit,
        "recall driver sent traffic while paused after SnapshotCommitted"
    );

    // Stop the volume service completely before telling the source warden to exit.
    cluster.volume_proc.kill_and_reap();

    source.terminate(3);
    let rec = source.recv_exited_and_verify_journal();
    assert_eq!(rec.job_id, job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Moved, 0));
    let (status, _out, stderr) = source.finish();
    assert!(
        status.success(),
        "source warden exited non-zero after committed stop: stderr={stderr:?}"
    );
    assert!(
        !stderr.contains("sync_mount failed") && !stderr.contains("final close publish failed"),
        "source warden attempted remote publish during teardown: stderr={stderr:?}"
    );
    assert_eq!(
        proxy.client_to_server_bytes(),
        bytes_at_commit,
        "source warden sent volume RPC bytes during teardown after committed stop"
    );
}

#[test]
fn volume_resume_and_non_ending_snapshot_refusals() {
    let cluster = TestCluster::start("vol-resume-refuse", 75);
    let job = JobId::new(12, 75);
    let clone_job = JobId::new(12, 175);
    cluster.register_job_at_epoch(job, PlacementEpoch(1), true);
    cluster.register_job_at_epoch(clone_job, PlacementEpoch(1), true);
    let vol_spec = format!("{},/mnt/vol", cluster.volume_id);

    let boot_spec = cluster.put_spec(&[
        "stop-resume",
        "/mnt/vol/refuse",
        "before.bin",
        "4096",
        "after.bin",
        "4096",
    ]);

    // Cold boot, refuse Fork and Pass (non-ending snapshots), then take a clean Stop snapshot.
    let mut source = ControlWarden::spawn(&cluster, "refuse-src", &vol_spec);
    source.start_cold_boot(job, boot_spec, 1);
    source.wait_guest_ready_line();

    for (corr, mode) in [(2, SnapshotMode::Fork), (3, SnapshotMode::Pass)] {
        match source.snapshot(PlacementEpoch(1), mode, corr) {
            RuntimeControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::SNAPSHOT_FAILED);
                assert!(
                    message.contains("the sandbox has mounted shared volumes"),
                    "unexpected {mode:?} refusal: {message:?}"
                );
            }
            other => panic!("expected Error for {mode:?}, got {other:?}"),
        }
    }

    let committed = match source.snapshot(PlacementEpoch(1), SnapshotMode::Stop, 4) {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        other => panic!("expected Stop SnapshotCommitted, got {other:?}"),
    };
    source.terminate(5);
    let rec = source.recv_exited_and_verify_journal();
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Moved, 0));
    let _ = source.finish();

    cluster.register_job_at_epoch(job, PlacementEpoch(2), true);

    // 1. Mismatched --volume flags on Resume must be refused, naming the difference.
    let wrong_id = format!("{},/mnt/vol", cluster.volume_id + 1);
    let wrong_path = format!("{},/mnt/other", cluster.volume_id);
    let wrong_ro = format!("{},/mnt/vol,ro", cluster.volume_id);
    let extra_spec = format!("{},/mnt/extra", cluster.volume_id + 2);
    let mismatch_cases: [(&str, Vec<&str>, &str); 5] = [
        ("wrong-id", vec![wrong_id.as_str()], "volume_id"),
        ("wrong-path", vec![wrong_path.as_str()], "/mnt/vol"),
        ("wrong-ro", vec![wrong_ro.as_str()], "read_only"),
        ("missing-flag", vec![], "no --volume"),
        (
            "extra-flag",
            vec![vol_spec.as_str(), extra_spec.as_str()],
            "/mnt/extra",
        ),
    ];
    for (tag, flags, expected_substr) in mismatch_cases {
        let mut w = ControlWarden::spawn_with_volumes(&cluster, tag, &flags);
        match w.start_from_manifest(
            job,
            PlacementEpoch(2),
            committed.manifest,
            SpawnMode::Resume,
            20,
        ) {
            RuntimeControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::SNAPSHOT_FAILED);
                assert!(
                    message.contains(expected_substr),
                    "tag={tag}: expected refusal naming {expected_substr:?}, got {message:?}"
                );
            }
            other => panic!("tag={tag}: expected Error, got {other:?}"),
        }
    }

    // 2. Clone from a manifest with volumes must stay refused.
    let mut clone_w = ControlWarden::spawn(&cluster, "clone-refuse", &vol_spec);
    match clone_w.start_from_manifest(
        clone_job,
        PlacementEpoch(1),
        committed.manifest,
        SpawnMode::Clone,
        21,
    ) {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(code, error_codes::SNAPSHOT_FAILED);
            assert!(
                message.contains("cloning") && message.contains("mounted shared volumes"),
                "unexpected clone refusal: {message:?}"
            );
        }
        other => panic!("expected Error for Clone with volumes, got {other:?}"),
    }
}

#[test]
fn control_socket_refuses_a_spec_that_asks_for_a_root_export_with_a_volume() {
    let cluster = TestCluster::start("ctl-export-volume", 55);
    let job = JobId::new(1, 1401);
    cluster.register_job(job, true);
    let (spec, _) = cluster
        .store
        .put_cold_boot_spec(&ColdBootSpec {
            image: cluster.image_id,
            argv: vec!["/bin/volume-io".into(), "ready-sleep".into()],
            env: vec![],
            tty: false,
            options: ColdBootOptions {
                export_root: true,
                ..Default::default()
            },
        })
        .expect("put cold boot spec");

    let vol_spec = format!("{},/mnt/vol", cluster.volume_id);
    let mut warden = ControlWarden::spawn(&cluster, "export-volume", &vol_spec);
    warden.send(
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: job,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: spec,
            lease_deadline_ms: 60_000,
        }),
        1,
    );
    let (hdr, reply) = warden.recv();
    assert_eq!(hdr.correlation_id, 1);
    match reply {
        RuntimeControlMessage::Error { message, .. } => assert!(
            message.contains("cannot be combined with `--volume`"),
            "unexpected refusal: {message:?}"
        ),
        other => panic!("expected Error for a root export with a volume, got {other:?}"),
    }
    warden.send(&RuntimeControlMessage::QueryStatus, 2);
    let (hdr, status) = warden.recv();
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(status, RuntimeControlMessage::Status(RuntimeStatus::Idle));
}

#[test]
fn control_socket_cold_boot_spec_volume_mounts_rw_ro_and_job_dir() {
    let cluster = TestCluster::start("ctl-spec-vol", 81);
    let job_a = JobId::new(1, 2001);
    let job_b = JobId::new(1, 2002);
    let job_c = JobId::new(1, 2003);
    for job in [job_a, job_b, job_c] {
        cluster.register_job(job, true);
    }

    let rw_opts = ColdBootOptions {
        volume_mounts: vec![VolumeMountSpec {
            volume_id: cluster.volume_id,
            path: "/mnt/vol".into(),
            read_only: false,
        }],
        ..Default::default()
    };
    let ro_opts = ColdBootOptions {
        volume_mounts: vec![VolumeMountSpec {
            volume_id: cluster.volume_id,
            path: "/mnt/vol".into(),
            read_only: true,
        }],
        ..Default::default()
    };
    let len_str = PATTERN_LEN.to_string();

    // Warden A: no --volume CLI flag; spec requests RW mount over --pager-socket.
    let spec_a = cluster.put_spec_with_options(
        &["write-pattern", "/mnt/vol/sub", "big.bin", &len_str],
        rw_opts.clone(),
    );
    let mut wa = ControlWarden::spawn_custom(&cluster, "spec-write", true, false, &[]);
    wa.start_cold_boot(job_a, spec_a, 1);
    let rec_a = wa.recv_exited_and_verify_journal();
    assert_eq!(rec_a.job_id, job_a);
    assert_eq!((rec_a.reason, rec_a.exit_code), (ExitReason::Exited, 0));
    let (st_a, out_a, err_a) = wa.finish();
    assert!(
        st_a.success(),
        "warden A failed: stdout={out_a:?} stderr={err_a:?}"
    );

    // Warden B: --job-dir + --pager-socket (no --volume) verifies persistence and leaves no export file.
    let spec_b = cluster.put_spec_with_options(
        &["verify-pattern", "/mnt/vol/sub", "big.bin", &len_str],
        rw_opts,
    );
    let job_dir_b = cluster._tmp.path().join("ctl-spec-jobdir");
    let mut wb = ControlWarden::spawn_custom(&cluster, "spec-jobdir", true, true, &[]);
    wb.start_cold_boot(job_b, spec_b, 1);
    let rec_b = wb.recv_exited_and_verify_journal();
    assert_eq!(rec_b.job_id, job_b);
    assert_eq!((rec_b.reason, rec_b.exit_code), (ExitReason::Exited, 0));
    let (st_b, out_b, err_b) = wb.finish();
    assert!(
        st_b.success(),
        "warden B failed: stdout={out_b:?} stderr={err_b:?}"
    );
    assert!(
        !job_dir_b.join("root-export.id").exists(),
        "spec without export_root must not create root-export.id"
    );

    // Warden C: spec requests RO mount; reads succeed and writes fail with EROFS.
    let spec_c = cluster.put_spec_with_options(
        &["check-ro", "/mnt/vol/sub/big.bin", "/mnt/vol/sub/nope.bin"],
        ro_opts,
    );
    let mut wc = ControlWarden::spawn_custom(&cluster, "spec-ro", true, false, &[]);
    wc.start_cold_boot(job_c, spec_c, 1);
    let rec_c = wc.recv_exited_and_verify_journal();
    assert_eq!(rec_c.job_id, job_c);
    assert_eq!((rec_c.reason, rec_c.exit_code), (ExitReason::Exited, 0));
    let (st_c, out_c, err_c) = wc.finish();
    assert!(
        st_c.success(),
        "warden C failed: stdout={out_c:?} stderr={err_c:?}"
    );
}

#[test]
fn control_socket_cold_boot_spec_volume_mounts_snapshot_manifest() {
    let cluster = TestCluster::start("ctl-spec-snap", 82);
    let job = JobId::new(1, 2101);
    let job_verify = JobId::new(1, 2102);
    cluster.register_job_at_epoch(job, PlacementEpoch(1), true);
    cluster.register_job_at_epoch(job_verify, PlacementEpoch(1), true);

    let boot_spec = cluster.put_spec_with_options(
        &[
            "stop-resume",
            "/mnt/vol/work",
            "before.bin",
            "8192",
            "after.bin",
            "4096",
        ],
        ColdBootOptions {
            volume_mounts: vec![VolumeMountSpec {
                volume_id: cluster.volume_id,
                path: "/mnt/vol".into(),
                read_only: false,
            }],
            ..Default::default()
        },
    );

    // Boot with NO --volume CLI flag; volume comes solely from ColdBootOptions::volume_mounts.
    let mut source = ControlWarden::spawn_custom(&cluster, "spec-snap-src", true, false, &[]);
    source.start_cold_boot(job, boot_spec, 1);
    source.wait_guest_ready_line();

    let committed = match source.snapshot(PlacementEpoch(1), SnapshotMode::Stop, 2) {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };
    let manifest =
        SnapshotManifest::load(cluster.store.as_ref(), &committed.manifest).expect("load manifest");
    assert_eq!(
        manifest.volume_mounts,
        vec![VolumeMountManifestEntry {
            volume_id: cluster.volume_id,
            mount_path: "/mnt/vol".into(),
            read_only: false,
            state_blob: None,
        }]
    );

    source.terminate(3);
    let rec = source.recv_exited_and_verify_journal();
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Moved, 0));
    let (st, _out, err) = source.finish();
    assert!(st.success(), "source warden failed: {err:?}");

    // Verify before.bin persisted to the backing volume service.
    let vol_spec = format!("{},/mnt/vol", cluster.volume_id);
    let out_verify = cluster.run_guest(
        job_verify,
        &vol_spec,
        &["verify-pattern", "/mnt/vol/work", "before.bin", "8192"],
    );
    assert_ok(
        "verify before.bin after spec-mounted Stop snapshot",
        &out_verify,
    );
}

#[test]
fn control_socket_cold_boot_spec_volume_mounts_refusals() {
    let cluster = TestCluster::start("ctl-spec-refuse", 83);
    let job = JobId::new(1, 2201);
    cluster.register_job(job, true);

    let send_expect_error =
        |warden: &mut ControlWarden, spec: BlobId, corr: u64| -> (i32, String) {
            warden.send(
                &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                    job_id: job,
                    worker_id: 1,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    spec_blob: spec,
                    lease_deadline_ms: 60_000,
                }),
                corr,
            );
            let (hdr, reply) = warden.recv();
            assert_eq!(hdr.correlation_id, corr);
            let err = match reply {
                RuntimeControlMessage::Error { code, message } => (code, message),
                other => panic!("expected Error, got {other:?}"),
            };
            warden.send(&RuntimeControlMessage::QueryStatus, corr + 100);
            let (hdr, status) = warden.recv();
            assert_eq!(hdr.correlation_id, corr + 100);
            assert_eq!(status, RuntimeControlMessage::Status(RuntimeStatus::Idle));
            err
        };

    let valid_vol_spec = cluster.put_spec_with_options(
        &["ready-sleep"],
        ColdBootOptions {
            volume_mounts: vec![VolumeMountSpec {
                volume_id: cluster.volume_id,
                path: "/mnt/vol".into(),
                read_only: false,
            }],
            ..Default::default()
        },
    );

    // 1. Spec volume_mounts without --pager-socket.
    let mut no_pager = ControlWarden::spawn_custom(&cluster, "no-pager", false, false, &[]);
    let (_code, msg) = send_expect_error(&mut no_pager, valid_vol_spec, 1);
    assert!(
        msg.contains("--pager-socket"),
        "expected --pager-socket refusal, got {msg:?}"
    );

    // 2. Spec volume_mounts combined with CLI --volume.
    let cli_vol = format!("{},/mnt/cli", cluster.volume_id);
    let mut both_vols = ControlWarden::spawn(&cluster, "both-vols", &cli_vol);
    let (_code, msg) = send_expect_error(&mut both_vols, valid_vol_spec, 2);
    assert!(
        msg.contains("volume_mounts") && msg.contains("--volume"),
        "expected mutual-exclusion refusal, got {msg:?}"
    );

    // 3. Spec volume_mounts combined with spec export_root: true.
    let export_and_vol_spec = cluster.put_spec_with_options(
        &["ready-sleep"],
        ColdBootOptions {
            export_root: true,
            volume_mounts: vec![VolumeMountSpec {
                volume_id: cluster.volume_id,
                path: "/mnt/vol".into(),
                read_only: false,
            }],
            ..Default::default()
        },
    );
    let mut job_dir_w = ControlWarden::spawn_custom(&cluster, "spec-exp-vol", true, true, &[]);
    let (_code, msg) = send_expect_error(&mut job_dir_w, export_and_vol_spec, 3);
    assert!(
        msg.contains("root export") && msg.contains("volume_mounts"),
        "expected export_root + volume_mounts refusal, got {msg:?}"
    );

    // 4. Spec volume_mounts combined with explicit --export-root.
    let export_file = cluster._tmp.path().join("explicit-export.id");
    let mut explicit_exp = ControlWarden::spawn_custom(
        &cluster,
        "explicit-exp",
        true,
        false,
        &["--export-root", export_file.to_str().unwrap()],
    );
    let (_code, msg) = send_expect_error(&mut explicit_exp, valid_vol_spec, 4);
    assert!(
        msg.contains("--export-root") && msg.contains("volume_mounts"),
        "expected --export-root + volume_mounts refusal, got {msg:?}"
    );

    // 5. Spec volume_mounts with reserved paths (/proc/foo, /run/rvisor/x), overlapping paths,
    //    and refused options (user, net_policy) all fail closed on one idle warden.
    let mut w = ControlWarden::spawn_custom(&cluster, "invalid-specs", true, false, &[]);

    let proc_spec = cluster.put_spec_with_options(
        &["ready-sleep"],
        ColdBootOptions {
            volume_mounts: vec![VolumeMountSpec {
                volume_id: cluster.volume_id,
                path: "/proc/foo".into(),
                read_only: false,
            }],
            ..Default::default()
        },
    );
    let (code, msg) = send_expect_error(&mut w, proc_spec, 5);
    assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED);
    assert!(
        msg.contains("reserved path `/proc`"),
        "expected /proc refusal, got {msg:?}"
    );

    let rvisor_spec = cluster.put_spec_with_options(
        &["ready-sleep"],
        ColdBootOptions {
            volume_mounts: vec![VolumeMountSpec {
                volume_id: cluster.volume_id,
                path: "/run/rvisor/x".into(),
                read_only: false,
            }],
            ..Default::default()
        },
    );
    let (code, msg) = send_expect_error(&mut w, rvisor_spec, 6);
    assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED);
    assert!(
        msg.contains("reserved path `/run/rvisor`"),
        "expected /run/rvisor refusal, got {msg:?}"
    );

    let overlap_spec = cluster.put_spec_with_options(
        &["ready-sleep"],
        ColdBootOptions {
            volume_mounts: vec![
                VolumeMountSpec {
                    volume_id: cluster.volume_id,
                    path: "/mnt/a".into(),
                    read_only: false,
                },
                VolumeMountSpec {
                    volume_id: cluster.volume_id,
                    path: "/mnt/a/b".into(),
                    read_only: false,
                },
            ],
            ..Default::default()
        },
    );
    let (code, msg) = send_expect_error(&mut w, overlap_spec, 7);
    assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED);
    assert!(
        msg.contains("overlapping"),
        "expected overlapping paths refusal, got {msg:?}"
    );

    let user_net_spec = cluster.put_spec_with_options(
        &["ready-sleep"],
        ColdBootOptions {
            user: Some("1000".into()),
            net_policy: Some(vec![1]),
            ..Default::default()
        },
    );
    let (code, msg) = send_expect_error(&mut w, user_net_spec, 8);
    assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED);
    assert!(
        msg.ends_with("cannot apply: net_policy"),
        "expected only net_policy refusal (user is accepted), got {msg:?}"
    );
}
