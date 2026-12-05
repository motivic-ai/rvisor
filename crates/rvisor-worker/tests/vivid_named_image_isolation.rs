#![forbid(unsafe_code)]

//! Two-job named-image Vivid isolation integration tests (`#2427`):
//!
//! 1. Always-run deterministic worker isolation test (`named_image_two_vivid_jobs_share_readonly_lower_and_isolate_private_uppers`):
//!    resolves a tenant-scoped named image via [`NamedRegistryBaseResolver`], prepares Vivid
//!    disks for two jobs from the same named image via [`rvisor_worker::vivid::Monitor`], spawns
//!    a mock `rvisor-vivid-monitor` for each job, and proves:
//!    - both jobs receive the exact same read-only image lower (shared hard-linked inode, mode
//!      `0o444`) and matching runtime initramfs (`--initrd`),
//!    - each job receives its own distinct private writable upper path (`--upper-disk`), and
//!    - writing a marker into Job 1's upper is completely invisible in Job 2's upper and leaves
//!      the shared lower untouched.
//!
//! 2. Real KVM/Vivid E2E test (`real_kvm_vivid_two_jobs_named_image_write_isolation_e2e`):
//!    skips cleanly with an explicit printed reason only when `rvisor-vivid-monitor` is absent,
//!    `rvisor-vivid-monitor --probe` reports `kvm=0` / `userfaultfd=0` / `overlay=0` / `agent=0`,
//!    or Vivid fixtures (`vmlinux`/`Image`, `initrd.cpio`, `rootfs.ext4`) are absent. When
//!    present, boots two real Vivid jobs from the same named image, executes a write inside
//!    Job 1 via the guest agent, and verifies Job 2 does not see Job 1's write.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
use rvisor_image::{BaseImageResolver, TargetPlatform, ingest_single_binary, root_lower_key};
use rvisor_infra_registry::{ManifestRegistry, NamedImageEntry};
use rvisor_protocol::{
    Attempt, JobId, PlacementEpoch, RuntimeControlMessage, RuntimeExec, RuntimeExecResult,
    RuntimeStartColdBoot, RuntimeTerminate, SpawnSource,
};
use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame, write_frame};
use rvisor_worker::VividConfig;
use rvisor_worker::image_build::NamedRegistryBaseResolver;
use rvisor_worker::vivid::{Monitor, VividCaps, monitor_args};
use tempfile::TempDir;

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.0
            .as_mut()
            .and_then(|c| c.try_wait().expect("try_wait child"))
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let mut child = self.0.take().expect("child already waited");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child process did not exit within {timeout:?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn new_temp_dir(prefix: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

fn write_executable_script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

fn register_and_resolve_named_image(
    store: &LocalDirStore,
    registry_dir: &Path,
    tenant_id: u64,
    name: &str,
    guest_binary_path: &str,
    binary_bytes: &[u8],
) -> (BlobId, SpawnSource) {
    let image = ingest_single_binary(
        store,
        guest_binary_path,
        binary_bytes,
        Default::default(),
        &Default::default(),
    )
    .expect("ingest guest binary")
    .image_id;

    let registry = Arc::new(ManifestRegistry::open(registry_dir).expect("open registry"));
    registry
        .put_named_image(NamedImageEntry {
            tenant_id,
            name: name.to_owned(),
            image_blob: image,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: Some("shared vivid named image".to_owned()),
            labels: BTreeMap::new(),
        })
        .expect("put named image");

    let resolver = NamedRegistryBaseResolver::new(registry, tenant_id);
    let resolved = resolver
        .resolve_base_image(
            &format!("image:{name}"),
            &TargetPlatform::host_linux(),
            store,
        )
        .expect("resolve named image");
    assert_eq!(resolved.image_id, image);

    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: resolved.image_id,
            argv: Vec::new(),
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        })
        .expect("store cold boot spec");
    (resolved.image_id, SpawnSource::ColdBoot { spec })
}

fn extract_flag_value<'a>(argv: &'a [String], flag: &str) -> &'a str {
    let idx = argv
        .iter()
        .position(|arg| arg == flag)
        .unwrap_or_else(|| panic!("missing flag {flag} in argv: {argv:?}"));
    argv.get(idx + 1)
        .map(String::as_str)
        .unwrap_or_else(|| panic!("missing value for {flag} in argv: {argv:?}"))
}

#[test]
fn named_image_two_vivid_jobs_share_readonly_lower_and_isolate_private_uppers() {
    let tmp = new_temp_dir("rvisor-vivid-iso-mock");
    let blob_dir = tmp.path().join("blobs");
    let registry_dir = tmp.path().join("registry");
    let cache_dir = tmp.path().join("vivid-cache");
    let initrd_path = tmp.path().join("initrd.cpio");
    fs::write(&initrd_path, b"mock-vivid-initramfs-cpio-v1").expect("write initrd");

    let store = LocalDirStore::open(&blob_dir).expect("open blob store");
    let (image_id, source) = register_and_resolve_named_image(
        &store,
        &registry_dir,
        42,
        "shared-vivid-app",
        "/bin/app",
        b"#!/bin/sh\necho vivid-app\n",
    );

    // Mock `rvisor-vivid-monitor` binary that records all received args and, when
    // `RVISOR_MOCK_UPPER_WRITE` is set, writes a marker into its private `--upper-disk`.
    let mock_monitor_bin = tmp.path().join("mock-rvisor-vivid-monitor");
    write_executable_script(
        &mock_monitor_bin,
        r#"if [ "$1" = "--probe" ]; then
    echo "kvm=1 userfaultfd=1 overlay=1 agent=1"
    exit 0
fi
job_dir=""
upper_disk=""
prev=""
for arg in "$@"; do
    case "$prev" in
        --job-dir) job_dir="$arg" ;;
        --upper-disk) upper_disk="$arg" ;;
    esac
    prev="$arg"
done
printf '%s\n' "$@" > "$job_dir/recorded.argv"
if [ -n "${RVISOR_MOCK_UPPER_WRITE:-}" ]; then
    printf '%s' "$RVISOR_MOCK_UPPER_WRITE" >> "$upper_disk"
fi
exit 0"#,
    );

    let monitor = Monitor::new(
        VividConfig {
            monitor_bin: mock_monitor_bin,
            monitor_args: vec!["--kernel=mock-vmlinux".to_owned()],
            initrd: Some(initrd_path.clone()),
            cache_dir: Some(cache_dir.clone()),
            upper_mib: 4,
        },
        VividCaps {
            partial_restore: true,
            overlay: true,
            agent: true,
            machine_view_digest: [0; 32],
            cpu_tags: Vec::new(),
        },
    );

    let job1_dir = tmp.path().join("job1.d");
    let job2_dir = tmp.path().join("job2.d");
    fs::create_dir_all(&job1_dir).expect("mkdir job1");
    fs::create_dir_all(&job2_dir).expect("mkdir job2");

    let disks1 = monitor
        .prepare_disks(source, &blob_dir, &job1_dir)
        .expect("prepare job1 disks")
        .expect("vivid image disks for job1");
    let disks2 = monitor
        .prepare_disks(source, &blob_dir, &job2_dir)
        .expect("prepare job2 disks")
        .expect("vivid image disks for job2");

    // (i) Both jobs share the exact same read-only cached lower inode and matching initramfs.
    let cached_lower = cache_dir.join(format!("{}.erofs", hex_encode(&root_lower_key(&image_id))));
    assert!(cached_lower.is_file(), "cached lower.erofs must exist");
    let cached_meta = fs::metadata(&cached_lower).expect("stat cached lower");
    let lower1_meta = fs::metadata(&disks1.lower).expect("stat job1 lower");
    let lower2_meta = fs::metadata(&disks2.lower).expect("stat job2 lower");

    assert_eq!(disks1.initrd, initrd_path);
    assert_eq!(disks2.initrd, initrd_path);
    assert_eq!(
        (lower1_meta.dev(), lower1_meta.ino()),
        (cached_meta.dev(), cached_meta.ino()),
        "job1 lower must hard-link the shared cached lower"
    );
    assert_eq!(
        (lower2_meta.dev(), lower2_meta.ino()),
        (cached_meta.dev(), cached_meta.ino()),
        "job2 lower must hard-link the shared cached lower"
    );
    assert_eq!(
        cached_meta.permissions().mode() & 0o777,
        0o444,
        "shared cached lower must be read-only (0o444)"
    );

    // (ii) Each job receives its own distinct private writable upper path and inode.
    assert_ne!(disks1.upper, disks2.upper);
    let upper1_meta = fs::metadata(&disks1.upper).expect("stat job1 upper");
    let upper2_meta = fs::metadata(&disks2.upper).expect("stat job2 upper");
    assert_ne!(
        (upper1_meta.dev(), upper1_meta.ino()),
        (upper2_meta.dev(), upper2_meta.ino()),
        "job1 and job2 uppers must be distinct files"
    );

    let lower_before = fs::read(&cached_lower).expect("read lower before writes");
    let upper2_before = fs::read(&disks2.upper).expect("read job2 upper before writes");
    let job1_upper_path = disks1.upper.clone();
    let job2_upper_path = disks2.upper.clone();

    let args1 = monitor_args(
        &monitor,
        &job1_dir,
        &tmp.path().join("job1.sock"),
        &tmp.path().join("job1.journal"),
        &blob_dir,
        None,
        Some(disks1),
    );
    let args2 = monitor_args(
        &monitor,
        &job2_dir,
        &tmp.path().join("job2.sock"),
        &tmp.path().join("job2.journal"),
        &blob_dir,
        None,
        Some(disks2),
    );

    // (iii) Launch Job 1 (writing a private marker to its upper) and Job 2 (no write).
    let marker = b"JOB1_PRIVATE_WRITE_MARKER_2427";
    let mut child1 = ChildGuard::new(
        Command::new(&monitor.bin)
            .args(&args1)
            .env("RVISOR_MOCK_UPPER_WRITE", "JOB1_PRIVATE_WRITE_MARKER_2427")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn mock monitor for job1"),
    );
    let mut child2 = ChildGuard::new(
        Command::new(&monitor.bin)
            .args(&args2)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn mock monitor for job2"),
    );

    assert!(child1.wait_with_timeout(Duration::from_secs(5)).success());
    assert!(child2.wait_with_timeout(Duration::from_secs(5)).success());

    let argv1: Vec<String> = fs::read_to_string(job1_dir.join("recorded.argv"))
        .expect("read job1 argv")
        .lines()
        .map(String::from)
        .collect();
    let argv2: Vec<String> = fs::read_to_string(job2_dir.join("recorded.argv"))
        .expect("read job2 argv")
        .lines()
        .map(String::from)
        .collect();

    assert_eq!(
        extract_flag_value(&argv1, "--initrd"),
        initrd_path.to_str().unwrap()
    );
    assert_eq!(
        extract_flag_value(&argv2, "--initrd"),
        initrd_path.to_str().unwrap()
    );
    assert!(argv1.iter().any(|a| a == "--agent"));
    assert!(argv2.iter().any(|a| a == "--agent"));
    assert_ne!(
        extract_flag_value(&argv1, "--upper-disk"),
        extract_flag_value(&argv2, "--upper-disk")
    );

    let upper1_after = fs::read(&job1_upper_path).expect("read job1 upper after");
    let upper2_after = fs::read(&job2_upper_path).expect("read job2 upper after");
    let lower_after = fs::read(&cached_lower).expect("read lower after");

    assert!(
        upper1_after.windows(marker.len()).any(|w| w == marker),
        "job1 upper must contain job1's private write"
    );
    assert_eq!(
        upper2_after, upper2_before,
        "job2 upper must be untouched by job1's write"
    );
    assert!(
        !upper2_after.windows(marker.len()).any(|w| w == marker),
        "job1's write must be invisible in job2's upper"
    );
    assert_eq!(
        lower_after, lower_before,
        "shared read-only lower must remain untouched"
    );
}

fn find_vivid_monitor_bin() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RVISOR_VIVID_MONITOR")
        && !path.is_empty()
    {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(deps_dir) = exe.parent()
        && let Some(profile_dir) = deps_dir.parent()
    {
        let candidate = profile_dir.join("rvisor-vivid-monitor");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("rvisor-vivid-monitor");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_debugfs_bin() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RVISOR_VIVID_DEBUGFS")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in ["/sbin", "/usr/sbin"] {
        dirs.push(PathBuf::from(extra));
    }
    dirs.into_iter()
        .map(|d| d.join("debugfs"))
        .find(|p| p.is_file())
}

fn find_vivid_fixtures() -> Result<(PathBuf, PathBuf, PathBuf), String> {
    #[cfg(target_arch = "aarch64")]
    let (dir_name, kernel_name) = ("arm64-vivid", "Image");
    #[cfg(target_arch = "x86_64")]
    let (dir_name, kernel_name) = ("x86_64-vivid", "vmlinux");
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    return Err("unsupported host architecture for Vivid E2E".to_owned());

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        let base = std::env::var_os("RVISOR_VIVID_FIXTURE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../target/fixtures")
                    .join(dir_name)
            });
        let kernel = base.join(kernel_name);
        let initrd = base.join("initrd.cpio");
        let rootfs = base.join("rootfs.ext4");
        if !kernel.is_file() {
            return Err(format!("missing Vivid kernel fixture {}", kernel.display()));
        }
        if !initrd.is_file() {
            return Err(format!("missing Vivid initrd fixture {}", initrd.display()));
        }
        if !rootfs.is_file() {
            return Err(format!("missing Vivid rootfs fixture {}", rootfs.display()));
        }
        Ok((kernel, initrd, rootfs))
    }
}

fn connect_control_socket(socket: &Path, child: &mut ChildGuard, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return stream,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) && Instant::now() < deadline =>
            {
                if let Some(status) = child.try_wait() {
                    panic!(
                        "rvisor-vivid-monitor exited ({status}) before binding {}",
                        socket.display()
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("connect to {}: {err}", socket.display()),
        }
    }
}

fn recv_control_msg(stream: &mut UnixStream, timeout: Duration) -> (u64, RuntimeControlMessage) {
    stream
        .set_read_timeout(Some(timeout))
        .expect("set control socket read timeout");
    let (hdr, msg) = read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .expect("read control frame")
        .expect("control socket closed unexpectedly");
    (hdr.correlation_id, msg)
}

fn run_guest_exec(
    stream: &mut UnixStream,
    corr_id: u64,
    argv: &[&str],
    timeout_ms: u32,
) -> RuntimeExecResult {
    write_frame(
        stream,
        corr_id,
        &RuntimeControlMessage::Exec(RuntimeExec {
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            env: Vec::new(),
            workdir: None,
            timeout_ms: u64::from(timeout_ms),
        }),
    )
    .expect("send Exec");
    let (reply_corr, msg) = recv_control_msg(stream, Duration::from_secs(15));
    assert_eq!(reply_corr, corr_id);
    match msg {
        RuntimeControlMessage::ExecResult(res) => res,
        other => panic!("expected ExecResult, got {other:?}"),
    }
}

#[test]
fn real_kvm_vivid_two_jobs_named_image_write_isolation_e2e() {
    let Some(monitor_bin) = find_vivid_monitor_bin() else {
        eprintln!(
            "skipping real KVM/Vivid E2E test (#2427): rvisor-vivid-monitor binary not found (build rvisor-vivid or set RVISOR_VIVID_MONITOR)"
        );
        return;
    };

    let probe_out = match Command::new(&monitor_bin).arg("--probe").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        Ok(out) => {
            eprintln!(
                "skipping real KVM/Vivid E2E test (#2427): `{} --probe` exited with {}",
                monitor_bin.display(),
                out.status
            );
            return;
        }
        Err(err) => {
            eprintln!(
                "skipping real KVM/Vivid E2E test (#2427): failed to execute `{} --probe`: {err}",
                monitor_bin.display()
            );
            return;
        }
    };
    let says = |key: &str| {
        probe_out
            .split_whitespace()
            .any(|word| word.split_once('=') == Some((key, "1")))
    };
    for required in ["kvm", "userfaultfd", "overlay", "agent"] {
        if !says(required) {
            eprintln!(
                "skipping real KVM/Vivid E2E test (#2427): `rvisor-vivid-monitor --probe` did not report `{required}=1` (probe: `{probe_out}`)"
            );
            return;
        }
    }

    let (kernel, initrd, rootfs) = match find_vivid_fixtures() {
        Ok(paths) => paths,
        Err(reason) => {
            eprintln!("skipping real KVM/Vivid E2E test (#2427): {reason}");
            return;
        }
    };

    let busybox = if let Some(path) = std::env::var_os("RVISOR_VIVID_BUSYBOX")
        && !path.is_empty()
    {
        fs::read(&path).expect("read RVISOR_VIVID_BUSYBOX")
    } else if let Some(debugfs_bin) = find_debugfs_bin() {
        let out = Command::new(&debugfs_bin)
            .args(["-R", "cat /bin/busybox"])
            .arg(&rootfs)
            .output()
            .expect("run debugfs to extract /bin/busybox");
        assert!(
            out.status.success(),
            "debugfs failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    } else {
        eprintln!(
            "skipping real KVM/Vivid E2E test (#2427): neither RVISOR_VIVID_BUSYBOX nor debugfs found"
        );
        return;
    };
    assert!(
        busybox.starts_with(b"\x7fELF"),
        "extracted busybox is not an ELF binary"
    );

    let tmp = new_temp_dir("rvisor-vivid-iso-e2e");
    let blob_dir = tmp.path().join("blobs");
    let registry_dir = tmp.path().join("registry");
    let cache_dir = tmp.path().join("vivid-cache");
    let store = LocalDirStore::open(&blob_dir).expect("open blob store");

    let (_image_id, source) = register_and_resolve_named_image(
        &store,
        &registry_dir,
        42,
        "vivid-e2e-shared",
        "/busybox",
        &busybox,
    );

    let monitor = Monitor::new(
        VividConfig {
            monitor_bin,
            monitor_args: vec!["--kernel".to_owned(), kernel.to_string_lossy().into_owned()],
            initrd: Some(initrd),
            cache_dir: Some(cache_dir),
            upper_mib: 64,
        },
        VividCaps {
            partial_restore: true,
            overlay: true,
            agent: true,
            machine_view_digest: [0; 32],
            cpu_tags: Vec::new(),
        },
    );

    let start_vm = |seq: u64| -> (ChildGuard, UnixStream) {
        let job_dir = tmp.path().join(format!("job{seq}.d"));
        fs::create_dir_all(&job_dir).expect("mkdir job dir");
        let sock = tmp.path().join(format!("job{seq}.sock"));
        let journal = tmp.path().join(format!("job{seq}.journal"));
        let disks = monitor
            .prepare_disks(source, &blob_dir, &job_dir)
            .expect("prepare vivid disks")
            .expect("disks present");
        let args = monitor_args(
            &monitor,
            &job_dir,
            &sock,
            &journal,
            &blob_dir,
            None,
            Some(disks),
        );
        let mut child = ChildGuard::new(
            Command::new(&monitor.bin)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn rvisor-vivid-monitor"),
        );
        let mut client = connect_control_socket(&sock, &mut child, Duration::from_secs(10));
        write_frame(
            &mut client,
            1,
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(1, seq),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: BlobId::ZERO,
                lease_deadline_ms: 120_000,
            }),
        )
        .expect("send StartColdBoot");
        (child, client)
    };

    let (child1, mut vm1) = start_vm(1);
    let (child2, mut vm2) = start_vm(2);

    #[cfg(target_arch = "aarch64")]
    let boot_timeout = Duration::from_secs(300);
    #[cfg(not(target_arch = "aarch64"))]
    let boot_timeout = Duration::from_secs(30);

    assert_eq!(
        recv_control_msg(&mut vm1, boot_timeout),
        (1, RuntimeControlMessage::Ready)
    );
    assert_eq!(
        recv_control_msg(&mut vm2, boot_timeout),
        (1, RuntimeControlMessage::Ready)
    );

    // Execute a write inside Job 1 via the guest agent.
    let write_res = run_guest_exec(
        &mut vm1,
        10,
        &[
            "/busybox",
            "sh",
            "-c",
            "echo isolated-2427 > /job1-secret && /busybox sync",
        ],
        10_000,
    );
    assert_eq!(
        write_res,
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    );

    // Confirm Job 1 observes its own write.
    let read_res = run_guest_exec(&mut vm1, 11, &["/busybox", "cat", "/job1-secret"], 10_000);
    assert_eq!(
        read_res,
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout: b"isolated-2427\n".to_vec(),
            stderr: Vec::new(),
        }
    );

    // Confirm Job 2 does NOT see Job 1's write.
    let check_res = run_guest_exec(
        &mut vm2,
        12,
        &["/busybox", "test", "!", "-e", "/job1-secret"],
        10_000,
    );
    assert_eq!(
        check_res,
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    );

    for (mut child, mut vm) in [(child1, vm1), (child2, vm2)] {
        let _ = write_frame(
            &mut vm,
            99,
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        let _ = child.wait_with_timeout(Duration::from_secs(10));
    }
}
