// Requires dynamically-linked glibc Linux (`LD_PRELOAD` `cdylib` and `libc::close_range`).
#![cfg(all(target_os = "linux", target_env = "gnu"))]

//! Keeps the `nv_interpose` example alive without a GPU: this test binary runs itself under
//! `LD_PRELOAD` against a stand-in device root (regular files and a FIFO where the device
//! nodes would be) with a real `rvisor-warden-gpuio` broker. A stand-in node answers every
//! ioctl with `ENOTTY`, which only the broker's descriptor can produce: the placeholder in
//! the process is `O_PATH` (`EBADF`) and a call the proxy refuses is `EINVAL`.

use std::ffi::{CString, c_int, c_void};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion, IoctlKind};

const VICTIM_ENV: &str = "NV_INTERPOSE_VICTIM_ROOT";
const PASS_VICTIM_ENV: &str = "NV_INTERPOSE_PASS_VICTIM_ROOT";
const PAGE: usize = 4096;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-nv-interpose-test-{}-{n}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, rel: &str, bytes: &[u8]) -> &Self {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        self
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits for `child` with a deadline and returns its exit status and standard output.
fn collect(child: &mut Reaped, what: &str) -> (ExitStatus, String) {
    let mut stdout = child.0.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "{what} timed out");
        std::thread::sleep(Duration::from_millis(50));
    };
    (status, reader.join().unwrap())
}

fn run(mut cmd: Command, what: &str) -> (ExitStatus, String) {
    let mut child = Reaped(cmd.spawn().unwrap_or_else(|e| panic!("spawn {what}: {e}")));
    collect(&mut child, what)
}

fn page() -> Vec<u8> {
    (0..PAGE).map(|i| (i % 251) as u8).collect()
}

/// A one-GPU host on driver 580.95.05, which has no ABI profile of its own.
fn stand_in_root() -> Fixture {
    let fx = Fixture::new();
    let nv = "proc/driver/nvidia";
    fx.file(
        "proc/devices",
        b"Character devices:\n195 nvidia\n195 nvidiactl\n236 nvidia-uvm\n",
    )
    .file(
        &format!("{nv}/version"),
        b"NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build\n",
    )
    .file(
        &format!("{nv}/gpus/0000:01:00.0/information"),
        b"Model: \t\t Stand-in\nGPU UUID: \t GPU-5c7b3e7a-0e9f-4c2d-8b51-3f0d6a1c2e94\n\
              Bus Location: \t 0000:01:00.0\nDevice Minor: \t 0\nGPU Excluded:\t No\n",
    )
    .file("dev/nvidiactl", &page())
    .file("dev/nvidia-uvm", &page())
    .file("dev/nvidia-modeset", b"");
    let fifo = CString::new(fx.0.join("dev/nvidia0").to_str().unwrap()).unwrap();
    // SAFETY: `fifo` is a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    // A second name for the FIFO that the interposer does not take for a device.
    fs::hard_link(fx.0.join("dev/nvidia0"), fx.0.join("poke")).unwrap();
    fx
}

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn open(root: &Path, node: &str) -> c_int {
    let path = CString::new(root.join("dev").join(node).to_str().unwrap()).unwrap();
    // SAFETY: `path` is a NUL-terminated path.
    unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) }
}

/// The errno of one ioctl, 0 if it succeeded.
fn ioctl(fd: c_int, request: u64, arg: *mut c_void) -> c_int {
    // SAFETY: the device under test validates `arg`; the stand-ins never touch it.
    match unsafe { libc::ioctl(fd, request as libc::Ioctl, arg) } {
        -1 => errno(),
        _ => 0,
    }
}

fn frontend(nr: u32, size: u32) -> u64 {
    (3 << 30) | (u64::from(size) << 16) | (u64::from(c::NV_IOCTL_MAGIC) << 8) | u64::from(nr)
}

/// The mapping line of `/proc/self/maps` that holds `addr`.
fn mapping_of(addr: usize) -> String {
    let maps = fs::read_to_string("/proc/self/maps").unwrap();
    maps.lines()
        .find(|l| {
            let (lo, hi) = l.split_once(' ').unwrap().0.split_once('-').unwrap();
            let (lo, hi) = (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16));
            lo.unwrap() <= addr && addr < hi.unwrap()
        })
        .unwrap_or_default()
        .to_owned()
}

/// Region backing for OS-descriptor memory: the range keeps its bytes and protection and
/// becomes a shared mapping of a memory file the broker holds.
fn stand_in_backing() {
    type Back = extern "C" fn(u64, u64, c_int) -> c_int;
    // SAFETY: looks up a symbol of the preloaded interposer.
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"rvisor_nv_interpose_back".as_ptr()) };
    assert!(!sym.is_null(), "the interposer exports its test hook");
    // SAFETY: the hook has this signature.
    let back: Back = unsafe { std::mem::transmute::<*mut c_void, Back>(sym) };
    let len = 4 * PAGE;
    // SAFETY: a fresh private anonymous mapping this function owns.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(base, libc::MAP_FAILED);
    // SAFETY: `base` is a writable mapping of `len` bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut(base.cast::<u8>(), len) };
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let addr = base as u64;
    // SAFETY: the last page of the range becomes read-only.
    assert_eq!(
        unsafe {
            libc::mprotect(
                base.cast::<u8>().add(3 * PAGE).cast(),
                PAGE,
                libc::PROT_READ,
            )
        },
        0
    );
    assert_eq!(
        back(addr + 1, PAGE as u64, 0),
        libc::EINVAL,
        "not page-aligned"
    );
    assert_eq!(
        back(addr, len as u64, 1),
        libc::EINVAL,
        "a read-only page cannot be pinned for writing"
    );
    assert_eq!(back(addr, len as u64, 0), 0);
    assert!(mapping_of(base as usize).contains("rvisor-nv-standin"));
    assert!(mapping_of(base as usize).starts_with(&format!("{addr:x}-")));
    assert!(
        mapping_of(base as usize + 3 * PAGE).contains(" r--s "),
        "protection kept"
    );
    assert!(
        bytes.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8),
        "bytes kept"
    );
    bytes[0] = 7;
    assert_eq!(
        back(addr + PAGE as u64, PAGE as u64, 1),
        0,
        "inside the same region"
    );
    assert_eq!(
        back(addr + 3 * PAGE as u64, 2 * PAGE as u64, 0),
        libc::EINVAL,
        "overlaps the region without lying inside it"
    );
    // SAFETY: a private mapping of this executable, and one fresh page unmapped at once
    // (last, so nothing reuses its address).
    let (hole, file) = unsafe {
        let fd = libc::open(c"/proc/self/exe".as_ptr(), libc::O_RDONLY);
        let file = libc::mmap(
            std::ptr::null_mut(),
            PAGE,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd,
            0,
        );
        libc::close(fd);
        let anon = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        let hole = libc::mmap(std::ptr::null_mut(), PAGE, libc::PROT_READ, anon, -1, 0);
        assert_eq!(libc::munmap(hole, PAGE), 0);
        (hole, file)
    };
    assert_eq!(back(hole as u64, PAGE as u64, 0), libc::EFAULT, "unmapped");
    assert_ne!(file, libc::MAP_FAILED);
    assert_eq!(
        back(file as u64, PAGE as u64, 0),
        libc::EINVAL,
        "file-backed memory"
    );
    // SAFETY: a fresh shared anonymous mapping, as libcuda gives OS-descriptor memory.
    let shared = unsafe {
        let flags = libc::MAP_SHARED | libc::MAP_ANONYMOUS;
        libc::mmap(
            std::ptr::null_mut(),
            PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            flags,
            -1,
            0,
        )
    };
    assert_ne!(shared, libc::MAP_FAILED);
    // SAFETY: `shared` is a writable page.
    unsafe { *shared.cast::<u8>() = 42 };
    assert_eq!(
        back(shared as u64, PAGE as u64, 1),
        0,
        "shared anonymous memory"
    );
    assert!(mapping_of(shared as usize).contains("rvisor-nv-standin"));
    // SAFETY: as above.
    assert_eq!(unsafe { *shared.cast::<u8>() }, 42);

    // Regression (PR #476 finding 1): unmapping a backed range and mapping fresh anonymous
    // memory at the same address must prune the stale entry and back the new mapping instead
    // of handing out the old memfd.
    let first_line = mapping_of(shared as usize);
    let first_ino = first_line
        .split_ascii_whitespace()
        .nth(4)
        .unwrap()
        .to_owned();
    // SAFETY: `shared` is our single-page mapping; remap at the exact same address.
    unsafe {
        assert_eq!(libc::munmap(shared, PAGE), 0);
        let again = libc::mmap(
            shared,
            PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE,
            -1,
            0,
        );
        assert_eq!(again, shared, "re-mapped at the same address");
        *again.cast::<u8>() = 99;
    }
    assert_eq!(
        back(shared as u64, PAGE as u64, 1),
        0,
        "re-backing after munmap+remap"
    );
    let second_line = mapping_of(shared as usize);
    assert!(
        second_line.contains("rvisor-nv-standin"),
        "expected fresh stand-in mapping, got: {second_line}"
    );
    let second_ino = second_line
        .split_ascii_whitespace()
        .nth(4)
        .unwrap()
        .to_owned();
    assert_ne!(
        first_ino, second_ino,
        "must allocate a fresh memfd after munmap+remap"
    );
    // SAFETY: `shared` is writable.
    assert_eq!(unsafe { *shared.cast::<u8>() }, 99);
}

extern "C" fn vfork_close_all(_: *mut c_void) -> c_int {
    // SAFETY: runs inside a CLONE_VM|CLONE_VFORK child; closes descriptors through the
    // interposed `close_range` and immediately `_exit`s.
    unsafe {
        libc::close_range(3, u32::MAX, 0);
        libc::_exit(0);
    }
}

fn victim(root: &Path) {
    let abi = DriverAbi::for_version(DriverVersion::parse("580.196.11").unwrap(), true).unwrap();
    let Some(IoctlKind::Simple { size }) = abi
        .frontend_ioctl(c::NV_ESC_CHECK_VERSION_STR)
        .map(|s| s.kind)
    else {
        panic!("NV_ESC_CHECK_VERSION_STR is not a flat ioctl in the R580 profile");
    };
    let version = frontend(c::NV_ESC_CHECK_VERSION_STR, size);
    let mut block = vec![0u8; size as usize];
    let arg = block.as_mut_ptr().cast::<c_void>();

    let ctl = open(root, "nvidiactl");
    assert!(ctl >= 0, "open nvidiactl: errno {}", errno());
    // SAFETY: plain descriptor queries.
    unsafe {
        assert_eq!(libc::fcntl(ctl, libc::F_GETFL), libc::O_RDWR);
        assert_eq!(
            libc::fcntl(ctl, libc::F_SETFL, libc::O_RDWR | libc::O_NONBLOCK),
            0
        );
        assert_eq!(
            libc::fcntl(ctl, libc::F_GETFL),
            libc::O_RDWR | libc::O_NONBLOCK
        );
    }

    assert_eq!(
        ioctl(ctl, version, arg),
        libc::ENOTTY,
        "issued by the broker"
    );
    assert_eq!(
        ioctl(ctl, frontend(0xEE, 16), arg),
        libc::EINVAL,
        "refused by the proxy"
    );
    assert_eq!(
        ioctl(ctl, version, PAGE as *mut c_void),
        libc::EFAULT,
        "bad pointer"
    );
    // SAFETY: a raw system call with the arguments of the ioctl above.
    let raw = unsafe { libc::syscall(libc::SYS_ioctl, ctl, version, arg) };
    assert_eq!(
        (raw, errno()),
        (-1, libc::EBADF),
        "a raw system call meets the placeholder"
    );

    // SAFETY: maps one page of the stand-in file read-only at an address the kernel picks.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE,
            libc::PROT_READ,
            libc::MAP_SHARED,
            ctl,
            0,
        )
    };
    assert_ne!(
        map,
        libc::MAP_FAILED,
        "mmap of the broker's descriptor: errno {}",
        errno()
    );
    // SAFETY: `map` is a readable mapping of `PAGE` bytes.
    assert_eq!(
        unsafe { std::slice::from_raw_parts(map.cast::<u8>(), PAGE) },
        page()
    );

    // SAFETY: plain descriptor calls on descriptors this function owns.
    unsafe {
        let twin = libc::dup(ctl);
        assert!(twin >= 0);
        assert_eq!(libc::close(ctl), 0);
        assert_eq!(
            ioctl(twin, version, arg),
            libc::ENOTTY,
            "the duplicate keeps the open"
        );
        assert_eq!(libc::close(twin), 0);
        assert_eq!(ioctl(twin, version, arg), libc::EBADF);
    }

    assert_eq!(
        (open(root, "nvidia1"), errno()),
        (-1, libc::ENOENT),
        "unassigned GPU"
    );
    assert_eq!((open(root, "nvidia-modeset"), errno()), (-1, libc::ENOENT));

    let uvm = open(root, "nvidia-uvm");
    assert!(uvm >= 0, "open nvidia-uvm: errno {}", errno());
    let mut params = [0u8; 64];
    let pageable = u64::from(c::UVM_PAGEABLE_MEM_ACCESS);
    assert_eq!(
        ioctl(uvm, pageable, params.as_mut_ptr().cast()),
        libc::ENOTTY
    );
    assert_eq!(
        ioctl(uvm, 0x7FFF_0000, params.as_mut_ptr().cast()),
        libc::EINVAL
    );

    let gpu = open(root, "nvidia0");
    assert!(gpu >= 0, "open nvidia0: errno {}", errno());
    let mut set = [libc::pollfd {
        fd: gpu,
        events: libc::POLLIN,
        revents: 0,
    }];
    // SAFETY: `set` is one valid pollfd.
    assert_eq!(
        unsafe { libc::poll(set.as_mut_ptr(), 1, 0) },
        0,
        "nothing latched yet"
    );
    fs::OpenOptions::new()
        .write(true)
        .open(root.join("poke"))
        .unwrap()
        .write_all(b"x")
        .unwrap();
    // SAFETY: as above.
    assert_eq!(
        unsafe { libc::poll(set.as_mut_ptr(), 1, 10_000) },
        1,
        "the broker's latch"
    );
    assert_ne!(set[0].revents & libc::POLLIN, 0);

    stand_in_backing();

    // SAFETY: the child only issues system calls and `_exit`s.
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        let inherited = ioctl(gpu, version, arg);
        let fresh = open(root, "nvidiactl");
        let ok =
            inherited == libc::EBADF && fresh >= 0 && ioctl(fresh, version, arg) == libc::ENOTTY;
        // SAFETY: leaves without running the parent's exit handlers.
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    let mut status = 0;
    // SAFETY: `child` is this process's child.
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert_eq!(
        status, 0,
        "forked child: dead inherited descriptor, working fresh open"
    );
    assert_eq!(
        ioctl(gpu, version, arg),
        libc::ENOTTY,
        "the parent is untouched by the fork"
    );

    // Regression (PR #476 finding 2): a `vfork` / `CLONE_VM` child shares memory with the
    // parent and skips `pthread_atfork`; its `close_range` must NOT close the parent's
    // broker descriptors.
    let mut stack = vec![0u8; 64 * 1024];
    // SAFETY: `stack` lives until `waitpid` reaps the clone child; stack top is 16-byte aligned.
    let top = unsafe { stack.as_mut_ptr().add(stack.len() & !15) };
    let vchild = unsafe {
        libc::clone(
            vfork_close_all,
            top.cast(),
            libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
            std::ptr::null_mut(),
        )
    };
    assert!(vchild > 0, "clone(CLONE_VM|CLONE_VFORK): errno {}", errno());
    let mut vstatus = 0;
    // SAFETY: `vchild` is our child.
    assert_eq!(unsafe { libc::waitpid(vchild, &mut vstatus, 0) }, vchild);
    assert_eq!(vstatus, 0);
    assert_eq!(
        ioctl(gpu, version, arg),
        libc::ENOTTY,
        "parent device fd survives vfork child's close_range"
    );

    // Regression (PR #476 finding 3): the broker is double-forked, so a program that forks
    // one worker and loops `while (wait(NULL) > 0)` reaps only its own child and returns
    // immediately with ECHILD instead of hanging on the broker.
    // SAFETY: child immediately `_exit(0)`s.
    let worker = unsafe { libc::fork() };
    assert!(worker >= 0);
    if worker == 0 {
        // SAFETY: immediate exit.
        unsafe { libc::_exit(0) };
    }
    let mut reaped = 0;
    loop {
        // SAFETY: plain `wait(NULL)`.
        let r = unsafe { libc::wait(std::ptr::null_mut()) };
        if r > 0 {
            reaped += 1;
        } else {
            assert_eq!(errno(), libc::ECHILD);
            break;
        }
    }
    assert_eq!(
        reaped, 1,
        "only the program's own child was visible to wait"
    );

    println!("victim: PASS");
}

#[test]
fn victim_under_the_interposer() {
    if let Some(root) = std::env::var_os(VICTIM_ENV) {
        victim(Path::new(&root));
    }
}

/// Pass-through mode: the same hooks, no proxy; every call reaches the stand-in file.
fn pass_victim(root: &Path) {
    let abi = DriverAbi::for_version(DriverVersion::parse("580.196.11").unwrap(), true).unwrap();
    let Some(IoctlKind::Simple { size }) = abi
        .frontend_ioctl(c::NV_ESC_CHECK_VERSION_STR)
        .map(|s| s.kind)
    else {
        panic!("NV_ESC_CHECK_VERSION_STR is not a flat ioctl in the R580 profile");
    };
    let version = frontend(c::NV_ESC_CHECK_VERSION_STR, size);
    let mut block = vec![0u8; size as usize];
    let arg = block.as_mut_ptr().cast::<c_void>();
    let ctl = open(root, "nvidiactl");
    assert!(ctl >= 0, "open nvidiactl: errno {}", errno());
    // SAFETY: plain descriptor calls on a descriptor this function owns.
    unsafe {
        assert_eq!(
            libc::fcntl(ctl, libc::F_GETFL) & libc::O_ACCMODE,
            libc::O_RDWR
        );
        let raw = libc::syscall(libc::SYS_ioctl, ctl, version, arg);
        assert_eq!((raw, errno()), (-1, libc::ENOTTY), "a real descriptor");
    }
    assert_eq!(ioctl(ctl, version, arg), libc::ENOTTY);
    assert_eq!(
        ioctl(ctl, frontend(0xEE, 16), arg),
        libc::ENOTTY,
        "no proxy to refuse"
    );
    assert!(open(root, "nvidia-modeset") >= 0);
    println!("pass-victim: PASS");
}

#[test]
fn pass_victim_under_the_interposer() {
    if let Some(root) = std::env::var_os(PASS_VICTIM_ENV) {
        pass_victim(Path::new(&root));
    }
}

fn interposer_lib() -> String {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut build = Command::new(cargo);
    build
        .args([
            "build",
            "--quiet",
            "-p",
            "rvisor-warden-gpuio",
            "--example",
            "nv_interpose",
        ])
        .arg("--message-format=json")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    let (status, messages) = run(build, "cargo build --example nv_interpose");
    assert!(
        status.success(),
        "cargo build --example nv_interpose: {status}"
    );
    messages
        .split('"')
        .find(|s| s.ends_with("/libnv_interpose.so"))
        .expect("cargo reports the built library")
        .to_owned()
}

#[test]
fn pass_through_mode_times_the_driver_calls_without_the_proxy() {
    let lib = interposer_lib();
    let fx = stand_in_root();
    let stats = fx.0.join("stats");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "pass_victim_under_the_interposer", "--nocapture"])
        .env(PASS_VICTIM_ENV, &fx.0)
        .env("LD_PRELOAD", &lib)
        .env("RVISOR_NV_PASSTHROUGH", "1")
        .env("RVISOR_NV_DEV_ROOT", &fx.0)
        .env("RVISOR_NV_STATS", &stats)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = Reaped(cmd.spawn().expect("spawn the victim"));
    let pid = child.0.id();
    let (status, out) = collect(&mut child, "pass victim");
    assert!(
        status.success() && out.contains("pass-victim: PASS"),
        "pass victim: {status}\n{out}"
    );
    let stats = fs::read_to_string(format!("{}.{pid}", stats.display())).expect("stats file");
    assert!(
        stats.starts_with(&format!("nvstat 1 pid={pid} mode=passthrough ioctls=2 ")),
        "{stats}"
    );
    let version = format!("K ctl {:#x} 0x0 count=1 ", c::NV_ESC_CHECK_VERSION_STR);
    assert!(stats.contains(&version), "{stats}");
}

#[test]
fn device_calls_go_through_the_proxy_and_the_broker() {
    let lib = interposer_lib();

    let fx = stand_in_root();
    let (stats, log) = (fx.0.join("stats"), fx.0.join("log"));
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "victim_under_the_interposer", "--nocapture"])
        .env(VICTIM_ENV, &fx.0)
        .env("LD_PRELOAD", &lib)
        .env(
            "RVISOR_NV_BROKER",
            env!("CARGO_BIN_EXE_rvisor-warden-gpuio"),
        )
        .env("RVISOR_NV_DEV_ROOT", &fx.0)
        .env("RVISOR_NV_STATS", &stats)
        .env("RVISOR_NV_LOG", &log)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = Reaped(cmd.spawn().expect("spawn the victim"));
    let pid = child.0.id();
    let (status, out) = collect(&mut child, "victim");
    assert!(
        status.success() && out.contains("victim: PASS"),
        "victim: {status}\n{out}"
    );

    let stats = fs::read_to_string(format!("{}.{pid}", stats.display())).expect("stats file");
    let version = format!("K ctl {:#x} 0x0 count=3 ", c::NV_ESC_CHECK_VERSION_STR);
    assert!(
        stats.starts_with(&format!("nvstat 1 pid={pid} mode=interposed ioctls=8 ")),
        "{stats}"
    );
    assert!(stats.contains(&version), "{stats}");
    assert!(stats.contains("X mmap count=1 "), "{stats}");
    let log = fs::read_to_string(log).expect("log file");
    assert!(
        log.contains("refused ctl") && log.contains("refused uvm"),
        "{log}"
    );
}
