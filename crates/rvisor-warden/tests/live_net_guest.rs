#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Live networked guests under the real `rvisor-warden --run` binary: a static musl
//! x86-64 guest doing TCP over in-sandbox loopback, and over `eth0` through a
//! `rvisor-worker-switch` `Switch` to an echo server on the host side of the switch.

use std::collections::VecDeque;
use std::fs;
use std::net::Ipv6Addr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::AF_INET6;
use rvisor_kernel_net::addr::{JobId as NetJobId, SandboxNetworkIdentity};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpSocketId};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{CapturedFrame, NicFrameMeta as NetMeta, VecTxSink};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::NicFrameMeta as RingMeta;
use rvisor_worker_switch::{
    AliasDirectory, EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory,
    LocationLookup, ManualClock, MockUpstreamResolver, MonotonicClock, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, ShmNicError, Switch, SwitchConfig, UdpTunnelTransport,
    UpstreamResolver, WardenNicDriver, WardenNicPumpConfig, WardenShmNicPump,
};

const GUEST_TIMEOUT: Duration = Duration::from_secs(30);
const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);
const PEER_PORT: u16 = 9090;
const ROUNDS: usize = 4;
const MSG_LEN: usize = 64;
const PASS: &str = "RVISOR_WARDEN_NET_PASS";
const PLATFORMS: [&str; 2] = ["systrap", "ptrace"];

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_output(&mut self, timeout: Duration) -> Output {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().expect("child");
        while child.try_wait().expect("try_wait").is_none() {
            assert!(
                Instant::now() < deadline,
                "child timed out after {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        self.0
            .take()
            .expect("child")
            .wait_with_output()
            .expect("wait")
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

const GUEST_SRC: &str = r#"#![no_main]

use std::ffi::{CStr, c_int, c_void};

const AF_INET: c_int = 2;
const AF_INET6: c_int = 10;
const SOCK_STREAM: c_int = 1;
const SOCK_DGRAM: c_int = 2;
const ENETUNREACH: c_int = 101;
const SOCK_NONBLOCK: c_int = 0o4000;
const SOL_SOCKET: c_int = 1;
const SO_ERROR: c_int = 4;
const EAGAIN: c_int = 11;
const EINPROGRESS: c_int = 115;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const ROUNDS: usize = 4;
const MSG_LEN: usize = 64;

#[repr(C)]
struct SockAddrIn {
    family: u16,
    port: u16,
    addr: [u8; 4],
    zero: [u8; 8],
}

#[repr(C)]
struct SockAddrIn6 {
    family: u16,
    port: u16,
    flowinfo: u32,
    addr: [u8; 16],
    scope_id: u32,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn __errno_location() -> *mut c_int;
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    fn bind(fd: c_int, addr: *const c_void, len: u32) -> c_int;
    fn listen(fd: c_int, backlog: c_int) -> c_int;
    fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int;
    fn sendto(fd: c_int, buf: *const c_void, n: usize, flags: c_int, addr: *const c_void, len: u32) -> isize;
    fn accept4(fd: c_int, addr: *mut c_void, len: *mut u32, flags: c_int) -> c_int;
    fn getsockname(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int;
    fn getsockopt(fd: c_int, level: c_int, name: c_int, val: *mut c_void, len: *mut u32) -> c_int;
    fn poll(fds: *mut PollFd, n: u64, timeout: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn open(path: *const i8, flags: c_int, ...) -> c_int;
    fn nanosleep(req: *const [i64; 2], rem: *mut [i64; 2]) -> c_int;
}

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

fn wait_for(fd: c_int, events: i16) -> bool {
    let mut p = PollFd { fd, events, revents: 0 };
    unsafe { poll(&mut p, 1, 5000) == 1 && (p.revents & events) != 0 }
}

fn write_all(fd: c_int, data: &[u8]) -> bool {
    let mut off = 0;
    while off < data.len() {
        let n = unsafe { write(fd, data[off..].as_ptr().cast(), data.len() - off) };
        if n > 0 {
            off += n as usize;
        } else if !(n < 0 && errno() == EAGAIN && wait_for(fd, POLLOUT)) {
            return false;
        }
    }
    true
}

fn read_exact(fd: c_int, buf: &mut [u8]) -> bool {
    let mut off = 0;
    while off < buf.len() {
        let n = unsafe { read(fd, buf[off..].as_mut_ptr().cast(), buf.len() - off) };
        if n > 0 {
            off += n as usize;
        } else if !(n < 0 && errno() == EAGAIN && wait_for(fd, POLLIN)) {
            return false;
        }
    }
    true
}

fn pattern(round: usize) -> [u8; MSG_LEN] {
    let mut m = [0u8; MSG_LEN];
    for (i, b) in m.iter_mut().enumerate() {
        *b = b'!' + ((round * 31 + i) % 90) as u8;
    }
    m
}

fn loopback() -> c_int {
    let mut addr = SockAddrIn { family: AF_INET as u16, port: 0, addr: [127, 0, 0, 1], zero: [0; 8] };
    let l = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if l < 3 {
        return 10;
    }
    let p = (&raw mut addr).cast::<c_void>();
    let mut len = 16u32;
    if unsafe { bind(l, p, 16) } != 0 || unsafe { listen(l, 4) } != 0 {
        return 11;
    }
    if unsafe { getsockname(l, p, &mut len) } != 0 || addr.port == 0 {
        return 12;
    }
    let c = unsafe { socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0) };
    if c < 0 {
        return 13;
    }
    if unsafe { connect(c, p, 16) } != 0 && errno() != EINPROGRESS {
        return 14;
    }
    let s = unsafe { accept4(l, std::ptr::null_mut(), std::ptr::null_mut(), 0) };
    if s < 0 {
        return 15;
    }
    if !wait_for(c, POLLOUT) {
        return 16;
    }
    let mut err: c_int = -1;
    let mut elen = 4u32;
    if unsafe { getsockopt(c, SOL_SOCKET, SO_ERROR, (&raw mut err).cast(), &mut elen) } != 0 || err != 0 {
        return 17;
    }
    for round in 0..ROUNDS {
        let tx = pattern(round);
        let mut mid = [0u8; MSG_LEN];
        let mut rx = [0u8; MSG_LEN];
        if !write_all(c, &tx) || !read_exact(s, &mut mid) || !write_all(s, &mid) {
            return 20;
        }
        if !read_exact(c, &mut rx) || rx != tx {
            return 21;
        }
    }
    let proc_fd = unsafe { open(c"/proc/net/tcp".as_ptr(), 0) };
    let mut table = [0u8; 4096];
    let n = unsafe { read(proc_fd, table.as_mut_ptr().cast(), table.len()) };
    if proc_fd < 0 || n <= 0 || !table[..n as usize].windows(13).any(|w| w == b"local_address") {
        return 22;
    }
    unsafe {
        close(proc_fd);
        close(c);
        close(s);
        close(l);
    }
    0
}

fn eth0(peer: &str, port: &str, local: &str) -> c_int {
    let (Ok(peer), Ok(port), Ok(local)) = (
        peer.parse::<std::net::Ipv6Addr>(),
        port.parse::<u16>(),
        local.parse::<std::net::Ipv6Addr>(),
    ) else {
        return 30;
    };
    let fd = unsafe { socket(AF_INET6, SOCK_STREAM, 0) };
    if fd < 3 {
        return 31;
    }
    let mut addr = SockAddrIn6 { family: AF_INET6 as u16, port: port.to_be(), flowinfo: 0, addr: peer.octets(), scope_id: 0 };
    let p = (&raw mut addr).cast::<c_void>();
    if unsafe { connect(fd, p, 28) } != 0 {
        return 32;
    }
    let mut len = 28u32;
    if unsafe { getsockname(fd, p, &mut len) } != 0 || addr.addr != local.octets() {
        return 33;
    }
    for round in 0..ROUNDS {
        let tx = pattern(round);
        let mut rx = [0u8; MSG_LEN];
        if !write_all(fd, &tx) || !read_exact(fd, &mut rx) || rx != tx {
            return 34;
        }
    }
    unsafe { close(fd) };
    0
}

/// With no NIC, an off-box TCP connect and UDP send fail at once with `ENETUNREACH`.
fn unreachable() -> c_int {
    let addr = SockAddrIn { family: AF_INET as u16, port: 80u16.to_be(), addr: [10, 1, 2, 3], zero: [0; 8] };
    let p = (&raw const addr).cast::<c_void>();
    let t = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if t < 3 || unsafe { connect(t, p, 16) } == 0 || errno() != ENETUNREACH {
        return 60;
    }
    let u = unsafe { socket(AF_INET, SOCK_DGRAM, 0) };
    if u < 3 || unsafe { sendto(u, b"x".as_ptr().cast(), 1, 0, p, 16) } >= 0 || errno() != ENETUNREACH {
        return 61;
    }
    0
}

/// Keep an fd a snapshot cannot capture open, print `ready`, then idle for up to 10 s.
fn hold(what: &str) -> c_int {
    match what {
        "socket" => {
            if unsafe { socket(AF_INET, SOCK_STREAM, 0) } < 3 {
                return 40;
            }
        }
        "file" => {
            let fd = unsafe { open(c"/kept".as_ptr(), 0o102, 0o644) };
            if fd < 3 || !write_all(fd, b"x") {
                return 41;
            }
        }
        _ => return 2,
    }
    if !write_all(1, b"ready\n") {
        return 42;
    }
    for _ in 0..1000 {
        unsafe { nanosleep(&[0, 10_000_000], std::ptr::null_mut()) };
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const i8) -> c_int {
    let args: Vec<&str> = (0..argc as usize)
        .map(|i| unsafe { CStr::from_ptr(*argv.add(i)) }.to_str().unwrap_or(""))
        .collect();
    let code = match args.get(1..) {
        Some(["loopback"]) => loopback(),
        Some(["unreachable"]) => unreachable(),
        Some(["eth0", peer, port, local]) => eth0(peer, port, local),
        Some(["hold", what]) => hold(what),
        Some(["idle", ms]) => {
            if !write_all(1, b"ready\n") {
                return 3;
            }
            let ms: i64 = ms.parse().unwrap_or(0);
            unsafe { nanosleep(&[ms / 1000, (ms % 1000) * 1_000_000], std::ptr::null_mut()) };
            0
        }
        _ => 2,
    };
    if code == 0 && !write_all(1, b"RVISOR_WARDEN_NET_PASS\n") {
        return 3;
    }
    code
}
"#;

fn guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let tmp = TempDir::new("rvisor-warden-net-guest-build");
        let src = tmp.0.join("guest.rs");
        let bin = tmp.0.join("guest");
        fs::write(&src, GUEST_SRC).expect("write guest source");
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
            .arg(&bin)
            .arg(&src)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rustc");
        let out = ChildGuard(Some(child)).wait_output(COMPILE_TIMEOUT);
        assert!(
            out.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::read(&bin).expect("read guest ELF")
    })
}

fn write_guest(dir: &Path) -> PathBuf {
    let path = dir.join("net-guest");
    fs::write(&path, guest_elf()).expect("write guest ELF");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod guest");
    path
}

fn spawn_warden(
    platform: &str,
    elf: &Path,
    warden_args: &[String],
    guest_args: &[String],
) -> ChildGuard {
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
        .env("RVISOR_PLATFORM", platform)
        .arg("--run")
        .arg(elf)
        .args(warden_args)
        .arg("--")
        .args(guest_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-warden");
    ChildGuard(Some(child))
}

fn assert_pass(platform: &str, out: &Output) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.code() == Some(0) && stdout.contains(PASS),
        "[{platform}] guest failed: status={:?} stdout={stdout:?} stderr={:?}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn warden_runs_guest_tcp_over_in_sandbox_loopback() {
    let tmp = TempDir::new("rvisor-warden-net-lo");
    let elf = write_guest(&tmp.0);
    for platform in PLATFORMS {
        let mut warden = spawn_warden(platform, &elf, &[], &["loopback".into()]);
        assert_pass(platform, &warden.wait_output(GUEST_TIMEOUT));
    }
}

#[test]
fn warden_without_a_nic_refuses_off_box_destinations() {
    let tmp = TempDir::new("rvisor-warden-net-unreach");
    let elf = write_guest(&tmp.0);
    for platform in PLATFORMS {
        let mut warden = spawn_warden(platform, &elf, &[], &["unreachable".into()]);
        assert_pass(platform, &warden.wait_output(GUEST_TIMEOUT));
    }
}

/// Start a warden on an idle guest and wait for its `ready` line: (child, time to ready).
fn start_idle(warden: &Path, elf: &Path, ms: u32) -> (ChildGuard, Duration) {
    let start = Instant::now();
    let mut child = Command::new(warden)
        .env("RVISOR_PLATFORM", "systrap")
        .arg("--run")
        .arg(elf)
        .arg("--")
        .args(["idle", &ms.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn warden");
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let guard = ChildGuard(Some(child));
    let mut line = String::new();
    std::io::BufRead::read_line(&mut out, &mut line).expect("read ready");
    assert_eq!(line, "ready\n", "guest did not start");
    (guard, start.elapsed())
}

/// Voluntary context switches of the process's `warden-net-timers` thread, if it has one.
fn timer_thread_switches(pid: u32) -> Option<u64> {
    for task in fs::read_dir(format!("/proc/{pid}/task")).ok()? {
        let dir = task.ok()?.path();
        let comm = fs::read_to_string(dir.join("comm")).unwrap_or_default();
        if comm.trim_end() == "warden-net-time" {
            let status = fs::read_to_string(dir.join("status")).ok()?;
            let line = status
                .lines()
                .find(|l| l.starts_with("voluntary_ctxt_switches:"))?;
            return line.split_whitespace().nth(1)?.parse().ok();
        }
    }
    None
}

#[test]
fn an_idle_sandbox_has_no_network_timer_wakeups() {
    let tmp = TempDir::new("rvisor-warden-net-idle");
    let elf = write_guest(&tmp.0);
    let (mut warden, _) = start_idle(Path::new(env!("CARGO_BIN_EXE_rvisor-warden")), &elf, 3000);
    let pid = warden.0.as_ref().unwrap().id();
    thread::sleep(Duration::from_millis(200));
    let before = timer_thread_switches(pid).expect("warden-net-timers thread");
    thread::sleep(Duration::from_secs(1));
    let after = timer_thread_switches(pid).expect("warden-net-timers thread");
    assert!(
        after - before <= 1,
        "idle guest: the timer thread woke {} times in 1 s",
        after - before
    );
    let _ = warden.wait_output(GUEST_TIMEOUT);
}

/// Host-side TCP echo server: a `NetStack` attached to the switch as a second sandbox.
struct EchoPeer {
    start: Instant,
    stack: NetStack,
    listener: TcpSocketId,
    conns: Mutex<Vec<TcpSocketId>>,
    pending: Mutex<VecDeque<CapturedFrame>>,
    echoed: AtomicU64,
}

impl EchoPeer {
    fn now_us(&self) -> u64 {
        1_000_000 + self.start.elapsed().as_micros() as u64
    }
}

impl WardenNicDriver for EchoPeer {
    fn process_rx_batch(&self, frames: &[(RingMeta, &[u8])]) {
        let now = self.now_us();
        let batch: Vec<(NetMeta, &[u8])> = frames
            .iter()
            .map(|&(m, b)| (NetMeta::new(m.flags, m.gso_mss, m.payload_len), b))
            .collect();
        let _ = self.stack.process_rx_batch(&batch, now);
        let mut conns = self.conns.lock().unwrap();
        while let Ok((conn, _)) = self.stack.tcp_accept(self.listener) {
            conns.push(conn);
        }
        let mut buf = [0u8; 4096];
        conns.retain(|&conn| {
            loop {
                match self.stack.tcp_recv(conn, &mut buf, false, now) {
                    Ok((0, _)) => {
                        let _ = self.stack.tcp_close(conn, now);
                        return false;
                    }
                    Ok((n, _)) => {
                        let _ = self.stack.tcp_send(conn, &buf[..n], now);
                        self.echoed.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    Err(Errno::EAGAIN) => return true,
                    Err(_) => return false,
                }
            }
        });
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, self.now_us());
        let mut pending = self.pending.lock().unwrap();
        pending.extend(sink.frames);
        let mut sent = 0;
        while let Some(f) = pending.pop_front() {
            let meta = RingMeta::new(f.meta.flags, f.meta.gso_mss, f.meta.payload_len);
            if emit(meta, &f.bytes).is_err() {
                pending.push_front(f);
                break;
            }
            sent += 1;
        }
        sent
    }

    fn poll_timers(&self) {
        let _ = self.stack.poll_timers(self.now_us());
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

struct SwitchPump {
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SwitchPump {
    fn spawn(sw: Arc<Switch>) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !bg.load(Ordering::Acquire) {
                if sw.poll_once() == 0 {
                    thread::sleep(Duration::from_micros(50));
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SwitchPump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn new_switch() -> Arc<Switch> {
    Arc::new(
        Switch::new(
            SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]),
            Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind")),
            Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            Arc::new(MockUpstreamResolver::new()) as Arc<dyn UpstreamResolver>,
            Arc::new(ManualClock::new(10_000)) as Arc<dyn MonotonicClock>,
            None,
        )
        .expect("Switch::new"),
    )
}

fn register(sw: &Switch, job_id: JobId, nic: Arc<SharedMemNicPort>) -> Ipv6Addr {
    sw.register_sandbox(SandboxRegistration {
        job_id,
        tenant_id: 1,
        network_id: 1,
        epoch: PlacementEpoch(1),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::deny_all(),
        rate_limits: RateLimits::UNLIMITED,
        nic: nic as Arc<dyn NicPort>,
        imported_state: None,
    })
    .expect("register sandbox")
}

fn accept_with_timeout(
    listener: &UnixListener,
    warden: &mut ChildGuard,
    timeout: Duration,
) -> std::os::unix::net::UnixStream {
    listener.set_nonblocking(true).expect("nonblocking");
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).expect("blocking");
                return stream;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let child = warden.0.as_mut().expect("warden");
                if child.try_wait().expect("try_wait").is_some() {
                    let out = warden.wait_output(Duration::ZERO);
                    panic!(
                        "warden exited before connecting to --nic-socket: {:?} stderr={:?}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
                assert!(
                    Instant::now() < deadline,
                    "warden never connected to --nic-socket"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept --nic-socket: {e}"),
        }
    }
}

fn run_eth0_echo(platform: &str, seq: u64) {
    let tmp = TempDir::new("rvisor-warden-net-eth0");
    let elf = write_guest(&tmp.0);
    let switch = new_switch();
    let guest_job = JobId::new(1, seq);
    let peer_job = JobId::new(1, seq + 1);

    let (peer_port, peer_nic) = SharedMemNicPort::pair().expect("peer NIC pair");
    let peer_ip = register(&switch, peer_job, Arc::new(peer_port));
    let stack = NetStack::new_default(NetJobId::new(peer_job.shard, peer_job.sequence));
    let listener = stack.tcp_socket(AF_INET6).expect("peer socket");
    stack
        .tcp_bind(
            listener,
            NetSocketAddr::new(IpAddrBytes::from_v6(peer_ip), PEER_PORT),
        )
        .expect("peer bind");
    stack.tcp_listen(listener, 4).expect("peer listen");
    let peer = Arc::new(EchoPeer {
        start: Instant::now(),
        stack,
        listener,
        conns: Mutex::new(Vec::new()),
        pending: Mutex::new(VecDeque::new()),
        echoed: AtomicU64::new(0),
    });
    let mut peer_pump = WardenShmNicPump::spawn(
        peer_nic,
        Arc::clone(&peer) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .expect("peer pump");
    let _switch_pump = SwitchPump::spawn(Arc::clone(&switch));

    let sock_path = tmp.0.join("nic.sock");
    let nic_listener = UnixListener::bind(&sock_path).expect("bind nic socket");
    let guest_ip =
        SandboxNetworkIdentity::new_default(NetJobId::new(guest_job.shard, guest_job.sequence))
            .ipv6_addr;
    let mut warden = spawn_warden(
        platform,
        &elf,
        &[
            format!("--job-id={}", guest_job),
            format!("--nic-socket={}", sock_path.display()),
        ],
        &[
            "eth0".into(),
            peer_ip.to_string(),
            PEER_PORT.to_string(),
            guest_ip.to_string(),
        ],
    );
    let stream = accept_with_timeout(&nic_listener, &mut warden, GUEST_TIMEOUT);
    let guest_port = Arc::new(SharedMemNicPort::send_to_peer_default(&stream).expect("send NIC"));
    assert_eq!(
        register(&switch, guest_job, Arc::clone(&guest_port)),
        guest_ip
    );

    let out = warden.wait_output(GUEST_TIMEOUT);
    assert_pass(platform, &out);
    assert!(
        guest_port.is_closed(),
        "[{platform}] warden exited without closing its NIC rings (pump not shut down)"
    );
    drop(stream);

    peer_pump.shutdown();
    assert_eq!(
        peer.echoed.load(Ordering::Relaxed),
        (ROUNDS * MSG_LEN) as u64,
        "[{platform}] echo server did not see every byte"
    );
    let stats = switch.stats();
    assert!(
        stats.local_forwarded_frames > 0,
        "[{platform}] expected switch-local forwarding, got {stats:?}"
    );
}

#[test]
fn warden_runs_guest_tcp_over_eth0_through_switch() {
    for (i, platform) in PLATFORMS.into_iter().enumerate() {
        run_eth0_echo(platform, 1000 + 10 * i as u64);
    }
}

#[test]
fn warden_fails_boot_when_nic_peer_never_sends() {
    let tmp = TempDir::new("rvisor-warden-net-nic-timeout");
    let elf = write_guest(&tmp.0);
    let sock_path = tmp.0.join("nic.sock");
    let nic_listener = UnixListener::bind(&sock_path).expect("bind nic socket");
    let start = Instant::now();
    let mut warden = spawn_warden(
        "systrap",
        &elf,
        &[
            "--job-id=job-000g000000000007".into(),
            format!("--nic-socket={}", sock_path.display()),
        ],
        &["loopback".into()],
    );
    let _silent = accept_with_timeout(&nic_listener, &mut warden, GUEST_TIMEOUT);
    let out = warden.wait_output(GUEST_TIMEOUT);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(125), "stderr={stderr:?}");
    assert!(stderr.contains("shared-memory NIC"), "stderr={stderr:?}");
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "handshake timeout took {:?}",
        start.elapsed()
    );
}

#[test]
fn warden_refuses_snapshot_of_guest_state_it_cannot_capture() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_protocol::{
        Attempt, BlobId, FrameHeader, SnapshotMode, SnapshotParts, SpawnMode, WardenControlMessage,
        WardenSnapshot, WardenStartColdBoot, WardenStartFromManifest, WardenTerminate,
    };
    use rvisor_warden_control::error_codes;

    fn spawn_control(
        dir: &Path,
        name: &str,
        blob_dir: &Path,
    ) -> (ChildGuard, UnixStream, PathBuf, PathBuf) {
        let sock = dir.join(format!("{name}.sock"));
        let stdout = dir.join(format!("{name}.out"));
        let stderr = dir.join(format!("{name}.err"));
        let child = ChildGuard(Some(
            Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
                .arg("--platform")
                .arg("systrap")
                .arg("--control-socket")
                .arg(&sock)
                .arg("--blob-dir")
                .arg(blob_dir)
                .arg("--exit-journal")
                .arg(dir.join(format!("{name}.exit")))
                .stdin(Stdio::null())
                .stdout(fs::File::create(&stdout).expect("create stdout"))
                .stderr(fs::File::create(&stderr).expect("create stderr"))
                .spawn()
                .expect("spawn rvisor-warden --control-socket"),
        ));
        let deadline = Instant::now() + GUEST_TIMEOUT;
        let conn = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!(
                    "warden {name} never bound control socket: {e}; stderr={}",
                    fs::read_to_string(&stderr).unwrap_or_default()
                ),
            }
        };
        conn.set_read_timeout(Some(GUEST_TIMEOUT))
            .expect("set read timeout");
        (child, conn, stdout, stderr)
    }

    fn send_msg(conn: &mut UnixStream, msg: &WardenControlMessage, corr: u64) {
        let frame = msg.encode_frame(corr).expect("encode warden frame");
        conn.write_all(&frame).expect("write warden frame");
    }

    fn recv_msg(conn: &mut UnixStream, stderr: &Path) -> (u64, WardenControlMessage) {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        conn.read_exact(&mut hdr).unwrap_or_else(|e| {
            panic!(
                "read warden frame header: {e}; stderr={}",
                fs::read_to_string(stderr).unwrap_or_default()
            )
        });
        let h = FrameHeader::decode(&hdr).expect("decode header");
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        conn.read_exact(&mut frame[FrameHeader::WIRE_LEN..])
            .expect("read frame payload");
        let (h, msg) = WardenControlMessage::decode_frame(&frame).expect("decode frame");
        (h.correlation_id, msg)
    }

    fn wait_stdout(stdout: &Path, stderr: &Path, needle: &str) {
        let deadline = Instant::now() + GUEST_TIMEOUT;
        loop {
            let text = fs::read_to_string(stdout).unwrap_or_default();
            if text.contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?}; stdout={text:?} stderr={:?}",
                fs::read_to_string(stderr).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn put_hold_spec(blob_dir: &Path, what: &str) -> BlobId {
        let store = LocalDirStore::open(blob_dir).expect("open blob dir");
        let (image, _) = store.put_data(guest_elf()).expect("store guest ELF");
        let (spec, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["net-guest".into(), "hold".into(), what.into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .expect("store cold boot spec");
        spec
    }

    let tmp = TempDir::new("rvisor-warden-net-snap");

    // Open sockets are still uncaptured and must be refused fail-closed.
    {
        let blobs = tmp.0.join("blobs-socket");
        let spec = put_hold_spec(&blobs, "socket");
        let (mut warden, mut conn, stdout, stderr) = spawn_control(&tmp.0, "sock", &blobs);
        send_msg(
            &mut conn,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::new(1, 10),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: spec,
                lease_deadline_ms: 60_000,
            }),
            1,
        );
        assert_eq!(
            recv_msg(&mut conn, &stderr),
            (1, WardenControlMessage::Ready)
        );
        wait_stdout(&stdout, &stderr, "ready\n");

        send_msg(
            &mut conn,
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            2,
        );
        match recv_msg(&mut conn, &stderr) {
            (2, WardenControlMessage::Error { code, message }) => {
                assert_eq!(code, error_codes::SNAPSHOT_FAILED, "[socket] msg={message}");
                assert!(
                    message.contains("snapshot refused"),
                    "[socket] unexpected error message: {message}"
                );
            }
            other => panic!("[socket] expected Snapshot Error, got {other:?}"),
        }
        send_msg(
            &mut conn,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
            99,
        );
        let _ = warden.wait_output(GUEST_TIMEOUT);
    }

    // Step 4C wires RVFS0001 into live snapshots, so an open regular TmpFs file now round-trips.
    {
        let blobs = tmp.0.join("blobs-file");
        let spec = put_hold_spec(&blobs, "file");
        let job_id = JobId::new(1, 11);
        let (mut w1, mut conn1, stdout1, stderr1) = spawn_control(&tmp.0, "file-orig", &blobs);
        send_msg(
            &mut conn1,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: spec,
                lease_deadline_ms: 60_000,
            }),
            1,
        );
        assert_eq!(
            recv_msg(&mut conn1, &stderr1),
            (1, WardenControlMessage::Ready)
        );
        wait_stdout(&stdout1, &stderr1, "ready\n");

        send_msg(
            &mut conn1,
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            2,
        );
        let manifest = match recv_msg(&mut conn1, &stderr1) {
            (2, WardenControlMessage::SnapshotCommitted(done)) => {
                assert_eq!(done.captured_parts, SnapshotParts::FS_AND_MEMORY);
                assert!(!done.manifest.is_zero());
                done.manifest
            }
            other => panic!("[file] expected SnapshotCommitted, got {other:?}"),
        };
        send_msg(
            &mut conn1,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
            99,
        );
        let out1 = w1.wait_output(GUEST_TIMEOUT);
        assert!(
            out1.status.success(),
            "[file] orig warden failed: status={} stderr={}",
            out1.status,
            fs::read_to_string(&stderr1).unwrap_or_default()
        );

        let (mut w2, mut conn2, _stdout2, stderr2) = spawn_control(&tmp.0, "file-restored", &blobs);
        send_msg(
            &mut conn2,
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(2),
                manifest,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Resume,
                lease_deadline_ms: 60_000,
            }),
            1,
        );
        assert_eq!(
            recv_msg(&mut conn2, &stderr2),
            (1, WardenControlMessage::Ready)
        );
        send_msg(
            &mut conn2,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
            99,
        );
        let out2 = w2.wait_output(GUEST_TIMEOUT);
        assert!(
            out2.status.success(),
            "[file] restored warden failed: status={} stderr={}",
            out2.status,
            fs::read_to_string(&stderr2).unwrap_or_default()
        );
    }
}
