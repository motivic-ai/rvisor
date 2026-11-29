#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! End-to-end live Linux x86-64 `PtracePlatform` test running a real `#![no_main]`
//! musl-static x86-64 guest ELF binary through `load_static_elf64` +
//! `run_task_loop_with_services` attached to real `Vfs` + `FdTable` +
//! `Arc<NetSubsystem>` + mounted `/proc/net` + a bounded-timeout background NIC
//! pump bridging `NetSubsystem` (`10.0.0.1`) <-> an external peer `NetStack`
//! (`10.0.0.2:9090`) TCP echo server!
//!
//! Verifies end-to-end on real hardware:
//! 1. Real musl libc `socket`, `setsockopt(TCP_NODELAY)`, blocking `connect`
//!    (3-way handshake over virtual NIC frames + `WaitQueue` wakeup + `SO_ERROR`),
//!    `getsockname`, `getpeername`.
//! 2. `epoll_create1`, `epoll_ctl`, and `epoll_pwait` (12-byte packed x86-64
//!    `struct epoll_event`) observing `EPOLLIN` across 4× 64-byte TCP echo
//!    round trips verified byte-for-byte.
//! 3. Live `open("/proc/net/tcp")` + `read` confirming the established socket
//!    entry (`10.0.0.1` -> `10.0.0.2:9090`, state `01`).
//! 4. `socketpair(AF_UNIX, SOCK_STREAM)` byte-for-byte exchange.
//! 5. Clean `close`, stdout pass marker `"RVISOR_LIVE_SOCKET_GUEST_PASS\n"`,
//!    `TaskExit::GroupExited(0)`, and zero leaked `ExtentPool` frames.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::HashSet;
use std::fs;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::x86_64::{Regs as X86_64Regs, syscall as x86_sys};
use rvisor_kernel_core::{Platform, VcpuConfig, VcpuId, host, init_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    FdTable, FileKind, FileOpContext, FileOps, MemFs, MountFlags, OpenFlags, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_net::abi::{AF_INET, SandboxEpoch};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_PRIVATE_PREFIX, SandboxId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr, TcpConfig, TcpSocketId};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::VecTxSink;
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};
use rvisor_kernel_sys::{
    ElfLoadSpec, RunLoopHooks, RunLoopServices, SyscallArgs, TaskControl, TaskExit,
    load_static_elf64, run_task_loop_with_services,
};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

const GUEST_TIMEOUT: Duration = Duration::from_secs(15);
const COMPILE_TIMEOUT: Duration = Duration::from_secs(30);
const PEER_PORT: u16 = 9090;
const PASS_MARKER: &[u8] = b"RVISOR_LIVE_SOCKET_GUEST_PASS\n";

// ============================================================================
// Process-wide LinuxHost + PtracePlatform sharing one BackingRegistry
// ============================================================================

struct X86HostState {
    host: &'static LinuxHost,
    platform: Arc<PtracePlatform>,
}

fn host_state() -> &'static X86HostState {
    static STATE: OnceLock<X86HostState> = OnceLock::new();
    STATE.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        let platform = Arc::new(
            PtracePlatform::with_registry(registry).expect("PtracePlatform::with_registry"),
        );
        X86HostState { host, platform }
    })
}

fn next_vcpu_id() -> VcpuId {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    VcpuId(NEXT.fetch_add(1, Ordering::Relaxed))
}

struct ConsoleCaptureGuard {
    _lock: MutexGuard<'static, ()>,
}

impl Drop for ConsoleCaptureGuard {
    fn drop(&mut self) {
        host_state().host.set_console_sink(None);
    }
}

type ConsoleSinkFn = Arc<dyn Fn(&[u8]) + Send + Sync>;

fn install_console_sink(sink: ConsoleSinkFn) -> ConsoleCaptureGuard {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    host_state().host.set_console_sink(Some(sink));
    ConsoleCaptureGuard { _lock: guard }
}

/// Standard stdin/stdout/stderr `FileOps` installed at FD 0/1/2 so `socket()`
/// allocates FDs starting at 3 and `write(1, ...)` routes to `host().write_console`.
struct TestStdioFileOps;

impl FileOps for TestStdioFileOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        host().write_console(data);
        Ok(data.len())
    }
}

// ============================================================================
// RAII Guards for TempDir, Subprocess, NIC Pump Thread, and Guest Watchdog
// ============================================================================

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_with_timeout(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().expect("child present");
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.0 = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out after {timeout:?} waiting for rustc subprocess"
            );
            thread::sleep(Duration::from_millis(20));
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

#[derive(Copy, Clone, Debug, Default)]
struct PumpStats {
    guest_to_peer_frames: usize,
    peer_to_guest_frames: usize,
    echoed_bytes: usize,
}

struct NicPumpGuard {
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<PumpStats>>,
}

impl NicPumpGuard {
    fn spawn(
        guest_net: Arc<NetSubsystem>,
        peer_stack: Arc<NetStack>,
        peer_listener: TcpSocketId,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));

        let wake_cb = Arc::clone(&wake);
        guest_net.set_tx_waker(Some(Arc::new(move || {
            let (lock, cv) = &*wake_cb;
            let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
            *flag = true;
            cv.notify_one();
        })));

        let stop_bg = Arc::clone(&stop);
        let wake_bg = Arc::clone(&wake);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + GUEST_TIMEOUT;
            let mut stats = PumpStats::default();
            let mut g_tx = VecTxSink::new();
            let mut p_tx = VecTxSink::new();
            let mut peer_conns: Vec<TcpSocketId> = Vec::new();
            let mut echo_buf = [0u8; 4096];
            let mut last_timer_poll = Instant::now();

            while !stop_bg.load(Ordering::Acquire) && Instant::now() < deadline {
                let mut progressed = false;
                let now_us = guest_net.now_us();

                // 1. Drain guest outbound frames -> deliver to peer NetStack.
                g_tx.clear();
                let n_g = guest_net.drain_nic_tx(&mut g_tx);
                if n_g > 0 {
                    progressed = true;
                    stats.guest_to_peer_frames += n_g;
                    let batch: Vec<_> = g_tx
                        .frames
                        .iter()
                        .map(|f| (f.meta, f.bytes.as_slice()))
                        .collect();
                    let _ = peer_stack.process_rx_batch(&batch, now_us);
                }

                // 2. Accept incoming TCP connections on peer echo server.
                while let Ok((conn, _peer_addr)) = peer_stack.tcp_accept(peer_listener) {
                    progressed = true;
                    peer_conns.push(conn);
                }

                // 3. Echo any received payload on each accepted peer connection.
                let mut idx = 0;
                while idx < peer_conns.len() {
                    let conn = peer_conns[idx];
                    match peer_stack.tcp_recv(conn, &mut echo_buf, false, now_us) {
                        Ok((0, _)) => {
                            let _ = peer_stack.tcp_close(conn, now_us);
                            peer_conns.swap_remove(idx);
                            progressed = true;
                        }
                        Ok((n, _)) => {
                            let _ = peer_stack.tcp_send(conn, &echo_buf[..n], now_us);
                            stats.echoed_bytes += n;
                            progressed = true;
                        }
                        Err(Errno::EAGAIN) => {
                            idx += 1;
                        }
                        Err(_) => {
                            let _ = peer_stack.tcp_close(conn, now_us);
                            peer_conns.swap_remove(idx);
                            progressed = true;
                        }
                    }
                }

                // 4. Drain peer outbound frames -> deliver into guest NetSubsystem (wakes WaitQueues/epoll!).
                p_tx.clear();
                let (n_p, _) = peer_stack.drain_tx_batch(&mut p_tx, now_us);
                if n_p > 0 {
                    progressed = true;
                    stats.peer_to_guest_frames += n_p;
                    let batch: Vec<_> = p_tx
                        .frames
                        .iter()
                        .map(|f| (f.meta, f.bytes.as_slice()))
                        .collect();
                    guest_net.process_nic_rx(&batch);
                }

                // 5. Periodic TCP timer poll.
                if last_timer_poll.elapsed() >= Duration::from_millis(5) {
                    last_timer_poll = Instant::now();
                    guest_net.poll_timers();
                    let _ = peer_stack.poll_timers(now_us);
                }

                if !progressed {
                    let (lock, cv) = &*wake_bg;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !*guard && !stop_bg.load(Ordering::Acquire) {
                        let (mut g, _) = cv
                            .wait_timeout(guard, Duration::from_millis(2))
                            .unwrap_or_else(|e| e.into_inner());
                        *g = false;
                    } else {
                        let mut g = guard;
                        *g = false;
                    }
                }
            }

            for conn in peer_conns {
                let _ = peer_stack.tcp_close(conn, guest_net.now_us());
            }
            stats
        });

        Self {
            stop,
            wake,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> PumpStats {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &*self.wake;
            let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
            *flag = true;
            cv.notify_all();
        }
        self.handle
            .take()
            .expect("pump handle")
            .join()
            .expect("NIC pump thread panicked")
    }
}

impl Drop for NicPumpGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &*self.wake;
            let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
            *flag = true;
            cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct WatchdogGuard {
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<bool>>,
}

impl WatchdogGuard {
    fn spawn(control: TaskControl, quiescence: Arc<QuiescenceDomain>, timeout: Duration) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_bg = Arc::clone(&done);
        let handle = thread::spawn(move || {
            let ctrl_thread = quiescence.register();
            let deadline = Instant::now() + timeout;
            let (lock, cv) = &*done_bg;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    let _ = control.send_sigkill(&ctrl_thread);
                    return true;
                }
                let (g, _) = cv
                    .wait_timeout(finished, rem.min(Duration::from_millis(50)))
                    .unwrap_or_else(|e| e.into_inner());
                finished = g;
            }
            false
        });
        Self {
            done,
            handle: Some(handle),
        }
    }

    fn disarm(mut self) -> bool {
        {
            let (lock, cv) = &*self.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = true;
            cv.notify_all();
        }
        self.handle
            .take()
            .expect("watchdog handle")
            .join()
            .expect("watchdog thread panicked")
    }
}

impl Drop for WatchdogGuard {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = true;
            cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ============================================================================
// On-demand compilation of real musl-static x86-64 guest ELF binary
// ============================================================================

const GUEST_SRC: &str = r#"#![no_main]

use std::ffi::{c_int, c_void};

const AF_UNIX: c_int = 1;
const AF_INET: c_int = 2;
const SOCK_STREAM: c_int = 1;
const IPPROTO_TCP: c_int = 6;
const TCP_NODELAY: c_int = 1;
const O_RDONLY: c_int = 0;
const EPOLL_CLOEXEC: c_int = 0o2000000;
const EPOLL_CTL_ADD: c_int = 1;
const EPOLLIN: u32 = 0x0000_0001;
const EPOLL_COOKIE: u64 = 0x50C4_E701_CAFE_BEEF;
const PEER_PORT: u16 = 9090;

#[repr(C)]
struct SockAddrIn {
    sin_family: u16,
    sin_port: u16,
    sin_addr: [u8; 4],
    sin_zero: [u8; 8],
}

#[repr(C, packed)]
#[derive(Copy, Clone)]
struct EpollEvent {
    events: u32,
    data: u64,
}

unsafe extern "C" {
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    fn socketpair(domain: c_int, ty: c_int, protocol: c_int, sv: *mut c_int) -> c_int;
    fn setsockopt(
        fd: c_int,
        level: c_int,
        optname: c_int,
        optval: *const c_void,
        optlen: u32,
    ) -> c_int;
    fn connect(fd: c_int, addr: *const SockAddrIn, addrlen: u32) -> c_int;
    fn getsockname(fd: c_int, addr: *mut SockAddrIn, addrlen: *mut u32) -> c_int;
    fn getpeername(fd: c_int, addr: *mut SockAddrIn, addrlen: *mut u32) -> c_int;
    fn epoll_create1(flags: c_int) -> c_int;
    fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, event: *const EpollEvent) -> c_int;
    fn epoll_pwait(
        epfd: c_int,
        events: *mut EpollEvent,
        maxevents: c_int,
        timeout: c_int,
        sigmask: *const c_void,
    ) -> c_int;
    fn open(pathname: *const i8, flags: c_int, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

fn write_all(fd: c_int, data: &[u8]) -> bool {
    let mut off = 0usize;
    while off < data.len() {
        let n = unsafe { write(fd, data[off..].as_ptr().cast::<c_void>(), data.len() - off) };
        if n <= 0 {
            return false;
        }
        off += n as usize;
    }
    true
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: c_int, _argv: *const *const u8) -> c_int {
    // 1. Create TCP socket and set TCP_NODELAY.
    let fd = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if fd < 3 {
        return 10;
    }
    let nodelay: c_int = 1;
    if unsafe {
        setsockopt(
            fd,
            IPPROTO_TCP,
            TCP_NODELAY,
            (&nodelay as *const c_int).cast::<c_void>(),
            4,
        )
    } != 0
    {
        return 11;
    }

    // 2. Blocking TCP connect to external peer 10.0.0.2:9090 (full 3-way handshake over NIC).
    let peer = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: PEER_PORT.to_be(),
        sin_addr: [10, 0, 0, 2],
        sin_zero: [0; 8],
    };
    if unsafe { connect(fd, &peer, 16) } != 0 {
        return 12;
    }

    // 3. Verify getsockname() == 10.0.0.1:<ephemeral> and getpeername() == 10.0.0.2:9090.
    let mut local = SockAddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: [0; 4],
        sin_zero: [0; 8],
    };
    let mut local_len: u32 = 16;
    if unsafe { getsockname(fd, &mut local, &mut local_len) } != 0 {
        return 13;
    }
    if local_len != 16 || local.sin_family != AF_INET as u16 || local.sin_addr != [10, 0, 0, 1] || local.sin_port == 0 {
        return 14;
    }

    let mut remote = SockAddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: [0; 4],
        sin_zero: [0; 8],
    };
    let mut remote_len: u32 = 16;
    if unsafe { getpeername(fd, &mut remote, &mut remote_len) } != 0 {
        return 15;
    }
    if remote_len != 16
        || remote.sin_family != AF_INET as u16
        || remote.sin_addr != [10, 0, 0, 2]
        || u16::from_be(remote.sin_port) != PEER_PORT
    {
        return 16;
    }

    // 4. Register TCP socket with epoll_create1 / epoll_ctl.
    let epfd = unsafe { epoll_create1(EPOLL_CLOEXEC) };
    if epfd < 0 {
        return 20;
    }
    let add_ev = EpollEvent {
        events: EPOLLIN,
        data: EPOLL_COOKIE,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, fd, &add_ev) } != 0 {
        return 21;
    }

    // 5. Perform 4x 64-byte TCP echo round trips driven by epoll_pwait + write + read.
    for round in 0u8..4 {
        let mut tx = [0u8; 64];
        for (i, slot) in tx.iter_mut().enumerate() {
            *slot = 0x21 + ((round.wrapping_mul(19).wrapping_add(i as u8)) % 90);
        }
        if !write_all(fd, &tx) {
            return 30;
        }

        let mut rx = [0u8; 64];
        let mut got = 0usize;
        while got < rx.len() {
            let mut ready = EpollEvent { events: 0, data: 0 };
            let n_ev = unsafe { epoll_pwait(epfd, &mut ready, 1, 5000, std::ptr::null()) };
            if n_ev != 1 {
                return 31;
            }
            let ev_bits = ready.events;
            let ev_data = ready.data;
            if (ev_bits & EPOLLIN) == 0 || ev_data != EPOLL_COOKIE {
                return 32;
            }
            let n = unsafe { read(fd, rx[got..].as_mut_ptr().cast::<c_void>(), rx.len() - got) };
            if n <= 0 {
                return 33;
            }
            got += n as usize;
        }
        if rx != tx {
            return 34;
        }
    }

    // 6. Open and read live /proc/net/tcp while TCP connection is ESTABLISHED.
    let proc_fd = unsafe { open(b"/proc/net/tcp\0".as_ptr().cast::<i8>(), O_RDONLY, 0u32) };
    if proc_fd < 0 {
        return 40;
    }
    let mut proc_buf = [0u8; 4096];
    let mut proc_len = 0usize;
    loop {
        if proc_len >= proc_buf.len() {
            break;
        }
        let n = unsafe {
            read(
                proc_fd,
                proc_buf[proc_len..].as_mut_ptr().cast::<c_void>(),
                proc_buf.len() - proc_len,
            )
        };
        if n < 0 {
            return 41;
        }
        if n == 0 {
            break;
        }
        proc_len += n as usize;
    }
    if unsafe { close(proc_fd) } != 0 {
        return 42;
    }
    let proc_slice = &proc_buf[..proc_len];
    if !contains_subslice(proc_slice, b"sl  local_address") {
        return 43;
    }
    // 10.0.0.1 in little-endian hex = 0100000A; 10.0.0.2:9090 (0x2382) = 0200000A:2382; state 01 = ESTABLISHED.
    if !contains_subslice(proc_slice, b"0100000A:") {
        return 44;
    }
    if !contains_subslice(proc_slice, b"0200000A:2382") {
        return 45;
    }
    if !contains_subslice(proc_slice, b" 01 ") {
        return 46;
    }

    // 7. Exercise AF_UNIX socketpair(SOCK_STREAM) end-to-end.
    let mut sv = [-1 as c_int; 2];
    if unsafe { socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        return 50;
    }
    let ux_msg = b"af-unix-live-ok!";
    if !write_all(sv[0], ux_msg) {
        return 51;
    }
    let mut ux_rx = [0u8; 16];
    let ux_n = unsafe { read(sv[1], ux_rx.as_mut_ptr().cast::<c_void>(), ux_rx.len()) };
    if ux_n != ux_msg.len() as isize || &ux_rx != ux_msg {
        return 52;
    }
    if unsafe { close(sv[0]) } != 0 || unsafe { close(sv[1]) } != 0 {
        return 53;
    }

    // 8. Close epoll and TCP sockets cleanly and emit pass marker on stdout.
    if unsafe { close(epfd) } != 0 || unsafe { close(fd) } != 0 {
        return 60;
    }
    if !write_all(1, b"RVISOR_LIVE_SOCKET_GUEST_PASS\n") {
        return 61;
    }
    0
}
"#;

fn compile_musl_socket_guest() -> Vec<u8> {
    let tmp = TempDirGuard::new("rvisor-live-socket-guest");
    let src_path = tmp.0.join("socket_guest.rs");
    let bin_path = tmp.0.join("socket_guest");
    fs::write(&src_path, GUEST_SRC).expect("write guest source");

    let stderr_path = tmp.0.join("rustc.stderr");
    let stderr_file = fs::File::create(&stderr_path).expect("create rustc stderr log");
    let child = Command::new("rustc")
        .args([
            "--edition=2024",
            "--target",
            "x86_64-unknown-linux-musl",
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&bin_path)
        .arg(&src_path)
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn rustc for x86_64-unknown-linux-musl guest");

    let mut guard = ChildGuard(Some(child));
    let status = guard.wait_with_timeout(COMPILE_TIMEOUT);
    if !status.success() {
        let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
        panic!("rustc failed to build musl-static x86_64 socket guest ({status}):\n{stderr}");
    }
    fs::read(&bin_path).expect("read compiled socket guest ELF")
}

// ============================================================================
// Live End-to-End Test on real LinuxHost + PtracePlatform
// ============================================================================

#[test]
fn live_x86_64_ptrace_musl_guest_tcp_roundtrip_epoll_unix_and_proc_net() {
    let platform = Arc::clone(&host_state().platform);
    let guest_elf = compile_musl_socket_guest();

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::new());
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
    let mm = MmManager::new(
        tasks.table_set(),
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .expect("MmManager::new");

    let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("Vfs::with_tasks");
    let mut thread = quiescence.register();
    let root_mem = MemFs::new(
        Arc::clone(&quiescence),
        &thread,
        Arc::clone(vfs.mem_store()),
    )
    .unwrap();
    vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    let fds = FdTable::with_default_limit();

    // Install FD 0/1/2 stdio backed by `host().write_console` so guest `socket()` starts at FD 3.
    let stdio_kind = FileKind(FileKind::CUSTOM_BASE);
    vfs.register_file_ops(stdio_kind, Arc::new(TestStdioFileOps));
    for expected_fd in 0..3u32 {
        let fd = vfs
            .create_anon_fd(&thread, &fds, stdio_kind, OpenFlags::RDWR, 0, 0)
            .expect("install stdio fd");
        assert_eq!(fd, expected_fd);
    }

    // Guest NetSubsystem at 10.0.0.1 registered with VFS and `/proc/net` mounted.
    let guest_id = SandboxNetworkIdentity::new(
        SandboxId::new(1, 1),
        DEFAULT_PRIVATE_PREFIX,
        DEFAULT_CONTROL_PREFIX,
        Ipv4Addr::new(10, 0, 0, 1),
        SandboxEpoch(1),
    );
    let guest_stack = Arc::new(NetStack::new(guest_id, 4, TcpConfig::default()));
    let guest_net = NetSubsystem::new(guest_stack);
    guest_net.register_with_vfs(&vfs);
    let (_proc_net, _proc_sys_net) = guest_net
        .mount_proc_net(&vfs, &thread, fs_ctx)
        .expect("mount /proc/net");

    // External peer NetStack at 10.0.0.2 running a live TCP echo server on port 9090.
    let peer_id = SandboxNetworkIdentity::new(
        SandboxId::new(1, 2),
        DEFAULT_PRIVATE_PREFIX,
        DEFAULT_CONTROL_PREFIX,
        Ipv4Addr::new(10, 0, 0, 2),
        SandboxEpoch(1),
    );
    let peer_stack = Arc::new(NetStack::new(peer_id, 4, TcpConfig::default()));
    let peer_listener = peer_stack.tcp_socket(AF_INET).expect("peer tcp_socket");
    peer_stack
        .tcp_bind(
            peer_listener,
            SocketAddr::new(IpAddrBytes::v4(10, 0, 0, 2), PEER_PORT),
        )
        .expect("peer tcp_bind");
    peer_stack
        .tcp_listen(peer_listener, 16)
        .expect("peer tcp_listen");

    // Load the real musl-static x86-64 guest ELF into the sandbox address space.
    let as_handle = mm
        .create_address_space(&thread)
        .expect("create_address_space");
    let SpawnedTask {
        thread_group,
        mut owner,
        ..
    } = tasks
        .spawn_init_process(
            &thread,
            TaskHandleSet {
                address_space: as_handle,
                ..TaskHandleSet::default()
            },
        )
        .expect("spawn_init_process");

    let loaded = load_static_elf64(
        &mm,
        &thread,
        as_handle,
        &guest_elf,
        &ElfLoadSpec::new(&[b"/bin/socket_guest"], &[]),
    )
    .expect("load_static_elf64 socket_guest");
    assert_eq!(loaded.arch, ArchKind::X86_64);
    loaded.install_into_task(&tasks, &mut owner);

    let pspace = mm.platform_space(as_handle).expect("platform_space");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let console_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink_buf = Arc::clone(&console_buf);
    let _console_guard = install_console_sink(Arc::new(move |bytes| {
        sink_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(bytes);
    }));

    let control = TaskControl::new(
        Arc::clone(&platform) as Arc<dyn Platform>,
        Arc::clone(&tasks),
        thread_group,
        vcpu,
    );

    let pump_guard = NicPumpGuard::spawn(
        Arc::clone(&guest_net),
        Arc::clone(&peer_stack),
        peer_listener,
    );
    let watchdog = WatchdogGuard::spawn(control.clone(), Arc::clone(&quiescence), GUEST_TIMEOUT);

    #[derive(Default)]
    struct SyscallAuditHooks {
        seen: HashSet<u64>,
    }

    impl RunLoopHooks for SyscallAuditHooks {
        fn on_x86_64_syscall_enter(
            &mut self,
            nr: u64,
            _args: &SyscallArgs,
            _regs: &X86_64Regs,
            _bypass_seccomp: bool,
        ) {
            self.seen.insert(nr);
        }
    }

    let mut hooks = SyscallAuditHooks::default();
    let services = RunLoopServices {
        vfs: Some(&vfs),
        fd_table: Some(&fds),
        fs_ctx: Some(fs_ctx),
        net: Some(&guest_net),
        kernel: None,
    };

    let outcome = run_task_loop_with_services(
        platform.as_ref(),
        &mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut thread,
        &mut hooks,
        services,
    )
    .expect("run_task_loop_with_services on real x86_64 PtracePlatform");
    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);

    let watchdog_fired = watchdog.disarm();
    let pump_stats = pump_guard.finish();
    guest_net.set_tx_waker(None);

    assert!(
        !watchdog_fired,
        "guest timed out and was killed by watchdog"
    );
    assert_eq!(
        outcome.exit,
        TaskExit::GroupExited(0),
        "live musl socket guest must exit 0 (nonzero exit pinpoints failing step), seen syscalls={:?}",
        hooks.seen
    );

    let captured = console_buf.lock().unwrap().clone();
    assert!(
        captured
            .windows(PASS_MARKER.len())
            .any(|w| w == PASS_MARKER),
        "expected stdout pass marker, got: {:?}",
        String::from_utf8_lossy(&captured)
    );

    assert!(
        pump_stats.guest_to_peer_frames >= 5,
        "expected live guest->peer TCP frames (SYN + ACK + data + FIN), got {pump_stats:?}"
    );
    assert!(
        pump_stats.peer_to_guest_frames >= 5,
        "expected live peer->guest TCP frames (SYN|ACK + echoed data), got {pump_stats:?}"
    );
    assert_eq!(
        pump_stats.echoed_bytes,
        4 * 64,
        "expected peer TCP echo server to echo all 4x 64-byte payloads"
    );

    for required_nr in [
        x86_sys::SYS_SOCKET,
        x86_sys::SYS_SETSOCKOPT,
        x86_sys::SYS_CONNECT,
        x86_sys::SYS_GETSOCKNAME,
        x86_sys::SYS_GETPEERNAME,
        x86_sys::SYS_EPOLL_CREATE1,
        x86_sys::SYS_EPOLL_CTL,
        x86_sys::SYS_EPOLL_PWAIT,
        x86_sys::SYS_WRITE,
        x86_sys::SYS_READ,
        x86_sys::SYS_SOCKETPAIR,
        x86_sys::SYS_CLOSE,
        x86_sys::SYS_EXIT_GROUP,
    ] {
        assert!(
            hooks.seen.contains(&required_nr),
            "expected guest to execute x86_64 syscall {required_nr}, seen={:?}",
            hooks.seen
        );
    }
    assert!(
        hooks.seen.contains(&x86_sys::SYS_OPEN) || hooks.seen.contains(&x86_sys::SYS_OPENAT),
        "expected guest to open /proc/net/tcp via open or openat, seen={:?}",
        hooks.seen
    );

    // Clean teardown and zero ExtentPool frame leak verification.
    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, fs_ctx);
    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle)
        .expect("destroy_address_space");
    drop(mm);
    assert_eq!(pool.live_frames(), 0, "no ExtentPool frames leaked");
}
