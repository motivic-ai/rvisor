#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! End-to-end 4-layer live Linux x86-64 guest networking integration tests.
//!
//! Exercises the exact production rvisor network stack end-to-end with real
//! `#![no_main]` musl-static x86-64 guest ELF binaries executing on real
//! `SeccompTrapPlatform`, `PtracePlatform`, and (when `/dev/kvm` is available)
//! `KvmPlatform`:
//!
//! 1. Guest musl-static ELF (`socket`, `setsockopt(TCP_NODELAY)`, `connect`,
//!    `getsockname`, `getpeername`, `epoll_create1`/`epoll_ctl`/`epoll_pwait`,
//!    `fcntl(O_NONBLOCK)`, `write`, `read`, `open("/proc/net/tcp")`, `close`)
//! 2. `rvisor-kernel-sys` (`load_static_elf64` + `run_task_loop_with_services`
//!    with `Vfs` + `FdTable` + `fs_ctx` + `Arc<NetSubsystem>` + `/proc/net`)
//! 3. `rvisor-kernel-net` (`NetSubsystem` with `100.64.0.2` + `EgressPortBlock`
//!    NAT `203.0.113.10:1024..1087`)
//! 4. `rvisor-worker-switch` (`WardenShmNicPump` over `rvisor-ring` memfd +
//!    eventfd -> `SharedMemNicPort` -> `Switch` -> `UdpTunnelTransport` 48 B
//!    `RVTN` v2 + HMAC-SHA256 over real loopback UDP)
//! 5. `rvisor-infra-edge` (`EdgeUdpNode` blocking RX -> `EdgeRouter` -> external
//!    Internet peer UDP socket -> external peer `NetStack` `198.51.100.10:9090`
//!    TCP echo server)

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr as StdSocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::port_blocks::{
    AllocatorPortBlockLookup, PoolConfig, PoolId, PortBlockAllocator,
};
use rvisor_infra_edge::router::{
    DEFAULT_UDP_SOCKET_BUF_BYTES, EdgeRouter, EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory,
    LookupResult, SandboxLocation, configure_udp_socket_buffers,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::x86_64::{Regs as X86_64Regs, syscall as x86_sys};
use rvisor_kernel_core::{Platform, PlatformError, VcpuConfig, VcpuId, host, init_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    FdTable, FileKind, FileOpContext, FileOps, MemFs, MountFlags, OpenFlags, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_net::abi::{AF_INET, IPPROTO_TCP, SandboxEpoch};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_LOCAL_IPV4, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId,
    SandboxId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::nat::EgressPortBlock;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{
    CapturedFrame, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS,
    NIC_FLAG_GSO, NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NicFrameMeta as NetNicMeta, VecTxSink,
};
use rvisor_kernel_platform::{
    BackingRegistry, KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapPlatform,
};
use rvisor_kernel_sys::{
    ElfLoadSpec, RunLoopHooks, RunLoopServices, SyscallArgs, TaskControl, TaskExit,
    load_static_elf64, run_task_loop_with_services,
};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker_switch::{
    AliasDirectory, EgressBlock, EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory,
    IpCidr, LocationEntry, LocationLookup, ManualClock, MockUpstreamResolver, MonotonicClock,
    NicPort, RateLimits, SandboxRegistration, SharedMemNicPort, ShmNicError, Switch, SwitchConfig,
    UdpTunnelTransport, UpstreamResolver, WardenNicDriver, WardenNicPumpConfig, WardenShmNicPump,
};

const GUEST_TIMEOUT: Duration = Duration::from_secs(15);
const COMPILE_TIMEOUT: Duration = Duration::from_secs(30);
const PEER_PORT: u16 = 9090;
const LINUX_TCP_NODELAY: i32 = 1;
const FOUR_LAYER_PASS_MARKER: &[u8] = b"RVISOR_4LAYER_GUEST_PASS\n";
const LOOPBACK_PASS_MARKER: &[u8] = b"RVISOR_LOOPBACK_GUEST_PASS\n";

// Compile-time check that `rvisor-kernel-net` and `rvisor-ring` NIC metadata flag bits match 1:1.
const _: () = {
    assert!(NIC_FLAG_TX_CSUM == rvisor_ring::NIC_FLAG_TX_CSUM);
    assert!(NIC_FLAG_RX_CSUM == rvisor_ring::NIC_FLAG_RX_CSUM);
    assert!(NIC_FLAG_GSO == rvisor_ring::NIC_FLAG_GSO);
    assert!(NIC_FLAG_DEDICATED_INGRESS == rvisor_ring::NIC_FLAG_DEDICATED_INGRESS);
    assert!(NIC_FLAG_EGRESS == rvisor_ring::NIC_FLAG_EGRESS);
    assert!(NIC_FLAG_CONTROL_ENDPOINT == rvisor_ring::NIC_FLAG_CONTROL_ENDPOINT);
};

// ============================================================================
// Process-wide LinuxHost + Platforms sharing a single BackingRegistry
// ============================================================================

struct X86HostState {
    host: &'static LinuxHost,
    systrap: Arc<SeccompTrapPlatform>,
    ptrace: Arc<PtracePlatform>,
    kvm: Option<Arc<KvmPlatform>>,
}

fn host_state() -> &'static X86HostState {
    static STATE: OnceLock<X86HostState> = OnceLock::new();
    STATE.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        let systrap = Arc::new(
            SeccompTrapPlatform::with_registry(Arc::clone(&registry))
                .expect("SeccompTrapPlatform::with_registry"),
        );
        let ptrace = Arc::new(
            PtracePlatform::with_registry(Arc::clone(&registry))
                .expect("PtracePlatform::with_registry"),
        );
        let kvm = match KvmPlatform::with_registry(Arc::clone(&registry)) {
            Ok(p) => Some(Arc::new(p)),
            Err(PlatformError::Unsupported) => None,
            Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
        };
        X86HostState {
            host,
            systrap,
            ptrace,
            kvm,
        }
    })
}

fn next_vcpu_id() -> VcpuId {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    VcpuId(NEXT.fetch_add(1, Ordering::Relaxed))
}

fn next_job_seq() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(4001);
    NEXT.fetch_add(1, Ordering::Relaxed)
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
// Reusable `WardenNicDriver` backed by `Arc<NetSubsystem>`
// ============================================================================

#[inline]
const fn ring_meta_to_net(m: RingNicMeta) -> NetNicMeta {
    NetNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

#[inline]
const fn net_meta_to_ring(m: NetNicMeta) -> RingNicMeta {
    RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

/// Production-shaped [`WardenNicDriver`] bridging [`NetSubsystem`] to
/// [`WardenShmNicPump`] with FIFO backpressure retention so zero TX frames are
/// ever dropped on `RingFull`.
struct NetSubsystemNicDriver {
    net: Arc<NetSubsystem>,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
}

impl NetSubsystemNicDriver {
    fn new(net: Arc<NetSubsystem>) -> Self {
        Self {
            net,
            pending_tx: Mutex::new(VecDeque::new()),
        }
    }
}

impl WardenNicDriver for NetSubsystemNicDriver {
    fn process_rx_batch(&self, frames: &[(RingNicMeta, &[u8])]) {
        if frames.is_empty() {
            return;
        }
        const STACK_CAP: usize = 64;
        if frames.len() <= STACK_CAP {
            let mut stack_batch = [(NetNicMeta::new(0, 0, 0), &[][..]); STACK_CAP];
            for (dst, &(meta, bytes)) in stack_batch.iter_mut().zip(frames.iter()) {
                *dst = (ring_meta_to_net(meta), bytes);
            }
            let _ = self.net.process_nic_rx(&stack_batch[..frames.len()]);
        } else {
            let heap_batch: Vec<(NetNicMeta, &[u8])> = frames
                .iter()
                .map(|&(meta, bytes)| (ring_meta_to_net(meta), bytes))
                .collect();
            let _ = self.net.process_nic_rx(&heap_batch);
        }
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingNicMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut sink = VecTxSink::new();
        let _ = self.net.drain_nic_tx(&mut sink);

        let mut pending = self.pending_tx.lock().unwrap_or_else(|e| e.into_inner());
        pending.extend(sink.frames);

        let mut emitted = 0usize;
        while let Some(frame) = pending.pop_front() {
            let meta = net_meta_to_ring(frame.meta);
            match emit(meta, &frame.bytes) {
                Ok(()) => emitted += 1,
                Err(_) => {
                    pending.push_front(frame);
                    break;
                }
            }
        }
        emitted
    }

    fn poll_timers(&self) {
        self.net.poll_timers();
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

// ============================================================================
// RAII Guards: TempDir, Child, Watchdog, Switch Pump, Peer Echo, Loopback Timer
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
                "timed out after {timeout:?} waiting for subprocess"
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

struct SwitchPumpGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SwitchPumpGuard {
    fn spawn(sw: Arc<Switch>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rvisor-test-switch-pump".to_owned())
            .spawn(move || {
                let mut idle_iters = 0u32;
                while !stop_bg.load(Ordering::Acquire) {
                    if sw.poll_once() > 0 {
                        idle_iters = 0;
                    } else {
                        idle_iters = idle_iters.saturating_add(1);
                        if idle_iters < 2_000 {
                            core::hint::spin_loop();
                        } else if idle_iters < 2_100 {
                            thread::yield_now();
                        } else {
                            thread::sleep(Duration::from_micros(50));
                        }
                    }
                }
            })
            .expect("spawn switch pump thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SwitchPumpGuard {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

#[derive(Clone, Debug, Default)]
struct PeerEchoStats {
    observed_peers: Vec<NetSocketAddr>,
    rx_packets: u64,
    tx_packets: u64,
    echoed_bytes: usize,
}

struct PeerConnState {
    sock: TcpSocketId,
    pending_echo: VecDeque<u8>,
    eof_rx: bool,
}

struct InternetPeerEchoGuard {
    stop: Arc<AtomicBool>,
    peer_udp_addr: StdSocketAddr,
    handle: Option<JoinHandle<PeerEchoStats>>,
}

impl InternetPeerEchoGuard {
    fn spawn(
        peer_udp: UdpSocket,
        edge_internet_addr: StdSocketAddr,
        peer_stack: Arc<NetStack>,
        peer_listener: TcpSocketId,
    ) -> Self {
        let peer_udp_addr = peer_udp.local_addr().expect("peer_udp local_addr");
        peer_udp
            .set_read_timeout(Some(Duration::from_millis(10)))
            .expect("peer_udp read timeout");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rvisor-test-internet-peer".to_owned())
            .spawn(move || {
                let start = Instant::now();
                let mut stats = PeerEchoStats::default();
                let mut udp_buf = [0u8; 65_536];
                let mut echo_buf = [0u8; 16_384];
                let mut conns: Vec<PeerConnState> = Vec::new();
                let mut p_tx = VecTxSink::new();
                let mut last_timer = Instant::now();
                let nodelay_one = 1i32.to_ne_bytes();

                while !stop_bg.load(Ordering::Acquire) {
                    let now_us = 1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);

                    match peer_udp.recv_from(&mut udp_buf) {
                        Ok((n, _)) if n > 0 => {
                            stats.rx_packets += 1;
                            let batch = [(NetNicMeta::new(0, 0, n as u32), &udp_buf[..n])];
                            let _ = peer_stack.process_rx_batch(&batch, now_us);
                        }
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::WouldBlock
                                    | ErrorKind::TimedOut
                                    | ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }

                    // Accept all pending inbound TCP connections and record NAT'd peer source.
                    while let Ok((conn, peer_addr)) = peer_stack.tcp_accept(peer_listener) {
                        let _ = peer_stack.tcp_setsockopt(
                            conn,
                            IPPROTO_TCP,
                            LINUX_TCP_NODELAY,
                            &nodelay_one,
                            now_us,
                        );
                        stats.observed_peers.push(peer_addr);
                        conns.push(PeerConnState {
                            sock: conn,
                            pending_echo: VecDeque::new(),
                            eof_rx: false,
                        });
                    }

                    // Flush buffered echoes and drain newly received TCP payload.
                    let mut idx = 0usize;
                    while idx < conns.len() {
                        let mut close_conn = false;
                        {
                            let conn = &mut conns[idx];
                            // 1. Flush any previously backpressured echo bytes first.
                            while !conn.pending_echo.is_empty() {
                                let (front, _) = conn.pending_echo.as_slices();
                                if front.is_empty() {
                                    conn.pending_echo.make_contiguous();
                                    continue;
                                }
                                match peer_stack.tcp_send(conn.sock, front, now_us) {
                                    Ok((0, _)) => break,
                                    Ok((n, _)) => {
                                        conn.pending_echo.drain(..n);
                                    }
                                    Err(Errno::EAGAIN) => break,
                                    Err(_) => {
                                        close_conn = true;
                                        break;
                                    }
                                }
                            }

                            // 2. Receive new bytes while echo queue has room.
                            while !close_conn
                                && !conn.eof_rx
                                && conn.pending_echo.len() < 256 * 1024
                            {
                                match peer_stack.tcp_recv(conn.sock, &mut echo_buf, false, now_us) {
                                    Ok((0, _)) => {
                                        conn.eof_rx = true;
                                        break;
                                    }
                                    Ok((n, _)) => {
                                        stats.echoed_bytes += n;
                                        if conn.pending_echo.is_empty() {
                                            match peer_stack.tcp_send(
                                                conn.sock,
                                                &echo_buf[..n],
                                                now_us,
                                            ) {
                                                Ok((sent, _)) if sent < n => {
                                                    conn.pending_echo.extend(&echo_buf[sent..n]);
                                                }
                                                Ok(_) => {}
                                                Err(Errno::EAGAIN) => {
                                                    conn.pending_echo.extend(&echo_buf[..n]);
                                                }
                                                Err(_) => {
                                                    close_conn = true;
                                                }
                                            }
                                        } else {
                                            conn.pending_echo.extend(&echo_buf[..n]);
                                        }
                                    }
                                    Err(Errno::EAGAIN) => break,
                                    Err(_) => {
                                        close_conn = true;
                                        break;
                                    }
                                }
                            }

                            if conn.eof_rx && conn.pending_echo.is_empty() {
                                close_conn = true;
                            }
                        }

                        if close_conn {
                            let removed = conns.swap_remove(idx);
                            let _ = peer_stack.tcp_close(removed.sock, now_us);
                        } else {
                            idx += 1;
                        }
                    }

                    if last_timer.elapsed() >= Duration::from_millis(5) {
                        last_timer = Instant::now();
                        let _ = peer_stack.poll_timers(now_us);
                    }

                    // Emit all outbound IP frames back to EdgeUdpNode internet socket.
                    p_tx.clear();
                    let _ = peer_stack.drain_tx_batch(&mut p_tx, now_us);
                    for f in &p_tx.frames {
                        if peer_udp.send_to(&f.bytes, edge_internet_addr).is_ok() {
                            stats.tx_packets += 1;
                        }
                    }
                }

                let now_us = 1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);
                for conn in conns {
                    let _ = peer_stack.tcp_close(conn.sock, now_us);
                }
                stats
            })
            .expect("spawn internet peer echo thread");

        Self {
            stop,
            peer_udp_addr,
            handle: Some(handle),
        }
    }

    fn wake_socket(&self) {
        if let Ok(sock) = UdpSocket::bind("127.0.0.1:0") {
            let _ = sock.send_to(&[], self.peer_udp_addr);
        }
    }

    fn finish(mut self) -> PeerEchoStats {
        self.stop.store(true, Ordering::Release);
        self.wake_socket();
        self.handle
            .take()
            .expect("peer handle")
            .join()
            .expect("internet peer thread panicked")
    }
}

impl Drop for InternetPeerEchoGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake_socket();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct LoopbackTimerGuard {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackTimerGuard {
    fn spawn(net: Arc<NetSubsystem>) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rvisor-test-lo-timers".to_owned())
            .spawn(move || {
                let (lock, cv) = &*stop_bg;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (g, _) = cv
                        .wait_timeout(stopped, Duration::from_millis(5))
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = g;
                    if !*stopped {
                        drop(stopped);
                        net.poll_timers();
                        stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    }
                }
            })
            .expect("spawn loopback timer thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for LoopbackTimerGuard {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.stop;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ============================================================================
// Guest ELF Compilation Helpers
// ============================================================================

fn compile_musl_guest(prefix: &str, src: &str) -> Vec<u8> {
    let tmp = TempDirGuard::new(prefix);
    let src_path = tmp.0.join("guest.rs");
    let bin_path = tmp.0.join("guest");
    fs::write(&src_path, src).expect("write guest source");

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
        panic!("rustc failed to build musl-static x86_64 guest ({status}):\n{stderr}");
    }
    fs::read(&bin_path).expect("read compiled guest ELF")
}

const FOUR_LAYER_GUEST_SRC: &str = r#"#![no_main]

use std::ffi::{c_int, c_void};

const AF_INET: c_int = 2;
const SOCK_STREAM: c_int = 1;
const IPPROTO_TCP: c_int = 6;
const TCP_NODELAY: c_int = 1;
const O_RDONLY: c_int = 0;
const O_NONBLOCK: c_int = 0o4000;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const EAGAIN: c_int = 11;
const EINTR: c_int = 4;
const EPOLL_CLOEXEC: c_int = 0o2000000;
const EPOLL_CTL_ADD: c_int = 1;
const EPOLL_CTL_MOD: c_int = 3;
const EPOLLIN: u32 = 0x0000_0001;
const EPOLLOUT: u32 = 0x0000_0004;
const EPOLLERR: u32 = 0x0000_0008;
const EPOLLHUP: u32 = 0x0000_0010;
const EPOLL_COOKIE: u64 = 0x4C41_5945_5234_BEEF;
const PEER_PORT: u16 = 9090;
const BULK_BYTES: usize = 65_536;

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
    fn __errno_location() -> *mut c_int;
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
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
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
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

#[inline]
fn last_errno() -> c_int {
    unsafe { *__errno_location() }
}

fn write_all_blocking(fd: c_int, data: &[u8]) -> bool {
    let mut off = 0usize;
    while off < data.len() {
        let n = unsafe { write(fd, data[off..].as_ptr().cast::<c_void>(), data.len() - off) };
        if n < 0 {
            if last_errno() == EINTR {
                continue;
            }
            return false;
        }
        if n == 0 {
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

#[inline]
const fn bulk_pattern(idx: usize) -> u8 {
    ((idx.wrapping_mul(131).wrapping_add(17)) & 0xff) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: c_int, _argv: *const *const u8) -> c_int {
    // 1. Create TCP socket + TCP_NODELAY.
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

    // 2. Blocking TCP connect to external Internet peer 198.51.100.10:9090.
    let peer = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: PEER_PORT.to_be(),
        sin_addr: [198, 51, 100, 10],
        sin_zero: [0; 8],
    };
    if unsafe { connect(fd, &peer, 16) } != 0 {
        return 12;
    }

    // 3. Verify getsockname() reports sandbox private IP 100.64.0.2 and getpeername() reports 198.51.100.10:9090.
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
    if local_len != 16
        || local.sin_family != AF_INET as u16
        || local.sin_addr != [100, 64, 0, 2]
        || local.sin_port == 0
    {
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
        || remote.sin_addr != [198, 51, 100, 10]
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

    // 5. 4x 64 B TCP echo round trips driven by epoll_pwait.
    for round in 0u8..4 {
        let mut tx = [0u8; 64];
        for (i, slot) in tx.iter_mut().enumerate() {
            *slot = 0x21 + ((round.wrapping_mul(23).wrapping_add(i as u8)) % 90);
        }
        if !write_all_blocking(fd, &tx) {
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

    // 6. 1x 64 KiB bulk echo round trip verified byte-for-byte via non-blocking epoll_pwait.
    let fl = unsafe { fcntl(fd, F_GETFL, 0) };
    if fl < 0 || unsafe { fcntl(fd, F_SETFL, fl | O_NONBLOCK) } != 0 {
        return 35;
    }
    let rw_ev = EpollEvent {
        events: EPOLLIN | EPOLLOUT,
        data: EPOLL_COOKIE,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_MOD, fd, &rw_ev) } != 0 {
        return 36;
    }

    let mut tx_chunk = [0u8; 8192];
    let mut rx_chunk = [0u8; 8192];
    let mut sent = 0usize;
    let mut recvd = 0usize;

    while recvd < BULK_BYTES {
        let mut ready = EpollEvent { events: 0, data: 0 };
        let n_ev = unsafe { epoll_pwait(epfd, &mut ready, 1, 5000, std::ptr::null()) };
        if n_ev < 0 {
            if last_errno() == EINTR {
                continue;
            }
            return 37;
        }
        if n_ev != 1 {
            return 38;
        }
        let ev_bits = ready.events;
        if (ev_bits & (EPOLLERR | EPOLLHUP)) != 0 && (ev_bits & EPOLLIN) == 0 {
            return 39;
        }

        if (ev_bits & EPOLLIN) != 0 {
            loop {
                if recvd >= BULK_BYTES {
                    break;
                }
                let want = (BULK_BYTES - recvd).min(rx_chunk.len());
                let n = unsafe { read(fd, rx_chunk.as_mut_ptr().cast::<c_void>(), want) };
                if n < 0 {
                    let err = last_errno();
                    if err == EAGAIN {
                        break;
                    }
                    if err == EINTR {
                        continue;
                    }
                    return 40;
                }
                if n == 0 {
                    return 41;
                }
                let n_usize = n as usize;
                for (i, &b) in rx_chunk[..n_usize].iter().enumerate() {
                    if b != bulk_pattern(recvd + i) {
                        return 42;
                    }
                }
                recvd += n_usize;
            }
        }

        if (ev_bits & EPOLLOUT) != 0 && sent < BULK_BYTES {
            loop {
                if sent >= BULK_BYTES {
                    break;
                }
                let want = (BULK_BYTES - sent).min(tx_chunk.len());
                for (i, slot) in tx_chunk[..want].iter_mut().enumerate() {
                    *slot = bulk_pattern(sent + i);
                }
                let n = unsafe { write(fd, tx_chunk.as_ptr().cast::<c_void>(), want) };
                if n < 0 {
                    let err = last_errno();
                    if err == EAGAIN {
                        break;
                    }
                    if err == EINTR {
                        continue;
                    }
                    return 43;
                }
                if n == 0 {
                    return 44;
                }
                sent += n as usize;
            }
            if sent >= BULK_BYTES {
                let ro_ev = EpollEvent {
                    events: EPOLLIN,
                    data: EPOLL_COOKIE,
                };
                if unsafe { epoll_ctl(epfd, EPOLL_CTL_MOD, fd, &ro_ev) } != 0 {
                    return 45;
                }
            }
        }
    }

    // 7. Read live /proc/net/tcp while TCP connection is ESTABLISHED.
    let proc_fd = unsafe { open(b"/proc/net/tcp\0".as_ptr().cast::<i8>(), O_RDONLY, 0u32) };
    if proc_fd < 0 {
        return 50;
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
            return 51;
        }
        if n == 0 {
            break;
        }
        proc_len += n as usize;
    }
    if unsafe { close(proc_fd) } != 0 {
        return 52;
    }
    let proc_slice = &proc_buf[..proc_len];
    if !contains_subslice(proc_slice, b"sl  local_address") {
        return 53;
    }
    // 100.64.0.2 LE hex = 02004064; 198.51.100.10:9090 (0x2382) LE hex = 0A6433C6:2382; state 01 = ESTABLISHED.
    if !contains_subslice(proc_slice, b"02004064:") {
        return 54;
    }
    if !contains_subslice(proc_slice, b"0A6433C6:2382") {
        return 55;
    }
    if !contains_subslice(proc_slice, b" 01 ") {
        return 56;
    }

    // 8. Close epoll and TCP socket cleanly and print pass marker.
    if unsafe { close(epfd) } != 0 || unsafe { close(fd) } != 0 {
        return 60;
    }
    if !write_all_blocking(1, b"RVISOR_4LAYER_GUEST_PASS\n") {
        return 61;
    }
    0
}
"#;

const LOOPBACK_GUEST_SRC: &str = r#"#![no_main]

use std::ffi::{c_int, c_void};

const AF_INET: c_int = 2;
const SOCK_STREAM: c_int = 1;
const SOCK_NONBLOCK: c_int = 0x800;
const SOCK_CLOEXEC: c_int = 0x80000;
const SOL_SOCKET: c_int = 1;
const SO_ERROR: c_int = 4;
const IPPROTO_TCP: c_int = 6;
const TCP_NODELAY: c_int = 1;
const EAGAIN: c_int = 11;
const EINTR: c_int = 4;
const EINPROGRESS: c_int = 115;
const EPOLL_CLOEXEC: c_int = 0o2000000;
const EPOLL_CTL_ADD: c_int = 1;
const EPOLL_CTL_DEL: c_int = 2;
const EPOLL_CTL_MOD: c_int = 3;
const EPOLLIN: u32 = 0x0000_0001;
const EPOLLOUT: u32 = 0x0000_0004;
const EPOLLERR: u32 = 0x0000_0008;
const EPOLLHUP: u32 = 0x0000_0010;
const TAG_LISTEN: u64 = 1;
const TAG_CLIENT: u64 = 2;
const TAG_SERVER: u64 = 3;
const BULK_BYTES: usize = 65_536;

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
    fn __errno_location() -> *mut c_int;
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    fn setsockopt(
        fd: c_int,
        level: c_int,
        optname: c_int,
        optval: *const c_void,
        optlen: u32,
    ) -> c_int;
    fn getsockopt(
        fd: c_int,
        level: c_int,
        optname: c_int,
        optval: *mut c_void,
        optlen: *mut u32,
    ) -> c_int;
    fn bind(fd: c_int, addr: *const SockAddrIn, addrlen: u32) -> c_int;
    fn listen(fd: c_int, backlog: c_int) -> c_int;
    fn connect(fd: c_int, addr: *const SockAddrIn, addrlen: u32) -> c_int;
    fn accept4(
        fd: c_int,
        addr: *mut SockAddrIn,
        addrlen: *mut u32,
        flags: c_int,
    ) -> c_int;
    fn getsockname(fd: c_int, addr: *mut SockAddrIn, addrlen: *mut u32) -> c_int;
    fn epoll_create1(flags: c_int) -> c_int;
    fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, event: *const EpollEvent) -> c_int;
    fn epoll_pwait(
        epfd: c_int,
        events: *mut EpollEvent,
        maxevents: c_int,
        timeout: c_int,
        sigmask: *const c_void,
    ) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

#[inline]
fn last_errno() -> c_int {
    unsafe { *__errno_location() }
}

fn write_all_stdout(data: &[u8]) -> bool {
    let mut off = 0usize;
    while off < data.len() {
        let n = unsafe { write(1, data[off..].as_ptr().cast::<c_void>(), data.len() - off) };
        if n <= 0 {
            return false;
        }
        off += n as usize;
    }
    true
}

fn set_nodelay(fd: c_int) -> bool {
    let one: c_int = 1;
    unsafe {
        setsockopt(
            fd,
            IPPROTO_TCP,
            TCP_NODELAY,
            (&one as *const c_int).cast::<c_void>(),
            4,
        ) == 0
    }
}

#[inline]
const fn bulk_pattern(idx: usize) -> u8 {
    ((idx.wrapping_mul(197).wrapping_add(53)) & 0xff) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: c_int, _argv: *const *const u8) -> c_int {
    let lfd = unsafe { socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) };
    if lfd < 3 {
        return 10;
    }
    let bind_addr = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: 0,
        sin_addr: [127, 0, 0, 1],
        sin_zero: [0; 8],
    };
    if unsafe { bind(lfd, &bind_addr, 16) } != 0 {
        return 11;
    }
    let mut bound = SockAddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: [0; 4],
        sin_zero: [0; 8],
    };
    let mut bound_len: u32 = 16;
    if unsafe { getsockname(lfd, &mut bound, &mut bound_len) } != 0 || bound.sin_port == 0 {
        return 12;
    }
    if unsafe { listen(lfd, 16) } != 0 {
        return 13;
    }

    let cfd = unsafe { socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) };
    if cfd < 3 || !set_nodelay(cfd) {
        return 14;
    }
    let mut cli_connected = false;
    let rc = unsafe { connect(cfd, &bound, 16) };
    if rc == 0 {
        cli_connected = true;
    } else if last_errno() != EINPROGRESS {
        return 15;
    }

    let epfd = unsafe { epoll_create1(EPOLL_CLOEXEC) };
    if epfd < 0 {
        return 16;
    }
    let ev_l = EpollEvent {
        events: EPOLLIN,
        data: TAG_LISTEN,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, lfd, &ev_l) } != 0 {
        return 17;
    }
    if !cli_connected {
        let ev_c = EpollEvent {
            events: EPOLLOUT | EPOLLERR | EPOLLHUP,
            data: TAG_CLIENT,
        };
        if unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, cfd, &ev_c) } != 0 {
            return 18;
        }
    }

    let mut sfd: c_int = -1;
    let mut events = [EpollEvent { events: 0, data: 0 }; 4];
    while sfd < 0 || !cli_connected {
        if sfd < 0 {
            let a = unsafe {
                accept4(
                    lfd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    SOCK_NONBLOCK | SOCK_CLOEXEC,
                )
            };
            if a >= 0 {
                sfd = a;
                if !set_nodelay(sfd) {
                    return 19;
                }
                let _ = unsafe { epoll_ctl(epfd, EPOLL_CTL_DEL, lfd, std::ptr::null()) };
                if cli_connected {
                    break;
                }
            } else if last_errno() != EAGAIN && last_errno() != EINTR {
                return 20;
            }
        }
        let n = unsafe { epoll_pwait(epfd, events.as_mut_ptr(), 4, 5000, std::ptr::null()) };
        if n < 0 {
            if last_errno() == EINTR {
                continue;
            }
            return 21;
        }
        if n == 0 {
            return 22;
        }
        for ev in events.iter().take(n as usize) {
            let tag = ev.data;
            if tag == TAG_CLIENT && !cli_connected {
                let mut so_err: c_int = -1;
                let mut len: u32 = 4;
                if unsafe {
                    getsockopt(
                        cfd,
                        SOL_SOCKET,
                        SO_ERROR,
                        (&mut so_err as *mut c_int).cast::<c_void>(),
                        &mut len,
                    )
                } != 0
                    || so_err != 0
                {
                    return 23;
                }
                cli_connected = true;
                let _ = unsafe { epoll_ctl(epfd, EPOLL_CTL_DEL, cfd, std::ptr::null()) };
            }
        }
    }

    let ev_c_in = EpollEvent {
        events: EPOLLIN,
        data: TAG_CLIENT,
    };
    let ev_s_in = EpollEvent {
        events: EPOLLIN,
        data: TAG_SERVER,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, cfd, &ev_c_in) } != 0
        || unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, sfd, &ev_s_in) } != 0
    {
        return 24;
    }

    // 1. 4x 64 B echo round trips over loopback driven by epoll_pwait.
    for round in 0u8..4 {
        let mut tx = [0u8; 64];
        for (i, slot) in tx.iter_mut().enumerate() {
            *slot = 0x30 + ((round.wrapping_mul(17).wrapping_add(i as u8)) % 60);
        }
        let w1 = unsafe { write(cfd, tx.as_ptr().cast::<c_void>(), tx.len()) };
        if w1 != 64 {
            return 30;
        }

        let mut sbuf = [0u8; 64];
        let mut sgot = 0usize;
        while sgot < 64 {
            let n = unsafe { epoll_pwait(epfd, events.as_mut_ptr(), 4, 5000, std::ptr::null()) };
            if n <= 0 {
                return 31;
            }
            let r = unsafe { read(sfd, sbuf[sgot..].as_mut_ptr().cast::<c_void>(), 64 - sgot) };
            if r < 0 && last_errno() == EAGAIN {
                continue;
            }
            if r <= 0 {
                return 32;
            }
            sgot += r as usize;
        }
        if sbuf != tx {
            return 33;
        }

        let w2 = unsafe { write(sfd, sbuf.as_ptr().cast::<c_void>(), sbuf.len()) };
        if w2 != 64 {
            return 34;
        }

        let mut cbuf = [0u8; 64];
        let mut cgot = 0usize;
        while cgot < 64 {
            let n = unsafe { epoll_pwait(epfd, events.as_mut_ptr(), 4, 5000, std::ptr::null()) };
            if n <= 0 {
                return 35;
            }
            let r = unsafe { read(cfd, cbuf[cgot..].as_mut_ptr().cast::<c_void>(), 64 - cgot) };
            if r < 0 && last_errno() == EAGAIN {
                continue;
            }
            if r <= 0 {
                return 36;
            }
            cgot += r as usize;
        }
        if cbuf != tx {
            return 37;
        }
    }

    // 2. 64 KiB bulk loopback transfer verified byte-for-byte via epoll_pwait.
    let ev_c_out = EpollEvent {
        events: EPOLLOUT,
        data: TAG_CLIENT,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_MOD, cfd, &ev_c_out) } != 0 {
        return 40;
    }

    let mut tx_chunk = [0u8; 8192];
    let mut rx_chunk = [0u8; 8192];
    let mut sent = 0usize;
    let mut recvd = 0usize;

    while recvd < BULK_BYTES {
        let n = unsafe { epoll_pwait(epfd, events.as_mut_ptr(), 4, 5000, std::ptr::null()) };
        if n < 0 {
            if last_errno() == EINTR {
                continue;
            }
            return 41;
        }
        if n == 0 {
            return 42;
        }
        for ev in events.iter().take(n as usize) {
            let tag = ev.data;
            let bits = ev.events;
            if tag == TAG_SERVER && (bits & EPOLLIN) != 0 {
                loop {
                    if recvd >= BULK_BYTES {
                        break;
                    }
                    let want = (BULK_BYTES - recvd).min(rx_chunk.len());
                    let r = unsafe { read(sfd, rx_chunk.as_mut_ptr().cast::<c_void>(), want) };
                    if r < 0 {
                        if last_errno() == EAGAIN {
                            break;
                        }
                        if last_errno() == EINTR {
                            continue;
                        }
                        return 43;
                    }
                    if r == 0 {
                        return 44;
                    }
                    let r_usize = r as usize;
                    for (i, &b) in rx_chunk[..r_usize].iter().enumerate() {
                        if b != bulk_pattern(recvd + i) {
                            return 45;
                        }
                    }
                    recvd += r_usize;
                }
            }
            if tag == TAG_CLIENT && (bits & EPOLLOUT) != 0 && sent < BULK_BYTES {
                loop {
                    if sent >= BULK_BYTES {
                        break;
                    }
                    let want = (BULK_BYTES - sent).min(tx_chunk.len());
                    for (i, slot) in tx_chunk[..want].iter_mut().enumerate() {
                        *slot = bulk_pattern(sent + i);
                    }
                    let w = unsafe { write(cfd, tx_chunk.as_ptr().cast::<c_void>(), want) };
                    if w < 0 {
                        if last_errno() == EAGAIN {
                            break;
                        }
                        if last_errno() == EINTR {
                            continue;
                        }
                        return 46;
                    }
                    if w == 0 {
                        return 47;
                    }
                    sent += w as usize;
                }
                if sent >= BULK_BYTES {
                    let _ = unsafe { epoll_ctl(epfd, EPOLL_CTL_DEL, cfd, std::ptr::null()) };
                }
            }
        }
    }

    if unsafe { close(sfd) } != 0
        || unsafe { close(cfd) } != 0
        || unsafe { close(lfd) } != 0
        || unsafe { close(epfd) } != 0
    {
        return 50;
    }
    if !write_all_stdout(b"RVISOR_LOOPBACK_GUEST_PASS\n") {
        return 51;
    }
    0
}
"#;

fn four_layer_guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| compile_musl_guest("rvisor-4layer-guest", FOUR_LAYER_GUEST_SRC))
}

fn loopback_guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| compile_musl_guest("rvisor-loopback-guest", LOOPBACK_GUEST_SRC))
}

// ============================================================================
// Parameterized Runners for 4-Layer Live Guest & Loopback Live Guest
// ============================================================================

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

fn run_4layer_live_guest<P: Platform + 'static>(platform: Arc<P>, platform_label: &str) {
    let guest_elf = four_layer_guest_elf();

    let region_id = 1u16;
    let tenant_id = 77u64;
    let network_id = 700u64;
    let job_id = JobId::new(1, next_job_seq());
    let shared_nat_ip = Ipv4Addr::new(203, 0, 113, 10);
    let peer_ip = Ipv4Addr::new(198, 51, 100, 10);
    let intra_key = Some([0x7Au8; 32]);

    // 1. Allocate T10 NAT egress port block 203.0.113.10:1024..1087 (64 ports).
    let pool_cfg = PoolConfig::default();
    let allocator = Arc::new(RwLock::new(
        PortBlockAllocator::new(pool_cfg).expect("PortBlockAllocator::new"),
    ));
    let grant = {
        let mut alloc = allocator.write().unwrap();
        alloc
            .register_address(PoolId::Shared, shared_nat_ip, region_id)
            .expect("register shared egress IPv4");
        alloc
            .allocate_block(PoolId::Shared, job_id, 1_000)
            .expect("allocate egress port block")
    };
    assert_eq!(grant.first_port(), 1024);
    assert_eq!(grant.port_count, 64);
    assert_eq!(grant.last_port(), 1087);

    // 2. Spawn external peer UDP socket + live EdgeUdpNode (blocking RX + RVTN v2 HMAC-SHA256).
    let peer_udp = UdpSocket::bind("127.0.0.1:0").expect("bind internet peer udp");
    let _ = configure_udp_socket_buffers(
        &peer_udp,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
    );
    let peer_udp_addr = peer_udp.local_addr().expect("peer_udp local_addr");

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_nat_ip);
    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            intra_region_key: intra_key,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
        edge_dir.clone(),
    );
    let mut edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(peer_udp_addr),
    )
    .expect("spawn EdgeUdpNode");

    // 3. Spawn worker Switch with real UdpTunnelTransport (127.0.0.1:0, RVTN v2 HMAC-SHA256).
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(MockUpstreamResolver::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let mut sw_cfg = SwitchConfig::new(1, region_id, [0x5Au8; 32], [0xC3u8; 32]);
    sw_cfg.tunnel_crypto.intra_region_key = intra_key;
    sw_cfg.edge_addrs.insert(region_id, edge.tunnel_addr());
    sw_cfg.default_edge_addr = Some(edge.tunnel_addr());
    sw_cfg.authenticated_edges.insert(edge.tunnel_addr());

    let sw_transport = Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
    );
    let switch = Arc::new(
        Switch::new(
            sw_cfg,
            sw_transport,
            Arc::clone(&locations) as Arc<dyn LocationLookup>,
            aliases as Arc<dyn AliasDirectory>,
            upstream as Arc<dyn UpstreamResolver>,
            clock as Arc<dyn MonotonicClock>,
            None,
        )
        .expect("Switch::new"),
    );

    // 4. Create real `rvisor-ring` shared-memory NIC pair and register sandbox on Switch & Edge.
    let (shm_port, warden_nic) = SharedMemNicPort::pair().expect("SharedMemNicPort::pair");
    let shm_port = Arc::new(shm_port);
    let sw_ipv6 = switch
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![EgressBlock {
                region_id,
                public_ipv4: shared_nat_ip,
                port_base: grant.first_port(),
                port_len: grant.port_count,
            }],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::allow_cidrs([IpCidr::v4(
                Ipv4Addr::new(198, 51, 100, 0),
                24,
            )]),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&shm_port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .expect("register sandbox on switch");
    locations.upsert(LocationEntry {
        job_id,
        worker_id: switch.worker_id(),
        worker_addr: switch.local_tunnel_addr(),
        region_id,
        epoch: PlacementEpoch(1),
        network_id,
    });
    edge_dir.set_location(
        job_id,
        LookupResult::Found(SandboxLocation {
            job_id,
            worker_id: switch.worker_id(),
            worker_addr: switch.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id,
            region_id,
        }),
    );

    // 5. Build kernel tables, VFS, FdTable, and guest NetSubsystem (100.64.0.2 + NAT block).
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
    .expect("MemFs::new");
    vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
        .expect("mount_root");
    let fs_ctx = vfs
        .create_root_fs_context(&thread, 0o022)
        .expect("create_root_fs_context");
    let fds = FdTable::with_default_limit();

    let stdio_kind = FileKind(FileKind::CUSTOM_BASE);
    vfs.register_file_ops(stdio_kind, Arc::new(TestStdioFileOps));
    for expected_fd in 0..3u32 {
        let fd = vfs
            .create_anon_fd(&thread, &fds, stdio_kind, OpenFlags::RDWR, 0, 0)
            .expect("install stdio fd");
        assert_eq!(fd, expected_fd);
    }

    let guest_ident =
        SandboxNetworkIdentity::new_default(NetJobId::new(job_id.shard, job_id.sequence));
    assert_eq!(guest_ident.local_ipv4, DEFAULT_LOCAL_IPV4);
    assert_eq!(guest_ident.ipv6_addr, sw_ipv6);
    let guest_stack = Arc::new(NetStack::new(guest_ident, 4, TcpConfig::default()));
    guest_stack.add_egress_block(EgressPortBlock::from_placement_u64(
        grant.to_placement_u64(),
        region_id,
        pool_cfg.port_start,
    ));
    let guest_net = NetSubsystem::new(guest_stack);
    guest_net.register_with_vfs(&vfs);
    let (_proc_net, _proc_sys_net) = guest_net
        .mount_proc_net(&vfs, &thread, fs_ctx)
        .expect("mount /proc/net");

    // 6. Wire production `WardenShmNicPump` to `NetSubsystem` via `NetSubsystemNicDriver`.
    let nic_driver = Arc::new(NetSubsystemNicDriver::new(Arc::clone(&guest_net)));
    let mut warden_pump = WardenShmNicPump::spawn(
        warden_nic,
        nic_driver as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .expect("WardenShmNicPump::spawn");
    guest_net.set_tx_waker(Some(warden_pump.tx_waker()));

    // 7. Build external Internet peer NetStack (198.51.100.10:9090) TCP echo server.
    let peer_ident = SandboxNetworkIdentity::new(
        SandboxId::new(99, next_job_seq()),
        DEFAULT_PRIVATE_PREFIX,
        DEFAULT_CONTROL_PREFIX,
        peer_ip,
        SandboxEpoch::INITIAL,
    );
    let peer_stack = Arc::new(NetStack::new(peer_ident, 4, TcpConfig::default()));
    let peer_listener = peer_stack.tcp_socket(AF_INET).expect("peer tcp_socket");
    peer_stack
        .tcp_bind(
            peer_listener,
            NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), PEER_PORT),
        )
        .expect("peer tcp_bind");
    peer_stack
        .tcp_listen(peer_listener, 16)
        .expect("peer tcp_listen");

    // 8. Load the musl-static guest ELF and start background Switch + Peer Echo threads.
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
        guest_elf,
        &ElfLoadSpec::new(&[b"/bin/four_layer_guest"], &[]),
    )
    .expect("load_static_elf64");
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

    let mut switch_pump = SwitchPumpGuard::spawn(Arc::clone(&switch));
    let peer_guard = InternetPeerEchoGuard::spawn(
        peer_udp,
        edge.internet_addr(),
        Arc::clone(&peer_stack),
        peer_listener,
    );
    let watchdog = WatchdogGuard::spawn(control.clone(), Arc::clone(&quiescence), GUEST_TIMEOUT);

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
    .unwrap_or_else(|e| panic!("run_task_loop_with_services failed on {platform_label}: {e:?}"));

    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);

    let watchdog_fired = watchdog.disarm();
    let pump_stats = warden_pump.stats();
    guest_net.set_tx_waker(None);
    warden_pump.shutdown();
    switch_pump.stop_and_join();
    let peer_stats = peer_guard.finish();
    let switch_stats = switch.stats();
    let edge_metrics = edge.metrics();
    edge.shutdown();

    // 9. Assert full end-to-end correctness across all 4 layers.
    assert!(
        !watchdog_fired,
        "[{platform_label}] guest timed out and was killed by watchdog"
    );
    assert_eq!(
        outcome.exit,
        TaskExit::GroupExited(0),
        "[{platform_label}] guest must exit 0 (nonzero exit pinpoints failing step); pump={pump_stats:?} switch={switch_stats:?} edge={edge_metrics:?} peer={peer_stats:?}"
    );

    let captured = console_buf.lock().unwrap().clone();
    assert!(
        captured
            .windows(FOUR_LAYER_PASS_MARKER.len())
            .any(|w| w == FOUR_LAYER_PASS_MARKER),
        "[{platform_label}] missing stdout pass marker, got: {:?}",
        String::from_utf8_lossy(&captured)
    );

    assert!(
        !peer_stats.observed_peers.is_empty(),
        "[{platform_label}] external peer did not accept any TCP connection"
    );
    for observed in &peer_stats.observed_peers {
        assert_eq!(
            observed.ip,
            IpAddrBytes::from_v4(shared_nat_ip),
            "[{platform_label}] external peer MUST see NAT public IPv4 203.0.113.10, never guest private 100.64.0.2"
        );
        assert!(
            (1024..1088).contains(&observed.port),
            "[{platform_label}] observed NAT source port {} outside allocated [1024, 1088)",
            observed.port
        );
    }
    assert_eq!(
        peer_stats.echoed_bytes,
        4 * 64 + 65_536,
        "[{platform_label}] peer must echo all 4x 64 B + 64 KiB payloads"
    );

    assert!(
        pump_stats.tx_frames > 0
            && pump_stats.rx_frames > 0
            && pump_stats.tx_bytes > 0
            && pump_stats.rx_bytes > 0,
        "[{platform_label}] expected non-zero WardenShmNicPump counters, got {pump_stats:?}"
    );
    assert!(
        switch_stats.egress_forwarded_datagrams > 0 && switch_stats.tunnel_rx_datagrams > 0,
        "[{platform_label}] expected non-zero Switch counters, got {switch_stats:?}"
    );
    assert!(
        edge_metrics.egress_returns_routed > 0,
        "[{platform_label}] expected non-zero EdgeUdpNode egress_returns_routed, got {edge_metrics:?}"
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
        x86_sys::SYS_FCNTL,
        x86_sys::SYS_WRITE,
        x86_sys::SYS_READ,
        x86_sys::SYS_CLOSE,
        x86_sys::SYS_EXIT_GROUP,
    ] {
        assert!(
            hooks.seen.contains(&required_nr),
            "[{platform_label}] expected guest syscall {required_nr}, seen={:?}",
            hooks.seen
        );
    }
    assert!(
        hooks.seen.contains(&x86_sys::SYS_OPEN) || hooks.seen.contains(&x86_sys::SYS_OPENAT),
        "[{platform_label}] expected open or openat for /proc/net/tcp, seen={:?}",
        hooks.seen
    );

    // 10. Clean kernel teardown and zero leaked ExtentPool frames.
    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, fs_ctx);
    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle)
        .expect("destroy_address_space");
    drop(mm);
    assert_eq!(
        pool.live_frames(),
        0,
        "[{platform_label}] ExtentPool leaked frames"
    );
}

fn run_loopback_live_guest<P: Platform + 'static>(platform: Arc<P>, platform_label: &str) {
    let guest_elf = loopback_guest_elf();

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
    .expect("MemFs::new");
    vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
        .expect("mount_root");
    let fs_ctx = vfs
        .create_root_fs_context(&thread, 0o022)
        .expect("create_root_fs_context");
    let fds = FdTable::with_default_limit();

    let stdio_kind = FileKind(FileKind::CUSTOM_BASE);
    vfs.register_file_ops(stdio_kind, Arc::new(TestStdioFileOps));
    for expected_fd in 0..3u32 {
        let fd = vfs
            .create_anon_fd(&thread, &fds, stdio_kind, OpenFlags::RDWR, 0, 0)
            .expect("install stdio fd");
        assert_eq!(fd, expected_fd);
    }

    let guest_stack = Arc::new(NetStack::new(
        SandboxNetworkIdentity::new_default(SandboxId::new(2, next_job_seq())),
        4,
        TcpConfig::default(),
    ));
    let guest_net = NetSubsystem::new(guest_stack);
    guest_net.register_with_vfs(&vfs);
    let _lo_timers = LoopbackTimerGuard::spawn(Arc::clone(&guest_net));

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
        guest_elf,
        &ElfLoadSpec::new(&[b"/bin/loopback_guest"], &[]),
    )
    .expect("load_static_elf64 loopback");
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
    let watchdog = WatchdogGuard::spawn(control.clone(), Arc::clone(&quiescence), GUEST_TIMEOUT);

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
    .unwrap_or_else(|e| {
        panic!("loopback run_task_loop_with_services failed on {platform_label}: {e:?}")
    });

    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);
    let watchdog_fired = watchdog.disarm();

    assert!(
        !watchdog_fired,
        "[{platform_label}] loopback guest timed out"
    );
    assert_eq!(
        outcome.exit,
        TaskExit::GroupExited(0),
        "[{platform_label}] loopback guest exited nonzero: {:?}",
        outcome.exit
    );

    let captured = console_buf.lock().unwrap().clone();
    assert!(
        captured
            .windows(LOOPBACK_PASS_MARKER.len())
            .any(|w| w == LOOPBACK_PASS_MARKER),
        "[{platform_label}] missing loopback pass marker, got: {:?}",
        String::from_utf8_lossy(&captured)
    );

    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, fs_ctx);
    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle)
        .expect("destroy_address_space");
    drop(mm);
    assert_eq!(
        pool.live_frames(),
        0,
        "[{platform_label}] ExtentPool leaked frames in loopback test"
    );
}

// ============================================================================
// Permanent Non-Ignored Tests
// ============================================================================

#[test]
fn live_guest_4layer_tcp_roundtrip_over_shm_switch_rvtn_edge_and_nat() {
    let state = host_state();
    run_4layer_live_guest(Arc::clone(&state.systrap), "SeccompTrapPlatform");
    run_4layer_live_guest(Arc::clone(&state.ptrace), "PtracePlatform");
    if let Some(kvm) = &state.kvm {
        run_4layer_live_guest(Arc::clone(kvm), "KvmPlatform");
    }
}

#[test]
fn live_guest_in_sandbox_loopback_tcp_systrap_and_ptrace() {
    let state = host_state();
    run_loopback_live_guest(Arc::clone(&state.systrap), "SeccompTrapPlatform");
    run_loopback_live_guest(Arc::clone(&state.ptrace), "PtracePlatform");
    if let Some(kvm) = &state.kvm {
        run_loopback_live_guest(Arc::clone(kvm), "KvmPlatform");
    }
}
