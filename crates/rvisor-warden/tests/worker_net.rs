#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Networked sandboxes through the real control path: an in-process `rvisor-worker`
//! (`worker::run`, what the binary's `main` calls) with `--net` spawns the real
//! `rvisor-warden` binary, registers each sandbox on its switch and hands the warden
//! its NIC. Two sandboxes of one tenant and environment that share a mesh find each other
//! through the switch's DNS proxy and talk TCP over `eth0`; a clone from a manifest gets a
//! NIC of its own.

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId, JobLimits,
    JobRuntime, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, MESH_ID_BIT,
    PlacementEpoch, ReadyOutcome, SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotStatus,
    SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest, WardenControlMessage,
    WardenStartColdBoot, WorkerMessage,
};
use rvisor_worker::{EgressUplinkMode, NetConfig, WorkerConfig};
use rvisor_worker_switch::{AddressConfig, IpCidr, SharedMemNicPort, format_sandbox_internal_name};

const PORT: &str = "9090";
/// The mesh the sandboxes of these tests are in unless a test says otherwise.
const MESH: [u64; 4] = [MESH_ID_BIT | 1, 0, 0, 0];
const NO_MESH: [u64; 4] = [0; 4];
const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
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

const GUEST_SRC: &str = r#"#![no_main]

use std::ffi::{CStr, c_int, c_void};

const AF_INET: c_int = 2;
const AF_INET6: c_int = 10;
const SOCK_STREAM: c_int = 1;
const SOCK_DGRAM: c_int = 2;
const SOCK_NONBLOCK: c_int = 0o4000;
const ECONNREFUSED: c_int = 111;
const POLLOUT: i16 = 4;
const POLLIN: i16 = 1;
const ROUNDS: usize = 4;
const MSG_LEN: usize = 64;
const DNS: [u8; 16] = [0xfd, 0, 0x72, 0x76, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x53];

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
    fn accept4(fd: c_int, addr: *mut c_void, len: *mut u32, flags: c_int) -> c_int;
    fn sendto(fd: c_int, buf: *const c_void, n: usize, flags: c_int, addr: *const c_void, len: u32) -> isize;
    fn recv(fd: c_int, buf: *mut c_void, n: usize, flags: c_int) -> isize;
    fn poll(fds: *mut PollFd, n: u64, timeout: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn nanosleep(req: *const [i64; 2], rem: *mut [i64; 2]) -> c_int;
}

/// Exit code `code`, reported with errno on stdout (shown with RVISOR_WORKER_NET_GUEST_STDOUT).
fn fail(code: c_int) -> c_int {
    fail_with(code, unsafe { *__errno_location() })
}

fn fail_with(code: c_int, errno: c_int) -> c_int {
    let msg = format!("worker_net guest: exit {code} errno {errno}\n");
    unsafe { write(1, msg.as_ptr().cast(), msg.len()) };
    code
}

fn sleep_ms(ms: i64) {
    unsafe { nanosleep(&[ms / 1000, (ms % 1000) * 1_000_000], std::ptr::null_mut()) };
}

fn sa4(addr: [u8; 4], port: u16) -> SockAddrIn {
    SockAddrIn { family: AF_INET as u16, port: port.to_be(), addr, zero: [0; 8] }
}

fn sa6(addr: [u8; 16], port: u16) -> SockAddrIn6 {
    SockAddrIn6 { family: AF_INET6 as u16, port: port.to_be(), flowinfo: 0, addr, scope_id: 0 }
}

fn write_all(fd: c_int, data: &[u8]) -> bool {
    let mut off = 0;
    while off < data.len() {
        let n = unsafe { write(fd, data[off..].as_ptr().cast(), data.len() - off) };
        if n <= 0 {
            return false;
        }
        off += n as usize;
    }
    true
}

fn read_exact(fd: c_int, buf: &mut [u8]) -> bool {
    let mut off = 0;
    while off < buf.len() {
        let n = unsafe { read(fd, buf[off..].as_mut_ptr().cast(), buf.len() - off) };
        if n <= 0 {
            return false;
        }
        off += n as usize;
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

fn serve(port: u16) -> c_int {
    let l = unsafe { socket(AF_INET6, SOCK_STREAM, 0) };
    let addr = sa6([0; 16], port);
    if l < 3 || unsafe { bind(l, (&raw const addr).cast(), 28) } != 0 || unsafe { listen(l, 4) } != 0 {
        return fail(10);
    }
    let s = unsafe { accept4(l, std::ptr::null_mut(), std::ptr::null_mut(), 0) };
    if s < 0 {
        return fail(11);
    }
    let mut buf = [0u8; MSG_LEN];
    for _ in 0..ROUNDS {
        if !read_exact(s, &mut buf) {
            return fail(12);
        }
        if !write_all(s, &buf) {
            return fail(13);
        }
    }
    unsafe {
        close(s);
        close(l);
    }
    0
}

fn query(name: &str) -> Vec<u8> {
    let mut q = vec![0x52, 0x56, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 28, 0, 1]);
    q
}

fn skip_name(m: &[u8], mut i: usize) -> Option<usize> {
    loop {
        let len = *m.get(i)? as usize;
        if len & 0xc0 == 0xc0 {
            return Some(i + 2);
        }
        i += 1 + len;
        if len == 0 {
            return Some(i);
        }
    }
}

fn first_aaaa(m: &[u8]) -> Option<[u8; 16]> {
    if m.len() < 12 || m[0..2] != [0x52, 0x56] || m[3] & 0x0f != 0 {
        return None;
    }
    let answers = u16::from_be_bytes([m[6], m[7]]);
    let mut i = skip_name(m, 12)? + 4;
    for _ in 0..answers {
        i = skip_name(m, i)?;
        let ty = u16::from_be_bytes([*m.get(i)?, *m.get(i + 1)?]);
        let len = u16::from_be_bytes([*m.get(i + 8)?, *m.get(i + 9)?]) as usize;
        i += 10;
        if ty == 28 && len == 16 {
            return m.get(i..i + 16)?.try_into().ok();
        }
        i += len;
    }
    None
}

fn resolve(name: &str) -> Result<[u8; 16], c_int> {
    let fd = unsafe { socket(AF_INET6, SOCK_DGRAM, 0) };
    if fd < 3 {
        return Err(20);
    }
    let q = query(name);
    let dns = sa6(DNS, 53);
    for _ in 0..5 {
        if unsafe { sendto(fd, q.as_ptr().cast(), q.len(), 0, (&raw const dns).cast(), 28) } < 0 {
            return Err(21);
        }
        let mut p = PollFd { fd, events: POLLIN, revents: 0 };
        if unsafe { poll(&mut p, 1, 1000) } == 1 {
            let mut buf = [0u8; 512];
            let n = unsafe { recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            unsafe { close(fd) };
            if n <= 0 {
                return Err(23);
            }
            let m = &buf[..n as usize];
            return first_aaaa(m).ok_or(if nxdomain(m, &q) { 22 } else { 25 });
        }
    }
    Err(24)
}

fn dial(name: &str, port: u16) -> c_int {
    let ip = match resolve(name) {
        Ok(ip) => ip,
        Err(code) => return fail(code),
    };
    let addr = sa6(ip, port);
    let (mut fd, mut last) = (-1, 0);
    for _ in 0..100 {
        fd = unsafe { socket(AF_INET6, SOCK_STREAM, 0) };
        if fd < 3 {
            return fail(30);
        }
        if unsafe { connect(fd, (&raw const addr).cast(), 28) } == 0 {
            break;
        }
        last = unsafe { *__errno_location() };
        unsafe { close(fd) };
        fd = -1;
        sleep_ms(50);
    }
    if fd < 0 {
        return fail_with(31, last);
    }
    for round in 0..ROUNDS {
        let tx = pattern(round);
        let mut rx = [0u8; MSG_LEN];
        if !write_all(fd, &tx) {
            return fail(32);
        }
        if !read_exact(fd, &mut rx) {
            return fail(33);
        }
        if rx != tx {
            return fail(34);
        }
    }
    unsafe { close(fd) };
    0
}

/// A connect to `ip` must not complete: the switch drops traffic across tenants.
fn unreachable(ip: &str, port: u16) -> c_int {
    let Ok(ip) = ip.parse::<std::net::Ipv6Addr>() else {
        return 2;
    };
    let fd = unsafe { socket(AF_INET6, SOCK_STREAM | SOCK_NONBLOCK, 0) };
    let addr = sa6(ip.octets(), port);
    if fd < 3 {
        return fail(40);
    }
    if unsafe { connect(fd, (&raw const addr).cast(), 28) } == 0 {
        return fail(41);
    }
    let mut p = PollFd { fd, events: POLLOUT, revents: 0 };
    if unsafe { poll(&mut p, 1, 2000) } != 0 {
        return fail(42);
    }
    0
}

fn dial4(ip: &str, port: u16) -> c_int {
    let Ok(ip) = ip.parse::<std::net::Ipv4Addr>() else {
        return 2;
    };
    let addr = sa4(ip.octets(), port);
    let fd = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if fd < 3 {
        return fail(50);
    }
    if unsafe { connect(fd, (&raw const addr).cast(), 16) } != 0 {
        return fail(51);
    }
    for round in 0..ROUNDS {
        let tx = pattern(round);
        let mut rx = [0u8; MSG_LEN];
        if !write_all(fd, &tx) {
            return fail(52);
        }
        if !read_exact(fd, &mut rx) {
            return fail(53);
        }
        if rx != tx {
            return fail(54);
        }
    }
    unsafe { close(fd) };
    0
}

fn udp4(ip: &str, port: u16) -> c_int {
    let Ok(ip) = ip.parse::<std::net::Ipv4Addr>() else {
        return 2;
    };
    let addr = sa4(ip.octets(), port);
    let fd = unsafe { socket(AF_INET, SOCK_DGRAM, 0) };
    if fd < 3 {
        return fail(60);
    }
    let tx = pattern(1);
    for _ in 0..5 {
        if unsafe { sendto(fd, tx.as_ptr().cast(), tx.len(), 0, (&raw const addr).cast(), 16) }
            != tx.len() as isize
        {
            return fail(61);
        }
        let mut p = PollFd { fd, events: POLLIN, revents: 0 };
        if unsafe { poll(&mut p, 1, 1000) } == 1 {
            let mut rx = [0u8; MSG_LEN];
            let n = unsafe { recv(fd, rx.as_mut_ptr().cast(), rx.len(), 0) };
            unsafe { close(fd) };
            if n != MSG_LEN as isize {
                return fail(62);
            }
            if rx != tx {
                return fail(63);
            }
            return 0;
        }
    }
    unsafe { close(fd) };
    fail_with(64, 0)
}

fn refused4(ip: &str, port: u16) -> c_int {
    let Ok(ip) = ip.parse::<std::net::Ipv4Addr>() else {
        return 2;
    };
    let addr = sa4(ip.octets(), port);
    let fd = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if fd < 3 {
        return fail(70);
    }
    let rc = unsafe { connect(fd, (&raw const addr).cast(), 16) };
    let errno = unsafe { *__errno_location() };
    unsafe { close(fd) };
    if rc == 0 {
        return fail_with(71, 0);
    }
    if errno != ECONNREFUSED {
        return fail_with(72, errno);
    }
    0
}

/// An IPv4 TCP connect to `ip:port` must not complete: the switch silently drops the SYN
/// on `EgressDecision::Deny`.
fn unreachable4(ip: &str, port: u16) -> c_int {
    let Ok(ip) = ip.parse::<std::net::Ipv4Addr>() else {
        return 2;
    };
    let fd = unsafe { socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0) };
    let addr = sa4(ip.octets(), port);
    if fd < 3 {
        return fail(80);
    }
    if unsafe { connect(fd, (&raw const addr).cast(), 16) } == 0 {
        unsafe { close(fd) };
        return fail(81);
    }
    let mut p = PollFd { fd, events: POLLOUT, revents: 0 };
    let rc = unsafe { poll(&mut p, 1, 2000) };
    unsafe { close(fd) };
    if rc != 0 {
        return fail(82);
    }
    0
}

fn policy_check4(allow_ip: &str, allow_port: u16, deny_ip: &str, deny_port: u16) -> c_int {
    let rc = dial4(allow_ip, allow_port);
    if rc != 0 {
        return rc;
    }
    unreachable4(deny_ip, deny_port)
}

fn dial4_both(ip: &str, port_a: u16, port_b: u16) -> c_int {
    let rc = dial4(ip, port_a);
    if rc != 0 {
        return rc;
    }
    dial4(ip, port_b)
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const i8) -> c_int {
    let args: Vec<&str> = (0..argc as usize)
        .map(|i| unsafe { CStr::from_ptr(*argv.add(i)) }.to_str().unwrap_or(""))
        .collect();
    let port = |p: &str| p.parse::<u16>().unwrap_or(0);
    match args.get(1..) {
        Some(["serve", p]) => serve(port(p)),
        Some(["sleep-serve", ms, p]) => {
            sleep_ms(ms.parse().unwrap_or(0));
            serve(port(p))
        }
        Some(["dial", name, p]) => dial(name, port(p)),
        Some(["dial4", ip, p]) => dial4(ip, port(p)),
        Some(["dial4-both", ip, pa, pb]) => dial4_both(ip, port(pa), port(pb)),
        Some(["udp4", ip, p]) => udp4(ip, port(p)),
        Some(["refused4", ip, p]) => refused4(ip, port(p)),
        Some(["unreachable4", ip, p]) => unreachable4(ip, port(p)),
        Some(["policy-check4", a_ip, a_p, d_ip, d_p]) => {
            policy_check4(a_ip, port(a_p), d_ip, port(d_p))
        }
        Some(["unreachable", ip, p]) => unreachable(ip, port(p)),
        Some(["exit"]) => 0,
        _ => 2,
    }
}
"#;

// Compiled into this test binary and, as source text, into the guest.
macro_rules! also_in_guest {
    ($($item:item)*) => {
        $($item)*
        const ALSO_IN_GUEST: &str = stringify!($($item)*);
    };
}

// The switch's NXDOMAIN to query `q`, byte for byte: that id, the flags it sets on a refusal
// (`0x8183`), that one question and no records. The only reply that means "no such name".
also_in_guest! {
    fn nxdomain(m: &[u8], q: &[u8]) -> bool {
        m.len() == q.len()
            && m[0..2] == q[0..2]
            && m[2..12] == [0x81, 0x83, 0, 1, 0, 0, 0, 0, 0, 0]
            && m[12..] == q[12..]
    }
}

#[test]
fn only_the_exact_nxdomain_reply_means_no_such_name() {
    let q = [
        &[0x52, 0x56, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0][..],
        &[1, b'a', 0, 0, 28, 0, 1],
    ]
    .concat();
    let mut ok = q.clone();
    ok[2] = 0x81;
    ok[3] = 0x83;
    assert!(nxdomain(&ok, &q));
    let altered = |at: usize, to: u8| {
        let mut m = ok.clone();
        m[at] = to;
        m
    };
    for (what, m) in [
        ("another id", altered(1, 0x57)),
        ("not a response", altered(2, 0x01)),
        ("another opcode", altered(2, 0x89)),
        ("truncated", altered(2, 0x83)),
        ("authoritative", altered(2, 0x85)),
        ("a reserved bit set", altered(3, 0xc3)),
        ("SERVFAIL", altered(3, 0x82)),
        ("NOERROR", altered(3, 0x80)),
        ("no question", altered(5, 0)),
        ("two questions", altered(5, 2)),
        ("an answer declared", altered(7, 1)),
        ("an authority declared", altered(9, 1)),
        ("an additional declared", altered(11, 1)),
        ("another question", altered(13, b'b')),
        ("bytes after the question", [&ok[..], &[0]].concat()),
        ("cut short", ok[..ok.len() - 1].to_vec()),
    ] {
        assert!(!nxdomain(&m, &q), "{what}");
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let tmp = TempDir::new("rvisor-worker-net-guest-build");
        let (src, bin) = (tmp.0.join("guest.rs"), tmp.0.join("guest"));
        fs::write(&src, format!("{GUEST_SRC}{ALSO_IN_GUEST}\n")).expect("write guest source");
        let child = Command::new("rustc")
            .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
            .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
            .args(["-C", "relocation-model=static", "-O", "-o"])
            .arg(&bin)
            .arg(&src)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rustc");
        let mut guard = ChildGuard(Some(child));
        let deadline = Instant::now() + COMPILE_TIMEOUT;
        let child = guard.0.as_mut().unwrap();
        while child.try_wait().expect("try_wait").is_none() {
            assert!(Instant::now() < deadline, "rustc timed out");
            thread::sleep(Duration::from_millis(20));
        }
        let out = guard.0.take().unwrap().wait_with_output().expect("rustc");
        assert!(
            out.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::read(&bin).expect("read guest ELF")
    })
}

fn put_spec(blob_dir: &Path, argv: &[&str]) -> BlobId {
    let store = LocalDirStore::open(blob_dir).expect("open blob dir");
    let (image, _) = store.put_data(guest_elf()).expect("store guest");
    put_guest_spec(&store, image, "net-guest", argv)
}

fn put_spec_with_options(
    blob_dir: &Path,
    argv: &[&str],
    options: rvisor_blob::ColdBootOptions,
) -> BlobId {
    let store = LocalDirStore::open(blob_dir).expect("open blob dir");
    let (image, _) = store.put_data(guest_elf()).expect("store guest");
    let mut full_argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
    full_argv.insert(0, "net-guest".into());
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: full_argv,
            env: vec![],
            tty: false,
            options,
        })
        .expect("store cold boot spec");
    spec
}

fn put_image_spec(blob_dir: &Path, argv: &[&str]) -> BlobId {
    let root = TempDir::new("rvisor-worker-net-image");
    let exe = root.0.join("net-guest");
    fs::write(&exe, guest_elf()).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let store = LocalDirStore::open(blob_dir).unwrap();
    let image =
        rvisor_image::ingest_dir(&store, &root.0, Default::default(), &Default::default()).unwrap();
    put_guest_spec(&store, image.image_id, "/net-guest", argv)
}

fn put_guest_spec(store: &LocalDirStore, image: BlobId, program: &str, argv: &[&str]) -> BlobId {
    let mut argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
    argv.insert(0, program.into());
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv,
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .expect("store cold boot spec");
    spec
}

/// Stand-in scheduler: answers the join, every lease renewal and every exit report.
struct ControlPlane {
    conn: TcpStream,
    lease_term: LeaseTerm,
    tunnel_addr: String,
    backlog: Vec<WorkerMessage>,
    /// Spawned jobs not yet seen to exit or fail, terminated when the test ends.
    live: Vec<JobId>,
}

impl ControlPlane {
    fn accept(listener: &TcpListener, worker_id: u64, tunnel_key: [u8; 32]) -> Self {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("worker never connected: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut cp = Self {
            conn,
            lease_term: LeaseTerm(1),
            tunnel_addr: String::new(),
            backlog: Vec::new(),
            live: Vec::new(),
        };
        let (corr, msg) = cp.read();
        let WorkerMessage::JoinRequest(req) = msg else {
            panic!("expected JoinRequest, got {msg:?}");
        };
        cp.tunnel_addr = req.tunnel_addr;
        cp.send(
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                worker_id,
                lease_term: cp.lease_term,
                lease_duration_ms: 120_000,
                fence_margin_ms: 5_000,
                tunnel_key,
                telemetry_interval_ms: 60_000,
            }),
            corr,
        );
        cp
    }

    fn tunnel_addr(&self) -> &str {
        &self.tunnel_addr
    }

    fn send(&mut self, msg: &WorkerMessage, corr: u64) {
        let frame = msg
            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, corr)
            .unwrap();
        self.conn.write_all(&frame).expect("write to worker");
    }

    fn read(&mut self) -> (u64, WorkerMessage) {
        self.try_read().expect("read from worker")
    }

    fn try_read(&mut self) -> std::io::Result<(u64, WorkerMessage)> {
        let bad = |e| std::io::Error::other(format!("{e:?}"));
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        self.conn.read_exact(&mut hdr)?;
        let h = FrameHeader::decode(&hdr).map_err(bad)?;
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        self.conn.read_exact(&mut frame[FrameHeader::WIRE_LEN..])?;
        let (h, msg) = WorkerMessage::decode_frame(&frame).map_err(bad)?;
        let gone = match &msg {
            WorkerMessage::ExitReport(rep) => Some(rep.record.job_id),
            WorkerMessage::SpawnReadyEvent(ev)
                if matches!(ev.outcome, ReadyOutcome::Failed { .. }) =>
            {
                Some(ev.job_id)
            }
            _ => None,
        };
        self.live.retain(|j| Some(*j) != gone);
        Ok((h.correlation_id, msg))
    }

    /// Terminate every job still running and answer the worker until they have exited, so a
    /// failed test leaves no warden behind (the worker keeps wardens alive across its exit).
    fn stop_live(&mut self) {
        for job_id in self.live.clone() {
            self.terminate(job_id);
        }
        let _ = self.conn.set_read_timeout(Some(Duration::from_secs(1)));
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.live.is_empty() && Instant::now() < deadline {
            match self.try_read() {
                Ok((corr, WorkerMessage::LeaseRenewRequest(req))) => {
                    let resp = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: req.worker_id,
                        lease_term: self.lease_term,
                        lease_duration_ms: 120_000,
                        fence_margin_ms: 5_000,
                        accepted: true,
                    });
                    let _ = self.conn.write_all(
                        &resp
                            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, corr)
                            .unwrap(),
                    );
                }
                Ok((_, WorkerMessage::ExitReport(rep))) => {
                    let ack = WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    };
                    let _ = self.conn.write_all(
                        &ack.encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 0)
                            .unwrap(),
                    );
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return,
                Err(_) => {}
            }
        }
    }

    fn wait_for<T>(&mut self, mut pick: impl FnMut(&WorkerMessage) -> Option<T>) -> T {
        if let Some((i, found)) = self
            .backlog
            .iter()
            .enumerate()
            .find_map(|(i, m)| pick(m).map(|t| (i, t)))
        {
            self.backlog.remove(i);
            return found;
        }
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            assert!(
                Instant::now() < deadline,
                "nothing the test waited for arrived in {WAIT_TIMEOUT:?}; unmatched: {:?}",
                self.backlog
            );
            let (corr, msg) = self.read();
            match &msg {
                WorkerMessage::LeaseRenewRequest(req) => {
                    let resp = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: req.worker_id,
                        lease_term: self.lease_term,
                        lease_duration_ms: 120_000,
                        fence_margin_ms: 5_000,
                        accepted: true,
                    });
                    self.send(&resp, corr);
                    continue;
                }
                WorkerMessage::ExitReport(rep) => {
                    let ack = WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    };
                    self.send(&ack, 0);
                }
                _ => {}
            }
            if let Some(found) = pick(&msg) {
                return found;
            }
            self.backlog.push(msg);
        }
    }

    fn spawn(&mut self, job_id: JobId, source: SpawnSource, mode: SpawnMode) {
        self.spawn_for(0, job_id, source, mode);
    }

    fn spawn_for(&mut self, tenant_id: u64, job_id: JobId, source: SpawnSource, mode: SpawnMode) {
        self.spawn_in(tenant_id, 0, MESH, job_id, source, mode);
    }

    fn spawn_in(
        &mut self,
        tenant_id: u64,
        environment_id: u32,
        mesh_ids: [u64; 4],
        job_id: JobId,
        source: SpawnSource,
        mode: SpawnMode,
    ) {
        let request_id = request_id(job_id);
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source,
            mode,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id,
            environment_id,
            mesh_ids,
        };
        let batch = WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: self.lease_term,
            items: vec![item],
        });
        self.send(&batch, job_id.sequence);
        self.live.push(job_id);
        let admitted = self.wait_for(|m| match m {
            WorkerMessage::SpawnAdmitReply(r) if r.request_id == request_id => Some(r.decision),
            _ => None,
        });
        assert_eq!(admitted, AdmitDecision::Admitted, "{job_id:?}");
    }

    fn ready(&mut self, job_id: JobId) -> ReadyOutcome {
        self.wait_for(|m| match m {
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job_id => Some(ev.outcome.clone()),
            _ => None,
        })
    }

    fn exit_of(&mut self, job_id: JobId) -> ExitRecord {
        self.wait_for(|m| match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job_id => Some(rep.record),
            _ => None,
        })
    }

    fn fork(&mut self, job_id: JobId) -> BlobId {
        let req = WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: self.lease_term,
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        });
        self.send(&req, 7);
        let resp = self.wait_for(|m| match m {
            WorkerMessage::SnapshotResponse(r) if r.job_id == job_id => Some(r.clone()),
            _ => None,
        });
        assert_eq!(resp.status, SnapshotStatus::Committed, "{resp:?}");
        resp.manifest
    }

    fn terminate(&mut self, job_id: JobId) {
        let req = WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: self.lease_term,
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 0,
        });
        self.send(&req, 0);
    }
}

fn request_id(job_id: JobId) -> [u8; 16] {
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
    id[8..10].copy_from_slice(&job_id.shard.to_le_bytes());
    id
}

struct Worker {
    tmp: TempDir,
    cp: Option<ControlPlane>,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Worker {
    fn start(label: &str, net: Option<NetConfig>) -> Self {
        Self::start_with_pool(label, net, 0)
    }

    fn start_with_pool(label: &str, net: Option<NetConfig>, warden_pool_size: usize) -> Self {
        Self::start_with(label, net, warden_pool_size, 41, [0x41; 32])
    }

    fn start_with(
        label: &str,
        net: Option<NetConfig>,
        warden_pool_size: usize,
        worker_id: u64,
        tunnel_key: [u8; 32],
    ) -> Self {
        let tmp = TempDir::new(label);
        let journal_dir = tmp.0.join("journal");
        fs::create_dir_all(&journal_dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = WorkerConfig {
            control_plane: listener.local_addr().unwrap().to_string(),
            listen: "127.0.0.1:0".into(),
            blob_dir: tmp.0.join("blobs"),
            journal_dir,
            warden_bin: Some(PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"))),
            identity: Some(label.into()),
            reclaimable: false,
            reclaim_notice_ms: 0,
            addr_file: None,
            region_id: 0,
            az_id: 0,
            vpc_id: 0,
            imds_endpoint: None,
            imds_poll_interval_ms: rvisor_worker::DEFAULT_IMDS_POLL_INTERVAL_MS,
            warden_pool_size,
            exposure_reserve_ms: None,
            initial_drain_rate_bps: None,
            pass_interval_ms: 0,
            inherit_warden_stdout: std::env::var_os("RVISOR_WORKER_NET_GUEST_STDOUT").is_some(),
            peer_key_file: None,
            cgroup_root: None,
            pager_admin_sock: None,
            data_socket: None,
            data_worker_socket: None,
            data_namespace_prefix: None,
            gpu_broker_cgroup_parent: None,
            gpu_broker_uid: None,
            gpu_broker_gid: None,
            nvidia_driver_layer: None,
            net,
            vivid: None,
            tls: None,
            upgrade_handover_sock: None,
            spec_validator: None,
            snapshot_committed_hook: None,
            job_lifecycle_hooks: Vec::new(),
            gpu_broker_manager: None,
            gpu_scrub_adapter: None,
            gpu_scrub_command: None,
            gpu_scrub_timeout_ms: 60_000,
        };
        let thread = thread::spawn(move || rvisor_worker::worker::run(cfg));
        let cp = ControlPlane::accept(&listener, worker_id, tunnel_key);
        Self {
            tmp,
            cp: Some(cp),
            thread: Some(thread),
        }
    }

    fn cp(&mut self) -> &mut ControlPlane {
        self.cp.as_mut().unwrap()
    }

    fn tunnel_addr(&self) -> &str {
        self.cp.as_ref().unwrap().tunnel_addr()
    }

    fn blob_dir(&self) -> PathBuf {
        self.tmp.0.join("blobs")
    }

    /// `.nic` files of sandboxes (`s-*`); idle pooled wardens (`p-*`) keep theirs.
    fn leftover_nic_sockets(&self) -> Vec<PathBuf> {
        fs::read_dir(self.tmp.0.join("journal"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "nic"))
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("s-"))
            .collect()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(mut cp) = self.cp.take() {
            cp.stop_live();
        }
        if let Some(t) = self.thread.take() {
            let res = t.join();
            if !thread::panicking() {
                res.expect("worker thread panicked").expect("worker exit");
            }
        }
    }
}

/// The worker runs in this process, so its descriptors are this process's: tests that
/// count them run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn open_fds() -> usize {
    fs::read_dir("/proc/self/fd").unwrap().count()
}

fn wait_fds(expected: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let n = open_fds();
        if n <= expected || Instant::now() >= deadline {
            return n;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn net_config() -> NetConfig {
    NetConfig {
        tenant_id: 7,
        egress_blocks: vec![
            ("203.0.113.7".parse().unwrap(), 1024, 64),
            ("203.0.113.7".parse().unwrap(), 1088, 64),
            ("203.0.113.7".parse().unwrap(), 1152, 64),
        ],
        ..NetConfig::default()
    }
}

fn assert_no_such_name(rec: &ExitRecord, what: &str) {
    assert!(
        rec.reason == ExitReason::Exited && rec.exit_code == 22,
        "{what} (22: NXDOMAIN to the query; 25: any other reply without an address): {rec:?}"
    );
}

fn assert_exit_ok(rec: &ExitRecord, what: &str) {
    assert!(
        rec.reason == ExitReason::Exited && rec.exit_code == 0,
        "{what}: guest failed: {rec:?} (exit codes: 1x serve, 2x resolve, 3x dial)"
    );
}

#[test]
fn two_sandboxes_resolve_and_talk_tcp_over_the_worker_switch() {
    run_pair("rvisor-worker-net-pair", 0, 5);
}

#[test]
fn pooled_wardens_get_their_nic_at_start() {
    run_pair("rvisor-worker-net-pooled", 2, 11);
}

fn run_pair(label: &str, pool: usize, shard: u16) {
    let _serial = serial();
    let mut w = Worker::start_with_pool(label, Some(net_config()), pool);
    let (server, client) = (JobId::new(shard, 1), JobId::new(shard, 2));
    let server_spec = put_spec(&w.blob_dir(), &["serve", PORT]);
    let name = format_sandbox_internal_name(server);
    let client_spec = put_spec(&w.blob_dir(), &["dial", &name, PORT]);
    let fds_before = open_fds();

    let cp = w.cp();
    cp.spawn(
        server,
        SpawnSource::ColdBoot { spec: server_spec },
        SpawnMode::Clone,
    );
    assert!(matches!(cp.ready(server), ReadyOutcome::Ready { .. }));
    cp.spawn(
        client,
        SpawnSource::ColdBoot { spec: client_spec },
        SpawnMode::Clone,
    );
    assert!(matches!(cp.ready(client), ReadyOutcome::Ready { .. }));
    let (c, s) = (cp.exit_of(client), cp.exit_of(server));
    assert_exit_ok(
        &c,
        &format!("client (the server exited with {})", s.exit_code),
    );
    assert_exit_ok(&s, "server");
    assert_eq!(w.leftover_nic_sockets(), Vec::<PathBuf>::new());
    if pool > 0 {
        return;
    }
    let fds_after = wait_fds(fds_before);
    assert!(
        fds_after <= fds_before,
        "worker leaked descriptors: {fds_before} before the sandboxes, {fds_after} after"
    );
}

#[test]
fn sandboxes_of_two_tenants_neither_resolve_nor_reach_each_other() {
    let _serial = serial();
    let mut w = Worker::start("rvisor-worker-net-tenants", Some(net_config()));
    let (server, stranger, prober, friend, loner, elsewhere) = (
        JobId::new(7, 1),
        JobId::new(7, 2),
        JobId::new(7, 3),
        JobId::new(7, 4),
        JobId::new(7, 5),
        JobId::new(7, 6),
    );
    let name = format_sandbox_internal_name(server);
    let ip = AddressConfig::default().sandbox_ipv6(server).to_string();
    let serve = put_spec(&w.blob_dir(), &["serve", PORT]);
    let dial = put_spec(&w.blob_dir(), &["dial", &name, PORT]);
    let probe = put_spec(&w.blob_dir(), &["unreachable", &ip, PORT]);
    let cold = |spec| SpawnSource::ColdBoot { spec };

    let cp = w.cp();
    cp.spawn_for(1, server, cold(serve), SpawnMode::Clone);
    assert!(matches!(cp.ready(server), ReadyOutcome::Ready { .. }));
    cp.spawn_for(2, stranger, cold(dial), SpawnMode::Clone);
    assert_no_such_name(
        &cp.exit_of(stranger),
        "another tenant's name must not resolve",
    );
    cp.spawn_for(2, prober, cold(probe), SpawnMode::Clone);
    assert_exit_ok(
        &cp.exit_of(prober),
        "another tenant's address must be unreachable",
    );
    // The server's own tenant: no mesh, then the server's mesh in another environment.
    cp.spawn_in(1, 0, NO_MESH, loner, cold(dial), SpawnMode::Clone);
    assert_no_such_name(
        &cp.exit_of(loner),
        "a sandbox in no mesh must not resolve its tenant's others",
    );
    cp.spawn_in(1, 1, MESH, elsewhere, cold(dial), SpawnMode::Clone);
    assert_no_such_name(
        &cp.exit_of(elsewhere),
        "another environment's name must not resolve",
    );
    cp.spawn_for(1, friend, cold(dial), SpawnMode::Clone);
    let (c, s) = (cp.exit_of(friend), cp.exit_of(server));
    assert_exit_ok(&c, "same-tenant client");
    assert_exit_ok(&s, "server");
}

#[test]
fn a_clone_from_a_manifest_gets_its_own_nic() {
    clone_gets_its_own_nic(put_spec);
}

#[test]
fn an_image_rooted_clone_gets_its_own_nic() {
    clone_gets_its_own_nic(put_image_spec);
}

fn clone_gets_its_own_nic(origin_image: fn(&Path, &[&str]) -> BlobId) {
    let _serial = serial();
    let mut w = Worker::start("rvisor-worker-net-clone", Some(net_config()));
    let (origin, clone, client) = (JobId::new(6, 1), JobId::new(6, 2), JobId::new(6, 3));
    let origin_spec = origin_image(&w.blob_dir(), &["sleep-serve", "1500", PORT]);
    let name = format_sandbox_internal_name(clone);
    let client_spec = put_spec(&w.blob_dir(), &["dial", &name, PORT]);

    let cp = w.cp();
    cp.spawn(
        origin,
        SpawnSource::ColdBoot { spec: origin_spec },
        SpawnMode::Clone,
    );
    assert!(matches!(cp.ready(origin), ReadyOutcome::Ready { .. }));
    let manifest = cp.fork(origin);
    let from_manifest = SpawnSource::Manifest {
        manifest,
        spec: BlobId::ZERO,
    };
    cp.spawn(clone, from_manifest, SpawnMode::Clone);
    assert!(matches!(cp.ready(clone), ReadyOutcome::Ready { .. }));
    cp.spawn(
        client,
        SpawnSource::ColdBoot { spec: client_spec },
        SpawnMode::Clone,
    );
    let (c, s) = (cp.exit_of(client), cp.exit_of(clone));
    assert_exit_ok(
        &c,
        &format!("client (the clone exited with {})", s.exit_code),
    );
    assert_exit_ok(&s, "clone");
    cp.terminate(origin);
    cp.exit_of(origin);
    assert_eq!(w.leftover_nic_sockets(), Vec::<PathBuf>::new());
}

#[test]
fn a_full_egress_block_pool_fails_the_start_and_frees_nothing_it_did_not_take() {
    let _serial = serial();
    let mut w = Worker::start(
        "rvisor-worker-net-pool",
        Some(NetConfig {
            tenant_id: 7,
            egress_blocks: vec![("203.0.113.9".parse().unwrap(), 1024, 64)],
            ..NetConfig::default()
        }),
    );
    let (first, second, third) = (JobId::new(8, 1), JobId::new(8, 2), JobId::new(8, 3));
    let hold = put_spec(&w.blob_dir(), &["serve", PORT]);
    let quick = put_spec(&w.blob_dir(), &["exit"]);

    let cp = w.cp();
    cp.spawn(
        first,
        SpawnSource::ColdBoot { spec: hold },
        SpawnMode::Clone,
    );
    assert!(matches!(cp.ready(first), ReadyOutcome::Ready { .. }));
    cp.spawn(
        second,
        SpawnSource::ColdBoot { spec: quick },
        SpawnMode::Clone,
    );
    let ReadyOutcome::Failed { message, .. } = cp.ready(second) else {
        panic!("a start past the egress block pool must fail");
    };
    assert!(message.contains("egress port block"), "{message}");
    cp.terminate(first);
    cp.exit_of(first);
    cp.spawn(
        third,
        SpawnSource::ColdBoot { spec: quick },
        SpawnMode::Clone,
    );
    assert!(matches!(cp.ready(third), ReadyOutcome::Ready { .. }));
    assert_exit_ok(&cp.exit_of(third), "third");
    assert_eq!(
        w.leftover_nic_sockets(),
        Vec::<PathBuf>::new(),
        "the failed start must not leave its .nic file"
    );
}

/// Discover a non-loopback IPv4 address assigned to this host so a real sandbox's `eth0`
/// routes packets to the worker switch instead of the sandbox's own `lo` (`127.0.0.0/8`).
fn host_non_loopback_ipv4() -> Option<Ipv4Addr> {
    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("192.0.2.1:9").ok()?;
    match probe.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

#[test]
fn host_egress_uplink_allows_tcp_and_udp_and_enforces_guardrails() {
    let _serial = serial();
    let Some(host_ip) = host_non_loopback_ipv4() else {
        eprintln!("skipping host_egress_uplink E2E: host has no non-loopback IPv4 address");
        return;
    };
    let host_ip_str = host_ip.to_string();
    let host_cidr = IpCidr::v4(host_ip, 32);

    // 1. Allowed path: `--net --egress-uplink host --egress-uplink-allow <host_ip>/32`
    //    reaches both an external host TCP echo listener and an external host UDP echo listener.
    let tcp_listener = TcpListener::bind((host_ip, 0)).expect("bind host TCP echo");
    let tcp_port = tcp_listener.local_addr().unwrap().port();
    let tcp_port_str = tcp_port.to_string();
    let tcp_server = thread::spawn(move || {
        tcp_listener.set_nonblocking(false).unwrap();
        let (mut conn, _) = tcp_listener.accept().expect("accept TCP echo");
        conn.set_read_timeout(Some(WAIT_TIMEOUT)).unwrap();
        conn.set_write_timeout(Some(WAIT_TIMEOUT)).unwrap();
        let mut buf = [0u8; 64];
        for _ in 0..4 {
            conn.read_exact(&mut buf).expect("read TCP echo");
            conn.write_all(&buf).expect("write TCP echo");
        }
    });

    let udp_sock = UdpSocket::bind((host_ip, 0)).expect("bind host UDP echo");
    let udp_port = udp_sock.local_addr().unwrap().port();
    let udp_port_str = udp_port.to_string();
    udp_sock.set_read_timeout(Some(WAIT_TIMEOUT)).unwrap();
    let udp_server = thread::spawn(move || {
        let mut buf = [0u8; 256];
        let (n, peer) = udp_sock.recv_from(&mut buf).expect("recv UDP echo");
        udp_sock.send_to(&buf[..n], peer).expect("send UDP echo");
    });

    {
        let mut w = Worker::start(
            "rvisor-worker-net-uplink-allow",
            Some(NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                egress_uplink_allow: vec![host_cidr],
                ..NetConfig::default()
            }),
        );
        let tcp_spec = put_spec(&w.blob_dir(), &["dial4", &host_ip_str, &tcp_port_str]);
        let udp_spec = put_spec(&w.blob_dir(), &["udp4", &host_ip_str, &udp_port_str]);
        let (tcp_job, udp_job) = (JobId::new(13, 1), JobId::new(13, 2));
        let cp = w.cp();
        cp.spawn(
            tcp_job,
            SpawnSource::ColdBoot { spec: tcp_spec },
            SpawnMode::Clone,
        );
        assert!(matches!(cp.ready(tcp_job), ReadyOutcome::Ready { .. }));
        assert_exit_ok(&cp.exit_of(tcp_job), "host uplink TCP echo client");

        cp.spawn(
            udp_job,
            SpawnSource::ColdBoot { spec: udp_spec },
            SpawnMode::Clone,
        );
        assert!(matches!(cp.ready(udp_job), ReadyOutcome::Ready { .. }));
        assert_exit_ok(&cp.exit_of(udp_job), "host uplink UDP echo client");
        assert_eq!(w.leftover_nic_sockets(), Vec::<PathBuf>::new());
    }
    tcp_server.join().expect("TCP echo thread");
    udp_server.join().expect("UDP echo thread");

    // 2. Default SSRF guardrail: without `--egress-uplink-allow <host_ip>/32`, the host address
    //    is refused cleanly (`ECONNREFUSED`) and the listener never receives a connection.
    let blocked_listener = TcpListener::bind((host_ip, 0)).expect("bind blocked TCP listener");
    let blocked_port = blocked_listener.local_addr().unwrap().port().to_string();
    blocked_listener.set_nonblocking(true).unwrap();
    let accepted_any = std::sync::Arc::new(AtomicBool::new(false));

    {
        let mut w = Worker::start(
            "rvisor-worker-net-uplink-default-deny",
            Some(NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                ..NetConfig::default()
            }),
        );
        let spec = put_spec(&w.blob_dir(), &["refused4", &host_ip_str, &blocked_port]);
        let job = JobId::new(14, 1);
        let cp = w.cp();
        cp.spawn(job, SpawnSource::ColdBoot { spec }, SpawnMode::Clone);
        assert!(matches!(cp.ready(job), ReadyOutcome::Ready { .. }));
        assert_exit_ok(
            &cp.exit_of(job),
            "host address must be refused by default SSRF guardrails",
        );
    }
    if blocked_listener.accept().is_ok() {
        accepted_any.store(true, Ordering::Relaxed);
    }
    assert!(
        !accepted_any.load(Ordering::Relaxed),
        "default SSRF guardrail must not open a host socket to {host_ip}"
    );

    // 3. Explicit `--egress-uplink-deny` always wins over `--egress-uplink-allow`.
    {
        let mut w = Worker::start(
            "rvisor-worker-net-uplink-explicit-deny",
            Some(NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                egress_uplink_allow: vec![host_cidr],
                egress_uplink_deny: vec![host_cidr],
                ..NetConfig::default()
            }),
        );
        let spec = put_spec(&w.blob_dir(), &["refused4", &host_ip_str, &blocked_port]);
        let job = JobId::new(15, 1);
        let cp = w.cp();
        cp.spawn(job, SpawnSource::ColdBoot { spec }, SpawnMode::Clone);
        assert!(matches!(cp.ready(job), ReadyOutcome::Ready { .. }));
        assert_exit_ok(
            &cp.exit_of(job),
            "--egress-uplink-deny must override --egress-uplink-allow",
        );
    }
    assert!(
        blocked_listener.accept().is_err(),
        "--egress-uplink-deny must not open a host socket to {host_ip}"
    );
}

struct HostEchoServer {
    port: u16,
    accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HostEchoServer {
    fn start(host_ip: Ipv4Addr) -> Self {
        let listener = TcpListener::bind((host_ip, 0)).expect("bind host TCP echo");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let accepted_bg = std::sync::Arc::clone(&accepted);
        let stop_bg = std::sync::Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        accepted_bg.fetch_add(1, Ordering::Relaxed);
                        conn.set_nonblocking(false).unwrap();
                        conn.set_read_timeout(Some(WAIT_TIMEOUT)).unwrap();
                        conn.set_write_timeout(Some(WAIT_TIMEOUT)).unwrap();
                        let mut buf = [0u8; 64];
                        for _ in 0..4 {
                            if conn.read_exact(&mut buf).is_err() {
                                break;
                            }
                            if conn.write_all(&buf).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept host TCP echo: {e}"),
                }
            }
        });
        Self {
            port,
            accepted,
            stop,
            thread: Some(thread),
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Relaxed)
    }

    fn stop(mut self) -> usize {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.join().expect("host TCP echo thread");
        }
        self.accepted.load(Ordering::Relaxed)
    }
}

impl Drop for HostEchoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[test]
fn two_sandboxes_enforce_distinct_per_job_net_policies_on_one_worker() {
    use rvisor_blob::ColdBootOptions;
    use rvisor_worker_switch::{CidrProto, CidrRule, NetPolicySpec, PortRange, RuleAction};

    let _serial = serial();
    let Some(host_ip) = host_non_loopback_ipv4() else {
        eprintln!("skipping two-policy E2E: host has no non-loopback IPv4 address");
        return;
    };
    let host_ip_str = host_ip.to_string();
    let host_cidr = IpCidr::v4(host_ip, 32);

    let server_a = HostEchoServer::start(host_ip);
    let server_b = HostEchoServer::start(host_ip);
    let port_a = server_a.port;
    let port_b = server_b.port;
    assert_ne!(port_a, port_b);
    let port_a_str = port_a.to_string();
    let port_b_str = port_b.to_string();

    let policy_for_port = |port: u16| {
        NetPolicySpec {
            default_action: RuleAction::Deny,
            allow_http_host_on_port_80: false,
            cidr_rules: vec![CidrRule {
                cidr: host_cidr,
                proto: CidrProto::Tcp,
                action: RuleAction::Allow,
                ports: PortRange { lo: port, hi: port },
            }],
            domain_rules: Vec::new(),
        }
        .encode()
        .expect("encode NetPolicySpec")
    };
    let policy_a = policy_for_port(port_a);
    let policy_b = policy_for_port(port_b);

    {
        let mut w = Worker::start(
            "rvisor-worker-net-two-policy",
            Some(NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                egress_uplink_allow: vec![host_cidr],
                ..NetConfig::default()
            }),
        );
        let blob_dir = w.blob_dir();
        let spec_a = put_spec_with_options(
            &blob_dir,
            &[
                "policy-check4",
                &host_ip_str,
                &port_a_str,
                &host_ip_str,
                &port_b_str,
            ],
            ColdBootOptions {
                net_policy: Some(policy_a),
                ..ColdBootOptions::default()
            },
        );
        let spec_b = put_spec_with_options(
            &blob_dir,
            &[
                "policy-check4",
                &host_ip_str,
                &port_b_str,
                &host_ip_str,
                &port_a_str,
            ],
            ColdBootOptions {
                net_policy: Some(policy_b),
                ..ColdBootOptions::default()
            },
        );
        let spec_c = put_spec(
            &blob_dir,
            &["dial4-both", &host_ip_str, &port_a_str, &port_b_str],
        );
        let spec_bad = put_spec_with_options(
            &blob_dir,
            &["dial4-both", &host_ip_str, &port_a_str, &port_b_str],
            ColdBootOptions {
                net_policy: Some(b"BAD!".to_vec()),
                ..ColdBootOptions::default()
            },
        );

        let (job_a, job_b, job_c, job_bad) = (
            JobId::new(16, 1),
            JobId::new(16, 2),
            JobId::new(16, 3),
            JobId::new(16, 4),
        );
        let cp = w.cp();

        // 1. Two live sandboxes on the same worker concurrently enforce distinct per-job policies:
        //    sandbox A reaches port_a and is dropped on port_b; sandbox B reaches port_b and is
        //    dropped on port_a.
        cp.spawn(
            job_a,
            SpawnSource::ColdBoot { spec: spec_a },
            SpawnMode::Clone,
        );
        cp.spawn(
            job_b,
            SpawnSource::ColdBoot { spec: spec_b },
            SpawnMode::Clone,
        );
        assert!(matches!(cp.ready(job_a), ReadyOutcome::Ready { .. }));
        assert!(matches!(cp.ready(job_b), ReadyOutcome::Ready { .. }));
        assert_exit_ok(
            &cp.exit_of(job_a),
            "sandbox A (policy_a: allow port_a, deny port_b)",
        );
        assert_exit_ok(
            &cp.exit_of(job_b),
            "sandbox B (policy_b: allow port_b, deny port_a)",
        );
        assert_eq!(
            server_a.accepted(),
            1,
            "only sandbox A may connect to listener A"
        );
        assert_eq!(
            server_b.accepted(),
            1,
            "only sandbox B may connect to listener B"
        );

        // 2. Sandbox C with net_policy: None on the same worker inherits the worker-wide default
        //    policy and reaches both listeners.
        cp.spawn(
            job_c,
            SpawnSource::ColdBoot { spec: spec_c },
            SpawnMode::Clone,
        );
        assert!(matches!(cp.ready(job_c), ReadyOutcome::Ready { .. }));
        assert_exit_ok(
            &cp.exit_of(job_c),
            "sandbox C (net_policy: None) must inherit worker-wide default policy",
        );
        assert_eq!(
            server_a.accepted(),
            2,
            "sandbox C must reach listener A under worker default policy"
        );
        assert_eq!(
            server_b.accepted(),
            2,
            "sandbox C must reach listener B under worker default policy"
        );

        // 3. Invalid per-job net_policy bytes fail closed at startup without falling back to the
        //    worker-wide default policy or opening any connection.
        cp.spawn(
            job_bad,
            SpawnSource::ColdBoot { spec: spec_bad },
            SpawnMode::Clone,
        );
        let ReadyOutcome::Failed { message, .. } = cp.ready(job_bad) else {
            panic!("invalid net_policy must fail startup rather than fall back to worker default");
        };
        assert!(
            message.contains("invalid network policy"),
            "expected invalid network policy failure, got: {message}"
        );

        assert_eq!(
            w.leftover_nic_sockets(),
            Vec::<PathBuf>::new(),
            "no leftover .nic sockets after all jobs finish or fail"
        );
    }

    assert_eq!(
        server_a.stop(),
        2,
        "listener A must accept exactly 2 connections (sandbox A + sandbox C)"
    );
    assert_eq!(
        server_b.stop(),
        2,
        "listener B must accept exactly 2 connections (sandbox B + sandbox C)"
    );
}

fn create_to_ready(w: &mut Worker, spec: BlobId, job_id: JobId) -> Duration {
    let cp = w.cp();
    let start = Instant::now();
    cp.spawn(job_id, SpawnSource::ColdBoot { spec }, SpawnMode::Clone);
    assert!(matches!(cp.ready(job_id), ReadyOutcome::Ready { .. }));
    let took = start.elapsed();
    assert_exit_ok(&cp.exit_of(job_id), "bench guest");
    took
}

fn percentile_ms(sorted: &[Duration], pct: usize) -> f64 {
    let i = (sorted.len() * pct / 100).min(sorted.len() - 1);
    sorted[i].as_secs_f64() * 1e3
}

/// Per-job `nic_attach` -> `nic_attached` from an `RVISOR_STAGE_TRACE` file, in microseconds.
fn attach_stage_us(trace: &Path, shard: u16) -> Vec<f64> {
    let text = fs::read_to_string(trace).unwrap_or_default();
    let mut start = std::collections::HashMap::new();
    let mut took = Vec::new();
    for line in text.lines() {
        let mut f = line.split(' ');
        let (Some(stage), Some(job), Some(ns)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if !job.parse::<JobId>().is_ok_and(|id| id.shard == shard) {
            continue;
        }
        let ns: u64 = ns.parse().unwrap_or(0);
        match stage {
            "nic_attach" => {
                start.insert(job.to_owned(), ns);
            }
            "nic_attached" => {
                if let Some(s) = start.remove(job) {
                    took.push(ns.saturating_sub(s) as f64 / 1e3);
                }
            }
            _ => {}
        }
    }
    took.sort_by(f64::total_cmp);
    took
}

/// `RVISOR_STAGE_TRACE=<file> cargo test --release -p rvisor-warden --test worker_net -- --ignored --nocapture bench`
/// (without `RVISOR_STAGE_TRACE` the attach-stage line is skipped).
#[test]
#[ignore = "benchmark: create to Ready with and without the NIC attach, interleaved"]
fn bench_create_to_ready_with_and_without_nic() {
    let _serial = serial();
    const N: u64 = 100;
    const TRIALS: u64 = 3;
    let mut plain = Worker::start("rvisor-worker-net-bench-plain", None);
    let mut net = Worker::start("rvisor-worker-net-bench-nic", Some(NetConfig::default()));
    let plain_spec = put_spec(&plain.blob_dir(), &["exit"]);
    let net_spec = put_spec(&net.blob_dir(), &["exit"]);
    for trial in 0..TRIALS {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for i in 0..N {
            let seq = trial * N + i + 1;
            a.push(create_to_ready(&mut plain, plain_spec, JobId::new(9, seq)));
            b.push(create_to_ready(&mut net, net_spec, JobId::new(10, seq)));
        }
        a.sort();
        b.sort();
        for (label, v) in [("no NIC", &a), ("NIC   ", &b)] {
            println!(
                "trial {trial} {label}: create->Ready p50 {:.2} ms p90 {:.2} ms p99 {:.2} ms (n={N})",
                percentile_ms(v, 50),
                percentile_ms(v, 90),
                percentile_ms(v, 99),
            );
        }
    }
    if let Some(trace) = std::env::var_os("RVISOR_STAGE_TRACE") {
        let us = attach_stage_us(Path::new(&trace), 10);
        if !us.is_empty() {
            let at = |pct: usize| us[(us.len() * pct / 100).min(us.len() - 1)];
            println!(
                "worker NIC attach stage (connect, send NIC, register): p50 {:.0} us p90 {:.0} us p99 {:.0} us (n={})",
                at(50),
                at(90),
                at(99),
                us.len()
            );
        }
    }
}

const IMPOSTOR_ENV: &str = "RVISOR_WORKER_NET_IMPOSTOR_SOCKET";

/// Not a test on its own: re-executed by `the_warden_takes_a_nic_only_from_its_parent` as a
/// second process that offers the warden a NIC of its own and reports whether it was taken.
#[test]
fn nic_impostor_helper() {
    let Some(path) = std::env::var_os(IMPOSTOR_ENV) else {
        return;
    };
    let mut sock = UnixStream::connect(&path).expect("impostor connect");
    let _port = SharedMemNicPort::send_to_peer_default(&sock).expect("impostor send NIC");
    println!("IMPOSTOR_SENT");
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    // A warden that drops the connection unread resets it; one that took the NIC keeps it open.
    match sock.read(&mut [0u8; 8]) {
        Ok(0) => println!("IMPOSTOR_REJECTED"),
        Err(e) if e.kind() == ErrorKind::ConnectionReset => println!("IMPOSTOR_REJECTED"),
        other => println!("IMPOSTOR_TAKEN {other:?}"),
    }
}

#[test]
fn the_warden_takes_a_nic_only_from_its_parent() {
    let _serial = serial();
    let tmp = TempDir::new("rvisor-worker-net-impostor");
    let blob_dir = tmp.0.join("blobs");
    let spec = put_spec(&blob_dir, &["serve", PORT]);
    let (control, nic) = (tmp.0.join("w.sock"), tmp.0.join("w.nic"));
    let mut warden = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&control)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--exit-journal")
            .arg(tmp.0.join("w.exit"))
            .arg("--nic-socket")
            .arg(&nic)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn rvisor-warden"),
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut conn = loop {
        match UnixStream::connect(&control) {
            Ok(s) => break s,
            Err(e) => {
                assert!(Instant::now() < deadline, "warden never bound: {e}");
                thread::sleep(Duration::from_millis(5));
            }
        }
    };
    conn.set_read_timeout(Some(WAIT_TIMEOUT)).unwrap();

    let mut impostor = ChildGuard(Some(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "nic_impostor_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(IMPOSTOR_ENV, &nic)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn impostor"),
    ));
    let mut out = std::io::BufReader::new(impostor.0.as_mut().unwrap().stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("IMPOSTOR_SENT") {
        line.clear();
        assert!(
            std::io::BufRead::read_line(&mut out, &mut line).unwrap() > 0,
            "impostor ended before offering its NIC"
        );
    }

    let worker_side = UnixStream::connect(&nic).expect("connect NIC socket");
    let _port = SharedMemNicPort::send_to_peer_default(&worker_side).expect("send NIC");
    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(12, 1),
        worker_id: 41,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: spec,
        lease_deadline_ms: 60_000,
    });
    conn.write_all(&start.encode_frame(1).unwrap()).unwrap();
    loop {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        conn.read_exact(&mut hdr).expect("warden reply");
        let h = FrameHeader::decode(&hdr).unwrap();
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        conn.read_exact(&mut frame[FrameHeader::WIRE_LEN..])
            .unwrap();
        match WardenControlMessage::decode_frame(&frame).unwrap().1 {
            WardenControlMessage::Ready => break,
            WardenControlMessage::Error { message, .. } => panic!("start failed: {message}"),
            _ => {}
        }
    }

    let mut verdict = String::new();
    while !verdict.contains("IMPOSTOR_") || verdict.contains("IMPOSTOR_SENT") {
        verdict.clear();
        assert!(std::io::BufRead::read_line(&mut out, &mut verdict).unwrap() > 0);
    }
    assert!(
        verdict.contains("IMPOSTOR_REJECTED"),
        "the warden took a NIC from a process that is not its parent: {verdict}"
    );
    drop(warden.0.take().map(|mut c| {
        let _ = c.kill();
        c.wait()
    }));
}

#[derive(Clone)]
struct LocationRecord {
    job_id: JobId,
    worker_id: u64,
    tunnel_addr: String,
    region_id: u16,
    epoch: u64,
    tenant_id: u64,
    environment_id: u32,
    network_id: u64,
    mesh_ids: Vec<u64>,
}

#[derive(Clone)]
struct AliasEntry {
    tenant_id: u64,
    job_id: JobId,
}

#[derive(Default)]
struct InternalApiState {
    locations: HashMap<JobId, LocationRecord>,
    aliases: HashMap<(u64, String), AliasEntry>,
}

struct InternalApiStats {
    location_fetches: AtomicU64,
    alias_fetches: AtomicU64,
    unauthorized_requests: AtomicU64,
}

impl InternalApiStats {
    fn new() -> Self {
        Self {
            location_fetches: AtomicU64::new(0),
            alias_fetches: AtomicU64::new(0),
            unauthorized_requests: AtomicU64::new(0),
        }
    }
}

/// Minimal pure-std HTTP/1.1 stand-in for `rvisor-infra-api`'s internal location and alias
/// lookup endpoints (`/v1/internal/locations/<job_id>` and `/v1/internal/aliases`).
struct InternalApiServer {
    addr: SocketAddr,
    state: Arc<Mutex<InternalApiState>>,
    stats: Arc<InternalApiStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl InternalApiServer {
    fn start(bearer_token: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind internal API test server");
        let addr = listener.local_addr().expect("internal API local_addr");
        let state = Arc::new(Mutex::new(InternalApiState::default()));
        let stats = Arc::new(InternalApiStats::new());
        let stop = Arc::new(AtomicBool::new(false));

        let expected_auth = format!("Bearer {bearer_token}");
        let state_bg = Arc::clone(&state);
        let stats_bg = Arc::clone(&stats);
        let stop_bg = Arc::clone(&stop);

        let thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else {
                    break;
                };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                handle_internal_api_conn(stream, &expected_auth, &state_bg, &stats_bg);
            }
        });

        Self {
            addr,
            state,
            stats,
            stop,
            thread: Some(thread),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn register_location(
        &self,
        job_id: JobId,
        worker_id: u64,
        tunnel_addr: &str,
        tenant_id: u64,
        environment_id: u32,
        mesh_ids: [u64; 4],
    ) {
        let network_id = job_id
            .private_network_id()
            .expect("job_id must have a private_network_id");
        let rec = LocationRecord {
            job_id,
            worker_id,
            tunnel_addr: tunnel_addr.to_owned(),
            region_id: 0,
            epoch: 1,
            tenant_id,
            environment_id,
            network_id,
            mesh_ids: mesh_ids.into_iter().filter(|&id| id != 0).collect(),
        };
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locations
            .insert(job_id, rec);
    }

    fn register_alias(&self, network_id: u64, alias: &str, tenant_id: u64, job_id: JobId) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .aliases
            .insert(
                (network_id, alias.to_ascii_lowercase()),
                AliasEntry { tenant_id, job_id },
            );
    }

    fn location_fetches(&self) -> u64 {
        self.stats.location_fetches.load(Ordering::Acquire)
    }

    fn alias_fetches(&self) -> u64 {
        self.stats.alias_fetches.load(Ordering::Acquire)
    }

    fn unauthorized_requests(&self) -> u64 {
        self.stats.unauthorized_requests.load(Ordering::Acquire)
    }
}

impl Drop for InternalApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn write_json_response(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn handle_internal_api_conn(
    mut stream: TcpStream,
    expected_auth: &str,
    state: &Mutex<InternalApiState>,
    stats: &InternalApiStats,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut req_buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        if req_buf.len() >= 8192 {
            write_json_response(&mut stream, 400, "Bad Request", r#"{"error":"too_large"}"#);
            return;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                req_buf.extend_from_slice(&chunk[..n]);
                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }

    let Ok(req_text) = std::str::from_utf8(&req_buf) else {
        write_json_response(&mut stream, 400, "Bad Request", r#"{"error":"bad_utf8"}"#);
        return;
    };
    let mut lines = req_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        write_json_response(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"bad_request"}"#,
        );
        return;
    };

    let mut auth_ok = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("authorization")
            && val.trim() == expected_auth
        {
            auth_ok = true;
        }
    }

    if !auth_ok {
        stats.unauthorized_requests.fetch_add(1, Ordering::AcqRel);
        write_json_response(
            &mut stream,
            401,
            "Unauthorized",
            r#"{"error":"unauthorized"}"#,
        );
        return;
    }

    if method != "GET" {
        write_json_response(
            &mut stream,
            405,
            "Method Not Allowed",
            r#"{"error":"method_not_allowed"}"#,
        );
        return;
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    if let Some(raw_job_id) = path.strip_prefix("/v1/internal/locations/") {
        stats.location_fetches.fetch_add(1, Ordering::AcqRel);
        let Ok(job_id) = JobId::from_str(raw_job_id) else {
            write_json_response(&mut stream, 400, "Bad Request", r#"{"error":"bad_job_id"}"#);
            return;
        };
        let rec = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locations
            .get(&job_id)
            .cloned();
        if let Some(rec) = rec {
            let meshes = rec
                .mesh_ids
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let body = format!(
                r#"{{"job_id":"{}","worker_id":{},"tunnel_addr":"{}","region_id":{},"epoch":{},"tenant_id":{},"environment_id":{},"network_id":{},"mesh_ids":[{}]}}"#,
                rec.job_id,
                rec.worker_id,
                rec.tunnel_addr,
                rec.region_id,
                rec.epoch,
                rec.tenant_id,
                rec.environment_id,
                rec.network_id,
                meshes,
            );
            write_json_response(&mut stream, 200, "OK", &body);
        } else {
            write_json_response(&mut stream, 404, "Not Found", r#"{"error":"not_found"}"#);
        }
        return;
    }

    if path == "/v1/internal/aliases" {
        stats.alias_fetches.fetch_add(1, Ordering::AcqRel);
        let mut network_id: Option<u64> = None;
        let mut alias: Option<String> = None;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "network_id" => network_id = v.parse().ok(),
                    "alias" => alias = Some(v.to_ascii_lowercase()),
                    _ => {}
                }
            }
        }
        let (Some(network_id), Some(alias)) = (network_id, alias) else {
            write_json_response(&mut stream, 400, "Bad Request", r#"{"error":"bad_query"}"#);
            return;
        };
        let entry = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .aliases
            .get(&(network_id, alias.clone()))
            .cloned();
        if let Some(entry) = entry {
            let body = format!(
                r#"{{"network_id":{network_id},"alias":"{alias}","tenant_id":{},"job_id":"{}"}}"#,
                entry.tenant_id, entry.job_id,
            );
            write_json_response(&mut stream, 200, "OK", &body);
        } else {
            write_json_response(&mut stream, 404, "Not Found", r#"{"error":"not_found"}"#);
        }
        return;
    }

    write_json_response(&mut stream, 404, "Not Found", r#"{"error":"not_found"}"#);
}

#[test]
fn two_workers_real_wardens_resolve_cold_alias_and_talk_tcp_across_tunnel() {
    let _serial = serial();
    const TOKEN: &str = "rvisor-warden-two-worker-cross-host-token";
    const TUNNEL_KEY: [u8; 32] = [0x42; 32];

    let key_dir = TempDir::new("rvisor-worker-net-two-worker-key");
    let key_file = key_dir.0.join("api.key");
    fs::write(&key_file, format!("{TOKEN}\n")).expect("write API key file");

    let api = InternalApiServer::start(TOKEN);
    let make_net_cfg = || NetConfig {
        api_addr: Some(api.addr()),
        api_key_file: Some(key_file.clone()),
        ..NetConfig::default()
    };

    let mut worker_a = Worker::start_with(
        "rvisor-worker-net-two-a",
        Some(make_net_cfg()),
        0,
        1,
        TUNNEL_KEY,
    );
    let mut worker_b = Worker::start_with(
        "rvisor-worker-net-two-b",
        Some(make_net_cfg()),
        0,
        2,
        TUNNEL_KEY,
    );
    assert!(
        !worker_a.tunnel_addr().is_empty() && !worker_b.tunnel_addr().is_empty(),
        "both workers must report bound UDP tunnel addresses"
    );

    let (server, client) = (JobId::new(21, 1), JobId::new(21, 2));
    api.register_location(server, 2, worker_b.tunnel_addr(), 1, 0, MESH);
    api.register_location(client, 1, worker_a.tunnel_addr(), 1, 0, MESH);
    api.register_alias(MESH[0], "peer", 1, server);

    let server_spec = put_spec(&worker_b.blob_dir(), &["serve", PORT]);
    let client_spec = put_spec(
        &worker_a.blob_dir(),
        &["dial", "peer.rvisor.internal", PORT],
    );

    worker_b.cp().spawn_in(
        1,
        0,
        MESH,
        server,
        SpawnSource::ColdBoot { spec: server_spec },
        SpawnMode::Clone,
    );
    assert!(matches!(
        worker_b.cp().ready(server),
        ReadyOutcome::Ready { .. }
    ));

    worker_a.cp().spawn_in(
        1,
        0,
        MESH,
        client,
        SpawnSource::ColdBoot { spec: client_spec },
        SpawnMode::Clone,
    );
    assert!(matches!(
        worker_a.cp().ready(client),
        ReadyOutcome::Ready { .. }
    ));

    let client_exit = worker_a.cp().exit_of(client);
    let server_exit = worker_b.cp().exit_of(server);
    assert_exit_ok(
        &client_exit,
        &format!(
            "cross-worker client (server exited with {})",
            server_exit.exit_code
        ),
    );
    assert_exit_ok(&server_exit, "cross-worker server");

    assert!(
        api.location_fetches() >= 1,
        "expected at least 1 authorized location fetch, got {}",
        api.location_fetches()
    );
    assert!(
        api.alias_fetches() >= 1,
        "expected at least 1 authorized alias fetch, got {}",
        api.alias_fetches()
    );
    assert_eq!(
        api.unauthorized_requests(),
        0,
        "every worker HTTP request must carry the valid bearer token"
    );
    assert_eq!(worker_a.leftover_nic_sockets(), Vec::<PathBuf>::new());
    assert_eq!(worker_b.leftover_nic_sockets(), Vec::<PathBuf>::new());
}

#[test]
fn two_workers_real_wardens_isolate_unshared_mesh_and_other_tenant_across_tunnel() {
    let _serial = serial();
    const TOKEN: &str = "rvisor-warden-two-worker-isolation-token";
    const TUNNEL_KEY: [u8; 32] = [0x43; 32];

    let key_dir = TempDir::new("rvisor-worker-net-two-worker-iso-key");
    let key_file = key_dir.0.join("api.key");
    fs::write(&key_file, format!("{TOKEN}\n")).expect("write API key file");

    let api = InternalApiServer::start(TOKEN);
    let make_net_cfg = || NetConfig {
        api_addr: Some(api.addr()),
        api_key_file: Some(key_file.clone()),
        ..NetConfig::default()
    };

    let mut worker_a = Worker::start_with(
        "rvisor-worker-net-iso-a",
        Some(make_net_cfg()),
        0,
        1,
        TUNNEL_KEY,
    );
    let mut worker_b = Worker::start_with(
        "rvisor-worker-net-iso-b",
        Some(make_net_cfg()),
        0,
        2,
        TUNNEL_KEY,
    );
    assert!(
        !worker_a.tunnel_addr().is_empty() && !worker_b.tunnel_addr().is_empty(),
        "both workers must report bound UDP tunnel addresses"
    );

    let server = JobId::new(22, 1);
    let no_mesh_client = JobId::new(22, 2);
    let no_mesh_prober = JobId::new(22, 3);
    let other_tenant_client = JobId::new(22, 4);
    let other_tenant_prober = JobId::new(22, 5);

    api.register_location(server, 2, worker_b.tunnel_addr(), 1, 0, MESH);
    api.register_location(no_mesh_client, 1, worker_a.tunnel_addr(), 1, 0, NO_MESH);
    api.register_location(no_mesh_prober, 1, worker_a.tunnel_addr(), 1, 0, NO_MESH);
    api.register_location(other_tenant_client, 1, worker_a.tunnel_addr(), 2, 0, MESH);
    api.register_location(other_tenant_prober, 1, worker_a.tunnel_addr(), 2, 0, MESH);
    api.register_alias(MESH[0], "peer", 1, server);

    let server_ip = AddressConfig::default().sandbox_ipv6(server).to_string();
    let serve_spec = put_spec(&worker_b.blob_dir(), &["serve", PORT]);
    let dial_alias_spec = put_spec(
        &worker_a.blob_dir(),
        &["dial", "peer.rvisor.internal", PORT],
    );
    let probe_ip_spec = put_spec(&worker_a.blob_dir(), &["unreachable", &server_ip, PORT]);

    worker_b.cp().spawn_in(
        1,
        0,
        MESH,
        server,
        SpawnSource::ColdBoot { spec: serve_spec },
        SpawnMode::Clone,
    );
    assert!(matches!(
        worker_b.cp().ready(server),
        ReadyOutcome::Ready { .. }
    ));

    // Client 1: same tenant (1), no shared mesh -> NXDOMAIN on alias and unreachable on direct IPv6.
    worker_a.cp().spawn_in(
        1,
        0,
        NO_MESH,
        no_mesh_client,
        SpawnSource::ColdBoot {
            spec: dial_alias_spec,
        },
        SpawnMode::Clone,
    );
    assert!(matches!(
        worker_a.cp().ready(no_mesh_client),
        ReadyOutcome::Ready { .. }
    ));
    assert_no_such_name(
        &worker_a.cp().exit_of(no_mesh_client),
        "same-tenant sandbox without shared mesh must get NXDOMAIN for peer.rvisor.internal",
    );

    worker_a.cp().spawn_in(
        1,
        0,
        NO_MESH,
        no_mesh_prober,
        SpawnSource::ColdBoot {
            spec: probe_ip_spec,
        },
        SpawnMode::Clone,
    );
    assert!(matches!(
        worker_a.cp().ready(no_mesh_prober),
        ReadyOutcome::Ready { .. }
    ));
    assert_exit_ok(
        &worker_a.cp().exit_of(no_mesh_prober),
        "same-tenant sandbox without shared mesh must not reach server IPv6 across tunnel",
    );

    // Client 2: other tenant (2), same mesh id -> NXDOMAIN on alias and unreachable on direct IPv6.
    worker_a.cp().spawn_in(
        2,
        0,
        MESH,
        other_tenant_client,
        SpawnSource::ColdBoot {
            spec: dial_alias_spec,
        },
        SpawnMode::Clone,
    );
    assert!(matches!(
        worker_a.cp().ready(other_tenant_client),
        ReadyOutcome::Ready { .. }
    ));
    assert_no_such_name(
        &worker_a.cp().exit_of(other_tenant_client),
        "other-tenant sandbox on same mesh id must get NXDOMAIN for peer.rvisor.internal",
    );

    worker_a.cp().spawn_in(
        2,
        0,
        MESH,
        other_tenant_prober,
        SpawnSource::ColdBoot {
            spec: probe_ip_spec,
        },
        SpawnMode::Clone,
    );
    assert!(matches!(
        worker_a.cp().ready(other_tenant_prober),
        ReadyOutcome::Ready { .. }
    ));
    assert_exit_ok(
        &worker_a.cp().exit_of(other_tenant_prober),
        "other-tenant sandbox must not reach server IPv6 across tunnel",
    );

    assert!(
        api.alias_fetches() >= 1,
        "expected at least 1 authorized alias fetch, got {}",
        api.alias_fetches()
    );
    assert!(
        api.location_fetches() >= 1,
        "expected at least 1 authorized location fetch, got {}",
        api.location_fetches()
    );
    assert_eq!(
        api.unauthorized_requests(),
        0,
        "every worker HTTP request must carry the valid bearer token"
    );

    worker_b.cp().terminate(server);
    worker_b.cp().exit_of(server);
    assert_eq!(worker_a.leftover_nic_sockets(), Vec::<PathBuf>::new());
    assert_eq!(worker_b.leftover_nic_sockets(), Vec::<PathBuf>::new());
}
