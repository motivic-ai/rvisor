#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end integration tests for Issue #1378: `ColdBootOptions::user`
//! (Dockerfile `USER` syntax) and per-task Linux credentials across boot,
//! `/proc/self/status`, created-file ownership, `setuid(0)` denial, and
//! live snapshot + restore.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::error::WardenError;
use rvisor_warden::fs_mount::SandboxFsConfig;
use rvisor_warden::image::resolve_cold_boot_from_store;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

const HOST_ARCH: HostArch = if cfg!(target_arch = "x86_64") {
    HostArch::X86_64
} else {
    HostArch::Arm64
};

const GUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).expect("create tempdir");
        Self(p)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ConsoleGuard {
    buf: Arc<Mutex<Vec<u8>>>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl ConsoleGuard {
    fn install() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&buf);
        set_console_sink(Some(Arc::new(move |b: &[u8]| {
            sink.lock().unwrap().extend_from_slice(b);
        })));
        Self { buf, _lock: lock }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned()
    }

    fn clear(&self) {
        self.buf.lock().unwrap().clear();
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.text().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.text().contains(needle)
    }
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

const GUEST_SRC: &str = r#"
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

unsafe extern "C" {
    fn getuid() -> u32;
    fn geteuid() -> u32;
    fn getgid() -> u32;
    fn getegid() -> u32;
    fn getgroups(size: i32, list: *mut u32) -> i32;
    fn setuid(uid: u32) -> i32;
    fn getauxval(kind: usize) -> usize;
}

const AT_UID: usize = 11;
const AT_EUID: usize = 12;
const AT_GID: usize = 13;
const AT_EGID: usize = 14;

fn emit(line: &str) {
    let mut out = std::io::stdout().lock();
    out.write_all(line.as_bytes()).unwrap();
    out.write_all(b"\n").unwrap();
    out.flush().unwrap();
}

fn read_groups() -> Vec<u32> {
    let n = unsafe { getgroups(0, std::ptr::null_mut()) };
    assert!(n >= 0, "getgroups(0) failed: {n}");
    let mut buf = vec![0u32; n as usize];
    if n > 0 {
        let m = unsafe { getgroups(n, buf.as_mut_ptr()) };
        assert_eq!(m, n, "getgroups({n}) mismatch: {m}");
    }
    buf
}

fn check_identity(exp_uid: u32, exp_gid: u32, exp_groups: &[u32], file_path: &str) {
    let uid = unsafe { getuid() };
    let euid = unsafe { geteuid() };
    let gid = unsafe { getgid() };
    let egid = unsafe { getegid() };
    assert_eq!((uid, euid, gid, egid), (exp_uid, exp_uid, exp_gid, exp_gid));

    let aux_uid = unsafe { getauxval(AT_UID) } as u32;
    let aux_euid = unsafe { getauxval(AT_EUID) } as u32;
    let aux_gid = unsafe { getauxval(AT_GID) } as u32;
    let aux_egid = unsafe { getauxval(AT_EGID) } as u32;
    assert_eq!(
        (aux_uid, aux_euid, aux_gid, aux_egid),
        (exp_uid, exp_uid, exp_gid, exp_gid),
        "auxv AT_UID/AT_EUID/AT_GID/AT_EGID mismatch"
    );

    let groups = read_groups();
    assert_eq!(groups, exp_groups, "supplementary groups mismatch");

    let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let exp_uid_line = format!("Uid:\t{exp_uid}\t{exp_uid}\t{exp_uid}\t{exp_uid}");
    let exp_gid_line = format!("Gid:\t{exp_gid}\t{exp_gid}\t{exp_gid}\t{exp_gid}");
    assert!(
        status.lines().any(|l| l == exp_uid_line),
        "missing `{exp_uid_line}` in:\n{status}"
    );
    assert!(
        status.lines().any(|l| l == exp_gid_line),
        "missing `{exp_gid_line}` in:\n{status}"
    );
    let exp_groups_str = exp_groups
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let exp_groups_line = format!("Groups:\t{exp_groups_str}");
    assert!(
        status.lines().any(|l| l == exp_groups_line),
        "missing `{exp_groups_line}` in:\n{status}"
    );

    let mut f = File::create(file_path).expect("create file in /tmp");
    f.write_all(b"hello-user").expect("write file");
    drop(f);
    let meta = fs::metadata(file_path).expect("stat created file");
    assert_eq!(meta.uid(), exp_uid, "file st_uid mismatch");
    assert_eq!(meta.gid(), exp_gid, "file st_gid mismatch");

    // Non-root setuid(0) must fail with EPERM (1).
    let rc = unsafe { setuid(0) };
    assert_eq!(rc, -1, "setuid(0) unexpectedly succeeded");
    let err = std::io::Error::last_os_error();
    assert_eq!(err.raw_os_error(), Some(1), "expected EPERM, got {err:?}");
}

fn wait_for_resume() {
    for _ in 0..2000 {
        if let Ok(events) = fs::read_to_string("/run/rvisor/events") {
            if events.contains("resumed 1") {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for resumed 1 event");
}

fn main() {
    let mode = std::env::args().nth(1).expect("mode");
    match mode.as_str() {
        "numeric" => {
            check_identity(1000, 2000, &[], "/tmp/numeric.txt");
            let status = std::process::Command::new("/bin/guest")
                .arg("numeric-exec")
                .status()
                .expect("exec child guest");
            assert!(status.success(), "exec child probe failed: {status:?}");
            emit("PASS_NUMERIC");
        }
        "numeric-exec" => {
            check_identity(1000, 2000, &[], "/tmp/numeric-exec.txt");
        }
        "alice-snapshot" => {
            check_identity(1000, 1000, &[10, 50], "/tmp/alice-before.txt");
            emit("READY");
            wait_for_resume();
            check_identity(1000, 1000, &[10, 50], "/tmp/alice-after.txt");
            emit("PASS_ALICE_RESTORED");
        }
        other => panic!("unknown mode: {other}"),
    }
}
"#;

fn build_guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let dir = TempDirGuard::new("rvisor-user-guest-build");
        let src = dir.0.join("guest.rs");
        let out = dir.0.join("guest");
        fs::write(&src, GUEST_SRC).expect("write guest.rs");
        let target = if cfg!(target_arch = "x86_64") {
            "x86_64-unknown-linux-musl"
        } else {
            "aarch64-unknown-linux-musl"
        };
        let status = std::process::Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                target,
                "-C",
                "linker=rust-lld",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-O",
                "-o",
            ])
            .arg(&out)
            .arg(&src)
            .status()
            .expect("invoke rustc for user guest");
        assert!(status.success(), "building user guest failed: {status}");
        fs::read(&out).expect("read compiled guest ELF")
    })
}

fn ingest_test_image(store: &dyn BlobStore, image_user: &str) -> rvisor_blob::BlobId {
    let root = TempDirGuard::new("rvisor-user-rootfs");
    fs::create_dir_all(root.0.join("bin")).unwrap();
    fs::create_dir_all(root.0.join("etc")).unwrap();
    let guest_path = root.0.join("bin/guest");
    fs::write(&guest_path, build_guest_elf()).unwrap();
    fs::set_permissions(&guest_path, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        root.0.join("etc/passwd"),
        "root:x:0:0:root:/root:/bin/sh\nalice:x:1000:1000:Alice:/home/alice:/bin/sh\n",
    )
    .unwrap();
    fs::write(
        root.0.join("etc/group"),
        "root:x:0:\nwheel:x:10:alice\nstaff:x:50:alice\n",
    )
    .unwrap();

    let cfg = ImageConfig {
        entrypoint: vec!["/bin/guest".into()],
        cmd: vec![],
        env: vec!["PATH=/bin".into()],
        working_dir: "/".into(),
        user: image_user.into(),
    };
    ingest_dir(store, &root.0, cfg, &IngestOptions::default())
        .expect("ingest test rootfs")
        .image_id
}

#[test]
fn cold_boot_user_numeric_named_fail_closed_and_snapshot_restore() {
    let console = ConsoleGuard::install();
    let tmp = TempDirGuard::new("rvisor-cold-boot-user");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.0.join("blobs")).expect("open LocalDirStore"));
    let image_id = ingest_test_image(store.as_ref(), "");

    // 1. Numeric user "1000:2000" via ColdBootOptions::user.
    let spec_num = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/guest".into(), "numeric".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions {
            user: Some("1000:2000".into()),
            ..Default::default()
        },
    };
    let (spec_num_id, _) = store.put_cold_boot_spec(&spec_num).unwrap();
    let (boot_num, opts_num) = resolve_cold_boot_from_store(&store, &spec_num_id, false).unwrap();
    assert_eq!(opts_num.user.as_deref(), Some("1000:2000"));
    console.clear();
    let mut sb_num = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        boot_num,
        SandboxFsConfig {
            user: opts_num.user,
            ..SandboxFsConfig::default()
        },
    )
    .expect("launch numeric user sandbox");
    let comp_num = sb_num
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("numeric user sandbox exited");
    assert_eq!(
        comp_num.result.expect("numeric run loop ok"),
        TaskExit::GroupExited(0),
        "numeric guest failed; console:\n{}",
        console.text()
    );
    assert_eq!(comp_num.live_frames_after_teardown, 0);
    assert!(
        console.text().contains("PASS_NUMERIC"),
        "missing PASS_NUMERIC; console:\n{}",
        console.text()
    );

    // 2. Named user "alice" with supplementary groups [10, 50] + live snapshot & restore.
    let spec_alice = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/guest".into(), "alice-snapshot".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions {
            user: Some("alice".into()),
            ..Default::default()
        },
    };
    let (spec_alice_id, _) = store.put_cold_boot_spec(&spec_alice).unwrap();
    let (boot_alice, opts_alice) =
        resolve_cold_boot_from_store(&store, &spec_alice_id, false).unwrap();
    assert_eq!(opts_alice.user.as_deref(), Some("alice"));
    console.clear();
    let mut sb_alice = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        boot_alice,
        SandboxFsConfig {
            user: opts_alice.user,
            ..SandboxFsConfig::default()
        },
    )
    .expect("launch alice sandbox");
    assert!(
        console.wait_for("READY\n", GUEST_TIMEOUT),
        "alice guest never printed READY; console:\n{}",
        console.text()
    );

    let committed = sb_alice
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(1378, 1), HOST_ARCH),
        )
        .expect("live snapshot as non-root user alice");
    sb_alice.send_sigkill().expect("SIGKILL original alice");
    let orig_comp = sb_alice
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("original alice exited after SIGKILL");
    assert_eq!(orig_comp.live_frames_after_teardown, 0);

    console.clear();
    let (mut restored, _info) = RunningSandbox::restore_on_backend(
        PlatformBackend::Auto,
        &store,
        &committed.manifest_id,
        RestoreOptions::resume(1),
    )
    .expect("restore alice from live snapshot");
    let rcomp = restored
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("restored alice exited");
    assert_eq!(
        rcomp.result.expect("restored alice run loop ok"),
        TaskExit::GroupExited(0),
        "restored alice failed; console:\n{}",
        console.text()
    );
    assert_eq!(rcomp.live_frames_after_teardown, 0);
    assert!(
        console.text().contains("PASS_ALICE_RESTORED"),
        "missing PASS_ALICE_RESTORED; console:\n{}",
        console.text()
    );

    // 3. Unknown username "nosuchuser" fails closed at launch.
    let spec_bad = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/guest".into(), "numeric".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions {
            user: Some("nosuchuser".into()),
            ..Default::default()
        },
    };
    let (spec_bad_id, _) = store.put_cold_boot_spec(&spec_bad).unwrap();
    let (boot_bad, opts_bad) = resolve_cold_boot_from_store(&store, &spec_bad_id, false).unwrap();
    let err = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        boot_bad,
        SandboxFsConfig {
            user: opts_bad.user,
            ..SandboxFsConfig::default()
        },
    )
    .err()
    .expect("nosuchuser must fail closed");
    assert!(
        matches!(err, WardenError::ImageResolve(ref m) if m.contains("nosuchuser")),
        "expected ImageResolve mentioning nosuchuser, got {err:?}"
    );
}
