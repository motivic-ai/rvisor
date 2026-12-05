use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_protocol::{
    Attempt, BlobId, FrameHeader, JobId, PlacementEpoch, RuntimeControlMessage,
    RuntimeStartColdBoot,
};
#[cfg(target_arch = "aarch64")]
use rvisor_vivid::monitor::probe_kvm;
use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame, write_frame};
use tempfile::TempDir;

#[cfg(target_arch = "aarch64")]
pub(crate) const FIXTURE: (&str, &str) = ("arm64-vivid", "Image");
#[cfg(target_arch = "x86_64")]
pub(crate) const FIXTURE: (&str, &str) = ("x86_64-vivid", "vmlinux");

pub(crate) const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(target_arch = "aarch64")]
pub(crate) const BOOT_EXIT_TIMEOUT: Duration = Duration::from_secs(300); // arm64 EL2 emulation
#[cfg(target_arch = "x86_64")]
pub(crate) const BOOT_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const EXIT_WAIT_DEADLINE: Duration = Duration::from_secs(10);

pub(crate) fn temp_dir(tag: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-vivid-mon-{tag}-"))
        .tempdir()
        .expect("create temp dir")
}

pub(crate) struct ChildGuard {
    pub(crate) child: Option<Child>,
}

impl ChildGuard {
    pub(crate) fn spawn(args: &[&str]) -> Self {
        let child = Command::new(monitor_bin())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-vivid-monitor");
        Self { child: Some(child) }
    }

    pub(crate) fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child
            .as_mut()
            .and_then(|c| c.try_wait().expect("try_wait monitor"))
    }

    pub(crate) fn wait_with_deadline(&mut self, deadline: Instant) -> (ExitStatus, String, String) {
        let mut child = self.child.take().expect("child already waited");
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait monitor") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("rvisor-vivid-monitor did not exit before deadline");
            }
            thread::sleep(Duration::from_millis(5));
        };
        let mut stdout = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut stdout);
        }
        let mut stderr = String::new();
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut stderr);
        }
        (status, stdout, stderr)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) fn monitor_bin() -> PathBuf {
    std::env::var_os("RVISOR_VIVID_MONITOR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_rvisor-vivid-monitor")))
}

pub(crate) fn kvm_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    let kvm = rvisor_kernel_platform::Kvm::open().map_err(rvisor_vivid::Error::Platform);
    #[cfg(target_arch = "aarch64")]
    let kvm = probe_kvm(); // An open /dev/kvm alone does not guarantee GICv3 and PSCI.
    match kvm {
        Ok(_) => true,
        Err(rvisor_vivid::Error::Platform(PlatformError::Unsupported)) => false,
        Err(err) => panic!("unexpected KVM error: {err:?}"),
    }
}

/// Checks the exit status and probe line, including `overlay=1 agent=1` after the architecture.
/// Returns the reasons for `kvm` and `userfaultfd` (`None` where the line says 1) and the
/// view reported when `kvm=1`. Ignores lines on standard error from outside the monitor.
pub(crate) fn probe_report(
    context: &str,
    run: (ExitStatus, String, String),
) -> ([Option<String>; 2], Option<String>) {
    let (status, stdout, stderr) = run;
    assert_eq!(status.code(), Some(0), "{context}: {stderr}");
    let arch_overlay = format!(" arch={} overlay=1 agent=1", std::env::consts::ARCH);
    let fields = stdout
        .strip_prefix("kvm=")
        .and_then(|rest| rest.strip_suffix('\n'))
        .and_then(|rest| rest.split_once(" userfaultfd="))
        .and_then(|(kvm, rest)| Some((kvm, rest.split_once(arch_overlay.as_str())?)));
    let Some((kvm, (userfaultfd, rest))) = fields else {
        panic!("{context}: {stdout:?}")
    };
    let hex =
        |view: &str| view.len() == 64 && view.bytes().all(|b| b"0123456789abcdef".contains(&b));
    let valid_cpu_tags = |tags: &str| {
        !tags.is_empty()
            && tags.split(',').all(|t| {
                !t.is_empty()
                    && t.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            })
    };
    let view = match (kvm, rest.strip_prefix(" view=")) {
        ("1", Some(after_view)) => {
            let (view, tail) = match after_view.split_once(' ') {
                Some((v, t)) => (v, Some(t)),
                None => (after_view, None),
            };
            if !hex(view) {
                panic!("{context}: {stdout:?}");
            }
            if let Some(tail) = tail {
                let Some(tags) = tail.strip_prefix("cpu_tags=") else {
                    panic!("{context}: {stdout:?}");
                };
                if !valid_cpu_tags(tags) {
                    panic!("{context}: {stdout:?}");
                }
            }
            Some(view.to_owned())
        }
        ("0", None) if rest.is_empty() => None,
        _ => panic!("{context}: {stdout:?}"),
    };
    let mut reasons = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("rvisor-vivid-monitor: "));
    let report = [("kvm: ", kvm), ("userfaultfd: ", userfaultfd)].map(|(key, bit)| match bit {
        "1" => None,
        "0" => match reasons.next().and_then(|line| line.strip_prefix(key)) {
            Some(reason) if !reason.is_empty() => Some(reason.to_owned()),
            _ => panic!("{context}: no reason for {key}0: {stderr}"),
        },
        _ => panic!("{context}: {stdout:?}"),
    });
    assert_eq!(reasons.next(), None, "{context}: {stderr}");
    (report, view)
}

/// Whether two machines built on this host have one view. Not on an arm64 host whose cores
/// are of more than one kind, where the view depends on the core that builds the machine.
pub(crate) fn one_view_per_host() -> bool {
    let mut kinds = std::collections::BTreeSet::new();
    for cpu in fs::read_dir("/sys/devices/system/cpu")
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(midr) = fs::read_to_string(cpu.path().join("regs/identification/midr_el1")) {
            kinds.insert(midr);
        }
    }
    if kinds.len() > 1 {
        eprintln!(
            "skipping the digest comparisons: this host's cores are of {} kinds",
            kinds.len()
        );
    }
    kinds.len() <= 1
}

pub(crate) fn kvm_and_fixture() -> Option<(PathBuf, PathBuf)> {
    if !kvm_available() {
        eprintln!("skipping Vivid monitor test: KVM machine unavailable on this host");
        return None;
    }

    let (default_dir, kernel_name) = FIXTURE;
    let dir = std::env::var_os("RVISOR_VIVID_FIXTURE");
    let base = dir.as_deref().map(PathBuf::from).unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(default_dir)
    });
    let kernel = base.join(kernel_name);
    let rootfs = base.join("rootfs.ext4");
    for file in [&kernel, &rootfs] {
        if !file.is_file() {
            assert!(
                dir.is_none(),
                "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
                file.display()
            );
            eprintln!("skipping Vivid monitor test: missing {}", file.display());
            return None;
        }
    }
    Some((kernel, rootfs))
}

pub(crate) fn copy_rootfs_into(fixture_rootfs: &Path, dir: &Path) -> PathBuf {
    let dst = dir.join("rootfs.ext4");
    fs::copy(fixture_rootfs, &dst).expect("copy rootfs.ext4 into temp dir");
    dst
}

pub(crate) fn connect_with_deadline(
    sock_path: &Path,
    child: &mut ChildGuard,
    deadline: Instant,
) -> UnixStream {
    loop {
        match UnixStream::connect(sock_path) {
            Ok(stream) => return stream,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                if let Some(status) = child.try_wait() {
                    panic!("monitor exited early ({status}) before socket became reachable");
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for control socket {}: {err}",
                    sock_path.display()
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("unexpected connect error on {}: {err}", sock_path.display()),
        }
    }
}

pub(crate) fn send_msg(stream: &mut UnixStream, corr_id: u64, msg: &RuntimeControlMessage) {
    write_frame(stream, corr_id, msg).expect("write control frame");
}

pub(crate) fn send_msg_versioned(
    stream: &mut UnixStream,
    version: u16,
    corr_id: u64,
    msg: &RuntimeControlMessage,
) {
    let frame = msg
        .encode_frame_with_version(version, corr_id)
        .expect("encode versioned control frame");
    stream.write_all(&frame).expect("write versioned frame");
    stream.flush().expect("flush versioned frame");
}

pub(crate) fn recv_msg(
    stream: &mut UnixStream,
    timeout: Duration,
) -> (FrameHeader, RuntimeControlMessage) {
    stream
        .set_read_timeout(Some(timeout))
        .expect("set read timeout");
    read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .expect("read control frame")
        .expect("unexpected EOF before control frame")
}

pub(crate) fn sample_cold_boot(seq: u64, lease_deadline_ms: u64) -> RuntimeStartColdBoot {
    RuntimeStartColdBoot {
        job_id: JobId::new(1, seq),
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(3),
        spec_blob: BlobId::ZERO,
        lease_deadline_ms,
    }
}

pub(crate) fn assert_dir_entries(dir: &Path, expected: &[&str]) {
    let mut actual: Vec<String> = fs::read_dir(dir)
        .expect("read temp dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    actual.sort();
    let mut want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
    want.sort();
    assert_eq!(actual, want, "unexpected entries in {}", dir.display());
}

pub(crate) fn spawn_fixture_monitor(
    dir: &Path,
    kernel: &Path,
    rootfs: &Path,
    cmdline: &str,
) -> (ChildGuard, PathBuf, PathBuf) {
    spawn_with_disks(
        dir,
        kernel,
        &[
            "--root-disk",
            rootfs.to_str().unwrap(),
            "--cmdline",
            cmdline,
        ],
    )
}

pub(crate) fn spawn_with_disks(
    dir: &Path,
    kernel: &Path,
    flags: &[&str],
) -> (ChildGuard, PathBuf, PathBuf) {
    let sock_path = dir.join("warden.sock");
    let journal_path = dir.join("exit.journal");
    let mut args = vec![
        "--control-socket",
        sock_path.to_str().unwrap(),
        "--exit-journal",
        journal_path.to_str().unwrap(),
        "--kernel",
        kernel.to_str().unwrap(),
        "--vcpus",
        "1",
        "--memory-mib",
        "256",
    ];
    args.extend_from_slice(flags);
    let child = ChildGuard::spawn(&args);
    (child, sock_path, journal_path)
}
