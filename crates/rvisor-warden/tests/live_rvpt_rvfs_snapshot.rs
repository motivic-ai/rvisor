#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Phase 2 Step 4C end-to-end live snapshot/restore integration tests for:
//! 1. Modified `TmpFs` + open file with non-zero seek offset + pipe with unread
//!    buffered bytes + `cwd` + `umask` (`RVFS0001`).
//! 2. `/proc/self/{comm,cmdline,exe,limits}` round-trip (`proc_meta_v2` +
//!    `RVPT0001` rlimits).
//! 3. Multi-thread (`clone`) live snapshot/restore (`RVPT0001`).
//! 4. Multi-process (`fork`) live snapshot/restore (`RVPT0001` + multi-space).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions, SnapshotParts};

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
        std::fs::create_dir_all(&p).expect("create tempdir");
        Self(p)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

#[repr(C)]
struct RLimit {
    rlim_cur: u64,
    rlim_max: u64,
}

unsafe extern "C" {
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn umask(mask: u32) -> u32;
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn setrlimit(resource: i32, rlim: *const RLimit) -> i32;
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(status: i32) -> !;
}

const PR_SET_NAME: i32 = 15;
const RLIMIT_NOFILE: i32 = 7;

fn emit(line: &str) {
    let mut out = std::io::stdout().lock();
    out.write_all(line.as_bytes()).unwrap();
    out.write_all(b"\n").unwrap();
    out.flush().unwrap();
}

fn wait_for_resume() {
    for _ in 0..2000 {
        if let Ok(events) = fs::read_to_string("/run/rvisor/events") {
            if events.contains("resumed 1") {
                return;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for resumed 1 in /run/rvisor/events");
}

fn read_exact_fd(fd: i32, buf: &mut [u8]) {
    let mut off = 0;
    while off < buf.len() {
        let n = unsafe { read(fd, buf.as_mut_ptr().add(off).cast(), buf.len() - off) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("read(fd={fd}) failed: {err}");
        }
        assert!(n > 0, "unexpected EOF on fd={fd}");
        off += n as usize;
    }
}

fn write_all_fd(fd: i32, buf: &[u8]) {
    let mut off = 0;
    while off < buf.len() {
        let n = unsafe { write(fd, buf.as_ptr().add(off).cast(), buf.len() - off) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("write(fd={fd}) failed: {err}");
        }
        off += n as usize;
    }
}

fn mode_vfs() {
    fs::create_dir_all("/tmp/work/sub").expect("mkdir /tmp/work/sub");
    let full_payload = b"0123456789ABCDEF-step4c-payload";
    fs::write("/tmp/work/sub/data.txt", full_payload).expect("write data.txt");

    let mut file = File::open("/tmp/work/sub/data.txt").expect("open data.txt");
    file.seek(SeekFrom::Start(10)).expect("seek to 10");

    let mut fds = [-1i32; 2];
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0, "pipe");
    let pipe_payload = b"PIPE_BUFFERED_4C";
    write_all_fd(fds[1], pipe_payload);

    std::env::set_current_dir("/tmp/work/sub").expect("chdir");
    let _old_umask = unsafe { umask(0o077) };

    emit("READY");
    wait_for_resume();

    let mut rest = Vec::new();
    file.read_to_end(&mut rest).expect("read remaining from open file");
    assert_eq!(rest.as_slice(), &full_payload[10..], "open FD offset/content mismatch");

    let mut pipe_buf = vec![0u8; pipe_payload.len()];
    read_exact_fd(fds[0], &mut pipe_buf);
    assert_eq!(pipe_buf.as_slice(), pipe_payload, "pipe buffer mismatch");
    unsafe {
        close(fds[0]);
        close(fds[1]);
    }

    let cwd = std::env::current_dir().expect("getcwd");
    assert_eq!(cwd.to_str().unwrap(), "/tmp/work/sub", "cwd mismatch");

    let prev_umask = unsafe { umask(0o022) };
    assert_eq!(prev_umask, 0o077, "umask mismatch");

    let rel = fs::read("data.txt").expect("relative read data.txt");
    assert_eq!(rel.as_slice(), full_payload, "relative tmpfs file mismatch");

    emit("PASS_VFS");
}

fn mode_proc() {
    let name = b"step4c_comm\0";
    assert_eq!(
        unsafe { prctl(PR_SET_NAME, name.as_ptr() as usize, 0, 0, 0) },
        0,
        "prctl(PR_SET_NAME)"
    );
    let lim = RLimit {
        rlim_cur: 512,
        rlim_max: 2048,
    };
    assert_eq!(
        unsafe { setrlimit(RLIMIT_NOFILE, &lim) },
        0,
        "setrlimit(RLIMIT_NOFILE)"
    );

    let comm_before = fs::read_to_string("/proc/self/comm").expect("read comm before");
    let cmdline_before = fs::read("/proc/self/cmdline").expect("read cmdline before");
    let exe_before = fs::read_link("/proc/self/exe").expect("readlink exe before");
    let limits_before = fs::read_to_string("/proc/self/limits").expect("read limits before");

    assert_eq!(comm_before, "step4c_comm\n", "comm before");
    assert_eq!(
        cmdline_before,
        b"/usr/local/bin/step4c-probe\0proc\0--tag=alpha\0",
        "cmdline before"
    );
    assert_eq!(
        exe_before.to_str().unwrap(),
        "/usr/local/bin/step4c-probe",
        "exe before"
    );
    let nofile_line_before = limits_before
        .lines()
        .find(|l| l.starts_with("Max open files"))
        .expect("Max open files line before");
    assert!(
        nofile_line_before.contains("512") && nofile_line_before.contains("2048"),
        "unexpected nofile line before: {nofile_line_before}"
    );

    emit("READY");
    wait_for_resume();

    let comm_after = fs::read_to_string("/proc/self/comm").expect("read comm after");
    let cmdline_after = fs::read("/proc/self/cmdline").expect("read cmdline after");
    let exe_after = fs::read_link("/proc/self/exe").expect("readlink exe after");
    let limits_after = fs::read_to_string("/proc/self/limits").expect("read limits after");

    assert_eq!(comm_after, comm_before, "comm mismatch after restore");
    assert_eq!(cmdline_after, cmdline_before, "cmdline mismatch after restore");
    assert_eq!(exe_after, exe_before, "exe mismatch after restore");
    assert_eq!(limits_after, limits_before, "limits mismatch after restore");

    emit("PASS_PROC");
}

fn mode_multithread() {
    let worker_ready = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    let counter = Arc::new(AtomicU64::new(0));

    let wr = Arc::clone(&worker_ready);
    let g = Arc::clone(&go);
    let c = Arc::clone(&counter);
    let handle = thread::spawn(move || {
        wr.store(true, Ordering::Release);
        while !g.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
        }
        c.fetch_add(42, Ordering::SeqCst);
    });

    while !worker_ready.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(2));
    }

    emit("READY");
    wait_for_resume();

    go.store(true, Ordering::Release);
    handle.join().expect("join worker thread");
    assert_eq!(counter.load(Ordering::SeqCst), 42, "worker counter mismatch");

    emit("PASS_MULTITHREAD");
}

fn mode_fork() {
    let mut p2c = [-1i32; 2];
    let mut c2p = [-1i32; 2];
    assert_eq!(unsafe { pipe(p2c.as_mut_ptr()) }, 0, "pipe p2c");
    assert_eq!(unsafe { pipe(c2p.as_mut_ptr()) }, 0, "pipe c2p");

    let pid = unsafe { fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        unsafe {
            close(p2c[1]);
            close(c2p[0]);
        }
        write_all_fd(c2p[1], b"CHILD_READY");
        let mut go = [0u8; 1];
        read_exact_fd(p2c[0], &mut go);
        if go[0] != b'G' {
            unsafe { _exit(91) };
        }
        write_all_fd(c2p[1], b"CHILD_AFTER_RESTORE");
        unsafe {
            close(p2c[0]);
            close(c2p[1]);
            _exit(7);
        }
    }

    unsafe {
        close(p2c[0]);
        close(c2p[1]);
    }
    let mut ready_buf = [0u8; 11];
    read_exact_fd(c2p[0], &mut ready_buf);
    assert_eq!(&ready_buf, b"CHILD_READY");

    emit("READY");
    wait_for_resume();

    write_all_fd(p2c[1], b"G");
    let mut reply = [0u8; 19];
    read_exact_fd(c2p[0], &mut reply);
    assert_eq!(&reply, b"CHILD_AFTER_RESTORE");

    let mut status = 0i32;
    let waited = unsafe { waitpid(pid, &mut status, 0) };
    assert_eq!(waited, pid, "waitpid returned wrong pid");
    assert_eq!(status & 0x7f, 0, "child did not exit normally: status={status}");
    assert_eq!((status >> 8) & 0xff, 7, "child exit code mismatch");

    unsafe {
        close(p2c[1]);
        close(c2p[0]);
    }
    emit("PASS_FORK");
}

fn main() {
    let mode = std::env::args().nth(1).expect("mode arg");
    match mode.as_str() {
        "vfs" => mode_vfs(),
        "proc" => mode_proc(),
        "multithread" => mode_multithread(),
        "fork" => mode_fork(),
        other => panic!("unknown mode: {other}"),
    }
}
"#;

fn build_guest(source: &str) -> Vec<u8> {
    let dir = TempDirGuard::new("rvisor-step4c-guest-build");
    let src = dir.0.join("guest.rs");
    let out = dir.0.join("guest");
    std::fs::write(&src, source).expect("write guest.rs");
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
        .expect("invoke rustc for step4c guest");
    assert!(status.success(), "building step4c guest failed: {status}");
    std::fs::read(&out).expect("read compiled guest ELF")
}

fn run_live_snapshot_round_trip(
    mode: &str,
    extra_args: &[&str],
    execfn: &str,
    job_id: JobId,
    expected_pass_marker: &str,
) {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    let console = ConsoleGuard::install();
    let tmp = TempDirGuard::new(&format!("rvisor-step4c-{mode}"));
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.0.join("blobs")).expect("open LocalDirStore"));

    let mut argv = vec![execfn.as_bytes().to_vec(), mode.as_bytes().to_vec()];
    for a in extra_args {
        argv.push(a.as_bytes().to_vec());
    }
    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: ELF.get_or_init(|| build_guest(GUEST_SRC)).clone(),
        argv,
        envp: Vec::new(),
        execfn: execfn.as_bytes().to_vec(),
        tty: false,
    };

    let mut orig = RunningSandbox::launch_on_backend(PlatformBackend::Auto, boot)
        .expect("launch original sandbox");
    assert!(
        console.wait_for("READY\n", GUEST_TIMEOUT),
        "guest `{mode}` never printed READY; console:\n{}",
        console.text()
    );

    let committed = orig
        .snapshot_live(&store, CaptureOptions::durable_full(job_id, HOST_ARCH))
        .expect("live snapshot should succeed");
    assert!(
        committed
            .manifest
            .table_entries
            .iter()
            .any(|t| t.table_name == "task_tables_rvpt0001"),
        "expected RVPT0001 in manifest.table_entries"
    );
    assert!(
        committed
            .manifest
            .fs_roots
            .iter()
            .any(|r| r.fs_kind == "vfs_rvfs0001"),
        "expected RVFS0001 in manifest.fs_roots"
    );

    orig.send_sigkill().expect("SIGKILL original sandbox");
    let orig_comp = orig
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("original sandbox exited after SIGKILL");
    assert_eq!(
        orig_comp.live_frames_after_teardown, 0,
        "original sandbox leaked frames"
    );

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
        .unwrap_or_else(|| {
            panic!(
                "restored `{mode}` did not complete within {GUEST_TIMEOUT:?}; console:\n{}",
                console.text()
            )
        });
    assert_eq!(
        rcomp.result.expect("restored run loop ok"),
        TaskExit::GroupExited(0),
        "restored `{mode}` failed; console:\n{}",
        console.text()
    );
    assert_eq!(
        rcomp.live_frames_after_teardown, 0,
        "restored `{mode}` leaked frames"
    );
    assert!(
        console.text().contains(expected_pass_marker),
        "expected `{expected_pass_marker}` in console:\n{}",
        console.text()
    );
}

#[test]
fn live_snapshot_restore_preserves_tmpfs_open_fds_pipe_cwd_and_umask() {
    run_live_snapshot_round_trip(
        "vfs",
        &[],
        "/bin/step4c-probe",
        JobId::new(40, 1),
        "PASS_VFS\n",
    );
}

#[test]
fn live_snapshot_restore_preserves_proc_self_comm_cmdline_exe_and_limits() {
    run_live_snapshot_round_trip(
        "proc",
        &["--tag=alpha"],
        "/usr/local/bin/step4c-probe",
        JobId::new(40, 2),
        "PASS_PROC\n",
    );
}

#[test]
fn live_snapshot_restore_preserves_multithread_clone_via_rvpt0001() {
    run_live_snapshot_round_trip(
        "multithread",
        &[],
        "/bin/step4c-probe",
        JobId::new(40, 3),
        "PASS_MULTITHREAD\n",
    );
}

#[test]
fn live_snapshot_restore_preserves_multiprocess_fork_via_rvpt0001() {
    run_live_snapshot_round_trip(
        "fork",
        &[],
        "/bin/step4c-probe",
        JobId::new(40, 4),
        "PASS_FORK\n",
    );
}

fn snapshot_fd_tables(mode: &str) {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    let console = ConsoleGuard::install();
    let tmp = TempDirGuard::new("rvisor-snapshot-fds");
    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: ELF
            .get_or_init(|| build_guest(include_str!("guests/snapshot_fds.rs")))
            .clone(),
        argv: vec![b"/probe".to_vec(), mode.as_bytes().to_vec()],
        envp: Vec::new(),
        execfn: b"/probe".to_vec(),
        tty: false,
    };
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.0.join("blobs")).unwrap());
    let guest = RunningSandbox::launch_on_backend(PlatformBackend::Auto, boot).unwrap();
    if matches!(mode, "inherited" | "retired") {
        assert!(
            console.wait_for("baseline\n", GUEST_TIMEOUT),
            "{}",
            console.text()
        );
    }
    if mode != "retired" {
        assert!(
            console.wait_for("child ready\n", GUEST_TIMEOUT),
            "{}",
            console.text()
        );
    }

    let mut opts = CaptureOptions::durable_full(JobId::new(40, 5), HOST_ARCH);
    opts.parts = SnapshotParts::MEMORY;
    let result = guest.snapshot_live(&store, opts);
    if matches!(mode, "inherited" | "opened" | "guestfs") {
        let Err(err) = result else {
            panic!("memory-only snapshot accepted changed open fds");
        };
        assert!(
            err.to_string().contains("guest changed its open fds"),
            "{err}"
        );
        return;
    }
    let snapshot = result.unwrap();
    assert_eq!(snapshot.manifest.parts, SnapshotParts::MEMORY);
    if mode == "retired" {
        drop(guest);
        console.clear();
        let (mut restored, _) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &snapshot.manifest_id,
            RestoreOptions::resume(1),
        )
        .unwrap();
        restored
            .send_signal(rvisor_kernel_abi::signal::SIGUSR1)
            .unwrap();
        assert!(
            console.wait_for("restored\n", GUEST_TIMEOUT),
            "{}",
            console.text()
        );
        let done = restored.recv_completion_timeout(GUEST_TIMEOUT).unwrap();
        assert_eq!(done.result.unwrap(), TaskExit::GroupExited(0));
    }
}

#[test]
fn fd_owner_memory_snapshot_refuses_inherited_fd_after_leader_exit() {
    snapshot_fd_tables("inherited");
}

#[test]
fn fd_owner_memory_snapshot_restores_after_last_user_exits() {
    snapshot_fd_tables("retired");
}

#[test]
fn fd_owner_memory_snapshot_refuses_fd_opened_after_fork() {
    snapshot_fd_tables("opened");
}

#[test]
fn fd_owner_memory_snapshot_refuses_guestfs_fd_opened_after_fork() {
    snapshot_fd_tables("guestfs");
}

#[test]
fn fd_owner_memory_snapshot_accepts_baseline_fork() {
    snapshot_fd_tables("baseline");
}
