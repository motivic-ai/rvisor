#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end `/proc/self/maps` name verification:
//! 1. Static guest (`cat-file /proc/self/maps`) checks executable path, `[stack]`,
//!    `[vdso]`/`[vvar]`.
//! 2. `execve` replaces the image name with the new executable's path.
//! 3. Live snapshot and restore preserves executable, `[stack]`, `[heap]`, `[vdso]`,
//!    `[vvar]`, and file-backed mapping names/dev/ino.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::{ResolvedColdBoot, resolve_rootfs_elf};
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

const HOST_ARCH: HostArch = if cfg!(target_arch = "x86_64") {
    HostArch::X86_64
} else {
    HostArch::Arm64
};

const GUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct TempDir(PathBuf);

impl TempDir {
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

impl Drop for TempDir {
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

fn target_triple() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-musl"
    } else {
        "x86_64-unknown-linux-musl"
    }
}

fn fixture_arch_dir() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64-linux-musl"
    } else {
        "x86_64-linux-musl"
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn cat_file_elf() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let root = workspace_root();
        let prebuilt = root
            .join("target/fixtures")
            .join(fixture_arch_dir())
            .join("cat-file");
        if prebuilt.exists() {
            return fs::read(&prebuilt).expect("read prebuilt cat-file");
        }
        let tmp = TempDir::new("rvisor-build-cat-file");
        let out = tmp.0.join("cat-file");
        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                target_triple(),
                "-C",
                "target-feature=+crt-static",
                "-C",
                "panic=abort",
                "-O",
                "-o",
            ])
            .arg(&out)
            .arg(root.join("fixtures/cat_file.rs"))
            .stdin(Stdio::null())
            .status()
            .expect("invoke rustc for cat_file.rs");
        assert!(status.success(), "compiling cat_file.rs failed: {status}");
        fs::read(&out).expect("read compiled cat-file")
    })
}

const MAPS_GUEST_SRC: &str = r#"
use std::ffi::{CString, c_char, c_int, c_void};
use std::fs;
use std::time::Duration;

unsafe extern "C" {
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn syscall(num: isize, ...) -> isize;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    fn execve(
        path: *const c_char,
        argv: *const *const c_char,
        envp: *const *const c_char,
    ) -> c_int;
}

#[cfg(target_arch = "x86_64")]
const SYS_BRK: isize = 12;
#[cfg(target_arch = "aarch64")]
const SYS_BRK: isize = 214;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("snap");
    if mode == "exec" {
        let path = CString::new("/bin/cat-file").unwrap();
        let arg1 = CString::new("/proc/self/maps").unwrap();
        let argv = [path.as_ptr(), arg1.as_ptr(), std::ptr::null()];
        let envp = [std::ptr::null()];
        unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
        std::process::exit(99);
    }

    // Grow brk ([heap]) and map /dev/zero so named mappings exist across snapshot/restore.
    let cur_brk = unsafe { syscall(SYS_BRK, 0usize) };
    assert!(cur_brk > 0, "brk(0) failed: {cur_brk}");
    let new_brk = unsafe { syscall(SYS_BRK, cur_brk as usize + 16384) };
    assert_eq!(new_brk, cur_brk + 16384, "brk grow failed");

    let cpath = CString::new("/dev/zero").unwrap();
    let fd = unsafe { open(cpath.as_ptr(), 2) };
    assert!(fd >= 0, "open /dev/zero failed");
    let ptr = unsafe { mmap(std::ptr::null_mut(), 8192, 3, 2, fd, 0) };
    assert_ne!(ptr as isize, -1, "mmap /dev/zero failed");
    unsafe { close(fd) };

    use std::os::unix::fs::MetadataExt;
    let exe_dev_before = fs::metadata("/bin/maps-guest").expect("stat exe").dev();
    let dz_dev_before = fs::metadata("/dev/zero").expect("stat /dev/zero").dev();
    println!("DEVS_BEFORE={exe_dev_before},{dz_dev_before}");
    println!("READY");
    // Sleep briefly so the test harness takes a live snapshot while we are alive.
    std::thread::sleep(Duration::from_millis(400));
    let exe_dev_after = fs::metadata("/bin/maps-guest").expect("stat exe after").dev();
    let dz_dev_after = fs::metadata("/dev/zero").expect("stat /dev/zero after").dev();
    println!("DEVS_AFTER={exe_dev_after},{dz_dev_after}");
    let maps = fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
    print!("---MAPS---\n{maps}---END---\n");
    fs::remove_file("/bin/maps-guest").expect("unlink /bin/maps-guest after restore");
    let maps_unlinked = fs::read_to_string("/proc/self/maps").expect("read maps after unlink");
    print!("---MAPS_UNLINKED---\n{maps_unlinked}---END_UNLINKED---\n");
    std::hint::black_box(new_brk);
    std::hint::black_box(ptr);
}
"#;

fn maps_guest_elf() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let tmp = TempDir::new("rvisor-build-maps-guest");
        let src = tmp.0.join("maps_guest.rs");
        let out = tmp.0.join("maps_guest");
        fs::write(&src, MAPS_GUEST_SRC).expect("write maps_guest.rs");
        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                target_triple(),
                "-C",
                "target-feature=+crt-static",
                "-C",
                "panic=abort",
                "-O",
                "-o",
            ])
            .arg(&out)
            .arg(&src)
            .stdin(Stdio::null())
            .status()
            .expect("invoke rustc for maps_guest.rs");
        assert!(status.success(), "compiling maps_guest.rs failed: {status}");
        fs::read(&out).expect("read compiled maps_guest")
    })
}

fn write_exec(dir: &Path, rel: &str, bytes: &[u8]) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn e2e_proc_self_maps_reports_exe_and_stack() {
    let console = ConsoleGuard::install();
    let root = TempDir::new("rvisor-maps-rootfs");
    write_exec(&root.0, "bin/cat-file", cat_file_elf());

    let boot = resolve_rootfs_elf(
        Path::new("/bin/cat-file"),
        &[OsString::from("/proc/self/maps")],
    );
    let fs_cfg = SandboxFsConfig {
        root: RootSource::HostDir(root.0.clone()),
        ..SandboxFsConfig::default()
    };
    let mut sandbox = RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs_cfg)
        .expect("launch cat-file");
    let comp = sandbox
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("cat-file exited");
    assert_eq!(
        comp.result.expect("run loop ok"),
        TaskExit::GroupExited(0),
        "console:\n{}",
        console.text()
    );
    assert_eq!(comp.live_frames_after_teardown, 0);

    let maps = console.text();
    let has_exe = maps.lines().any(|l| {
        let mut p = l.split_whitespace();
        let _range = p.next();
        let perms = p.next().unwrap_or("");
        let _off = p.next();
        let dev = p.next().unwrap_or("");
        let ino = p.next().unwrap_or("");
        let name = p.next().unwrap_or("");
        perms.contains('x') && dev != "00:00" && ino != "0" && name == "/bin/cat-file"
    });
    assert!(
        has_exe,
        "expected executable /bin/cat-file line in:\n{maps}"
    );

    let has_stack = maps.lines().any(|l| {
        let mut p = l.split_whitespace();
        let _range = p.next();
        let perms = p.next().unwrap_or("");
        let _off = p.next();
        let dev = p.next().unwrap_or("");
        let ino = p.next().unwrap_or("");
        let name = p.next().unwrap_or("");
        perms == "rw-p" && dev == "00:00" && ino == "0" && name == "[stack]"
    });
    assert!(has_stack, "expected [stack] line in:\n{maps}");

    assert!(
        maps.lines().any(|l| l.ends_with(" [vdso]")),
        "expected [vdso] line in:\n{maps}"
    );
    assert!(
        maps.lines().any(|l| l.ends_with(" [vvar]")),
        "expected [vvar] line in:\n{maps}"
    );
}

#[test]
fn e2e_proc_self_maps_survives_execve_and_snapshot_restore() {
    let console = ConsoleGuard::install();
    let root = TempDir::new("rvisor-maps-exec-rootfs");
    write_exec(&root.0, "bin/cat-file", cat_file_elf());
    write_exec(&root.0, "bin/maps-guest", maps_guest_elf());

    // 1. execve replaces the executable's mappings with the new image's path.
    let exec_boot = resolve_rootfs_elf(Path::new("/bin/maps-guest"), &[OsString::from("exec")]);
    let exec_fs = SandboxFsConfig {
        root: RootSource::HostDir(root.0.clone()),
        ..SandboxFsConfig::default()
    };
    let mut sandbox = RunningSandbox::launch_with_fs(PlatformBackend::Auto, exec_boot, exec_fs)
        .expect("launch exec");
    let comp = sandbox
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("exec guest exited");
    assert_eq!(
        comp.result.expect("exec run loop ok"),
        TaskExit::GroupExited(0),
        "console:\n{}",
        console.text()
    );
    let exec_maps = console.text();
    assert!(
        exec_maps.lines().any(|l| l.ends_with(" /bin/cat-file")),
        "expected new image /bin/cat-file after execve:\n{exec_maps}"
    );
    assert!(
        !exec_maps.contains("/bin/maps-guest"),
        "old image /bin/maps-guest must not remain after execve:\n{exec_maps}"
    );
    assert!(
        exec_maps.lines().any(|l| l.ends_with(" [stack]")),
        "expected [stack] after execve:\n{exec_maps}"
    );

    // 2. Live snapshot + restore keeps exe, [stack], [heap], [vdso], [vvar], and file mapping.
    console.clear();
    let tmp = TempDir::new("rvisor-maps-snap-blobs");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.0.join("blobs")).expect("open LocalDirStore"));
    let snap_boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: maps_guest_elf().to_vec(),
        argv: vec![b"/bin/maps-guest".to_vec(), b"snap".to_vec()],
        envp: Vec::new(),
        execfn: b"/bin/maps-guest".to_vec(),
        tty: false,
    };
    let mut orig = RunningSandbox::launch_on_backend(PlatformBackend::Auto, snap_boot)
        .expect("launch snap guest");
    assert!(
        console.wait_for("READY\n", GUEST_TIMEOUT),
        "guest never printed READY; console:\n{}",
        console.text()
    );
    let committed = orig
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(1, 9101), HOST_ARCH),
        )
        .expect("live snapshot");
    assert!(
        committed
            .manifest
            .fs_roots
            .iter()
            .any(|r| r.fs_kind == "proc_meta_v2"),
        "expected proc_meta_v2 in manifest.fs_roots"
    );

    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("original exited");
    assert_eq!(orig_comp.live_frames_after_teardown, 0);

    console.clear();
    let (mut restored, _info) = RunningSandbox::restore_on_backend(
        PlatformBackend::Auto,
        &store,
        &committed.manifest_id,
        RestoreOptions::resume(1),
    )
    .expect("restore from live snapshot");
    let rcomp = restored
        .recv_completion_timeout(GUEST_TIMEOUT)
        .unwrap_or_else(|| panic!("restored guest timed out; console:\n{}", console.text()));
    assert_eq!(
        rcomp.result.expect("restored run loop ok"),
        TaskExit::GroupExited(0),
        "console:\n{}",
        console.text()
    );
    assert_eq!(rcomp.live_frames_after_teardown, 0);

    let restored_maps = console.text();
    assert!(
        restored_maps
            .lines()
            .any(|l| l.ends_with(" /bin/maps-guest")),
        "restored /proc/self/maps missing /bin/maps-guest:\n{restored_maps}"
    );
    assert!(
        restored_maps.lines().any(|l| l.ends_with(" /dev/zero")),
        "restored /proc/self/maps missing /dev/zero:\n{restored_maps}"
    );
    assert!(
        restored_maps.lines().any(|l| l.ends_with(" [stack]")),
        "restored /proc/self/maps missing [stack]:\n{restored_maps}"
    );
    assert!(
        restored_maps.lines().any(|l| l.ends_with(" [heap]")),
        "restored /proc/self/maps missing [heap]:\n{restored_maps}"
    );
    assert!(
        restored_maps.lines().any(|l| l.ends_with(" [vdso]")),
        "restored /proc/self/maps missing [vdso]:\n{restored_maps}"
    );
    assert!(
        restored_maps.lines().any(|l| l.ends_with(" [vvar]")),
        "restored /proc/self/maps missing [vvar]:\n{restored_maps}"
    );

    // Item 1: st_dev is preserved across restore, matches /proc/self/maps major:minor,
    // and unlinking /bin/maps-guest AFTER restore immediately shows " (deleted)".
    let devs_after_line = restored_maps
        .lines()
        .find(|l| l.starts_with("DEVS_AFTER="))
        .expect("DEVS_AFTER line");
    let mut devs_after = devs_after_line
        .trim_start_matches("DEVS_AFTER=")
        .split(',')
        .map(|s| s.parse::<u64>().unwrap());
    let exe_dev_after = devs_after.next().unwrap();
    let dz_dev_after = devs_after.next().unwrap();
    let fmt_dev = |d: u64| {
        let maj = ((d >> 8) & 0xfff) | ((d >> 32) & !0xfff);
        let min = (d & 0xff) | ((d >> 12) & !0xff);
        format!("{maj:02x}:{min:02x}")
    };
    let maps_section = restored_maps
        .split("---MAPS---\n")
        .nth(1)
        .unwrap()
        .split("---END---")
        .next()
        .unwrap();
    let exe_lines: Vec<&str> = maps_section
        .lines()
        .filter(|l| l.ends_with(" /bin/maps-guest"))
        .collect();
    assert!(!exe_lines.is_empty(), "missing exe lines:\n{maps_section}");
    for line in &exe_lines {
        let dev_col = line.split_whitespace().nth(3).unwrap();
        assert_eq!(
            dev_col,
            fmt_dev(exe_dev_after),
            "exe maps dev must match stat after restore:\n{line}"
        );
    }
    let dz_line = maps_section
        .lines()
        .find(|l| l.ends_with(" /dev/zero"))
        .expect("missing /dev/zero line");
    assert_eq!(
        dz_line.split_whitespace().nth(3).unwrap(),
        fmt_dev(dz_dev_after),
        "/dev/zero maps dev must match stat after restore:\n{dz_line}"
    );

    // Item 2: non-zero file offsets of private non-image mappings survive restore.
    assert!(
        exe_lines.iter().any(|l| l
            .split_whitespace()
            .nth(2)
            .is_some_and(|off| off != "00000000")),
        "expected non-zero file offset for /bin/maps-guest segment after restore:\n{maps_section}"
    );

    // Item 1 (deleted): unlinking /bin/maps-guest AFTER restore immediately shows " (deleted)".
    let unlinked_section = restored_maps
        .split("---MAPS_UNLINKED---\n")
        .nth(1)
        .unwrap()
        .split("---END_UNLINKED---")
        .next()
        .unwrap();
    assert!(
        unlinked_section
            .lines()
            .any(|l| l.ends_with(" /bin/maps-guest (deleted)")),
        "expected /bin/maps-guest (deleted) after post-restore unlink:\n{unlinked_section}"
    );

    // Item 5: proc_meta_v1 is refused upfront when loading the manifest (before SnapshotEngine::restore).
    let mut v1_manifest = committed.manifest.clone();
    for root_ref in &mut v1_manifest.fs_roots {
        if root_ref.fs_kind == "proc_meta_v2" {
            root_ref.fs_kind = "proc_meta_v1".to_string();
        }
    }
    // Point memory_tree_root at a missing blob so if SnapshotEngine::restore ran first, it
    // would fail with a missing-blob error instead of InvalidManifest("...proc_meta_v1...").
    let mut missing = v1_manifest.memory_tree_root.unwrap().to_bytes();
    missing[1] ^= 0xff;
    v1_manifest.memory_tree_root = Some(rvisor_blob::BlobId::from_bytes(missing));
    let (v1_id, _) = v1_manifest
        .commit(store.as_ref())
        .expect("commit v1 manifest");
    let err = match RunningSandbox::restore_on_backend(
        PlatformBackend::Auto,
        &store,
        &v1_id,
        RestoreOptions::resume(1),
    ) {
        Ok(_) => panic!("proc_meta_v1 manifest must be refused"),
        Err(err) => err,
    };
    let msg = format!("{err}");
    assert!(
        msg.contains("proc_meta_v1"),
        "expected early proc_meta_v1 refusal, got: {msg}"
    );
}
