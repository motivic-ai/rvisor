#![forbid(unsafe_code)]

//! End-to-end 3-column live guest TCP benchmark (`native Linux` | `gVisor runsc` | `rvisor`).
//!
//! Compiles a single `#![no_main]` musl-static x86-64 guest ELF binary (`guest_tcp_bench`)
//! and executes the exact same binary across 3 interleaved back-to-back trials in two
//! workloads:
//!
//! 1. **Workload 1 — In-Sandbox Loopback TCP (`127.0.0.1`)**:
//!    - `native Linux` (direct host execution)
//!    - `runsc --platform=systrap --rootless --ignore-cgroups --network=none` (gVisor netstack `lo`)
//!    - `rvisor (SeccompTrapPlatform)` (apples-to-apples vs `runsc --platform=systrap`)
//!    - `rvisor (KvmPlatform)` (when `/dev/kvm` is available)
//!    - `rvisor (PtracePlatform)`
//!
//! 2. **Workload 2 — External TCP Peer (Host Loopback Peer vs Full 4-Layer rvisor Path)**:
//!    - `native Linux` -> host `127.0.0.1:<port>` TCP echo server
//!    - `runsc --platform=systrap --rootless --ignore-cgroups --network=host` -> same host server
//!    - `rvisor 4-layer (SeccompTrapPlatform)` -> `rvisor-kernel-sys` -> `NetSubsystem`
//!      (`100.64.0.2` + NAT `203.0.113.10:1024..1087`) -> `WardenShmNicPump` (`rvisor-ring`) ->
//!      `Switch` (`RVTN` v2 HMAC-SHA256) -> `EdgeUdpNode` (blocking RX) -> external peer
//!      `NetStack` (`198.51.100.10:9090`) TCP echo server
//!    - `rvisor 4-layer (KvmPlatform)` (when `/dev/kvm` is available)
//!
//! Run in optimized mode:
//! ```sh
//! cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
//! ```

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("guest_tcp_3col skipped: requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    linux_x86_64::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_x86_64 {
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::collections::{HashSet, VecDeque};
    use std::fs;
    use std::io::{ErrorKind, Read, Write};
    use std::net::{Ipv4Addr, SocketAddr as StdSocketAddr, TcpListener, TcpStream, UdpSocket};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use rvisor_infra_edge::port_blocks::{
        AllocatorPortBlockLookup, PoolConfig, PoolId, PortBlockAllocator,
    };
    use rvisor_infra_edge::router::{
        EdgeRouter, EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LookupResult, SandboxLocation,
    };
    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_arch::ArchKind;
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
    use rvisor_kernel_net::wire::nic::{CapturedFrame, NicFrameMeta as NetNicMeta, VecTxSink};
    use rvisor_kernel_platform::{
        BackingRegistry, KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapPlatform,
    };
    use rvisor_kernel_sys::{
        ElfLoadSpec, NoopHooks, RunLoopServices, TaskControl, TaskExit, load_static_elf64,
        run_task_loop_with_services,
    };
    use rvisor_kernel_table::{DeferredList, QuiescenceDomain};
    use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};
    use rvisor_protocol::{JobId, PlacementEpoch};
    use rvisor_ring::NicFrameMeta as RingNicMeta;
    use rvisor_worker_switch::{
        AliasDirectory, EgressBlock, EgressPolicy, InMemoryAliasDirectory,
        InMemoryLocationDirectory, IpCidr, LocationEntry, LocationLookup, ManualClock,
        MockUpstreamResolver, MonotonicClock, NicPort, RateLimits, SandboxRegistration,
        SharedMemNicPort, ShmNicError, Switch, SwitchConfig, UdpTunnelTransport, UpstreamResolver,
        WardenNicDriver, WardenNicPumpConfig, WardenShmNicPump,
    };

    const TRIALS: usize = 3;
    const BENCH_TIMEOUT: Duration = Duration::from_secs(30);
    const COMPILE_TIMEOUT: Duration = Duration::from_secs(30);
    const LINUX_TCP_NODELAY: i32 = 1;
    const PEER_PORT: u16 = 9090;

    // Workload 1 parameters: 50 warmup + 500 measured 64 B ping-pong RTTs; 256 x 16 KiB = 4 MiB bulk.
    const LO_RTT_WARMUP: usize = 50;
    const LO_RTT_ITERS: usize = 500;
    const LO_BULK_CHUNKS: usize = 256;
    const LO_BULK_CHUNK_BYTES: usize = 16_384;

    // Workload 2 parameters: 20 warmup + 200 measured 64 B echo RTTs; 128 x 16 KiB = 2 MiB bulk echo.
    const EXT_RTT_WARMUP: usize = 20;
    const EXT_RTT_ITERS: usize = 200;
    const EXT_BULK_CHUNKS: usize = 128;
    const EXT_BULK_CHUNK_BYTES: usize = 16_384;

    // ========================================================================
    // Process-wide LinuxHost + Platforms sharing one BackingRegistry
    // ========================================================================

    struct BenchHostState {
        host: &'static LinuxHost,
        systrap: Arc<SeccompTrapPlatform>,
        ptrace: Arc<PtracePlatform>,
        kvm: Option<Arc<KvmPlatform>>,
    }

    fn host_state() -> &'static BenchHostState {
        static STATE: OnceLock<BenchHostState> = OnceLock::new();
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
            BenchHostState {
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
        static NEXT: AtomicU64 = AtomicU64::new(9001);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    struct BenchStdioFileOps;

    impl FileOps for BenchStdioFileOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Ok(0)
        }

        fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
            host().write_console(data);
            Ok(data.len())
        }
    }

    // ========================================================================
    // Parsed Guest Benchmark Result & Spread Helpers
    // ========================================================================

    #[derive(Copy, Clone, Debug)]
    struct BenchSample {
        rtt_p50_us: f64,
        rtt_p99_us: f64,
        rtt_avg_us: f64,
        bulk_mbps: f64,
        bulk_mib_s: f64,
        bulk_ms: f64,
    }

    fn parse_guest_result(stdout: &str, expected_mode: &str) -> BenchSample {
        let line = stdout
            .lines()
            .find(|l| l.starts_with("RESULT "))
            .unwrap_or_else(|| panic!("missing RESULT line in guest stdout:\n{stdout}"));

        let mut mode = "";
        let mut rtt_p50_ns: Option<u64> = None;
        let mut rtt_p99_ns: Option<u64> = None;
        let mut rtt_avg_ns: Option<u64> = None;
        let mut bulk_bytes: Option<u64> = None;
        let mut bulk_ns: Option<u64> = None;

        for tok in line.split_whitespace().skip(1) {
            if let Some((k, v)) = tok.split_once('=') {
                match k {
                    "mode" => mode = v,
                    "rtt_p50_ns" => rtt_p50_ns = v.parse().ok(),
                    "rtt_p99_ns" => rtt_p99_ns = v.parse().ok(),
                    "rtt_avg_ns" => rtt_avg_ns = v.parse().ok(),
                    "bulk_bytes" => bulk_bytes = v.parse().ok(),
                    "bulk_ns" => bulk_ns = v.parse().ok(),
                    _ => {}
                }
            }
        }
        assert_eq!(
            mode, expected_mode,
            "unexpected mode in RESULT line: {line}"
        );
        let p50_ns = rtt_p50_ns.expect("rtt_p50_ns");
        let p99_ns = rtt_p99_ns.expect("rtt_p99_ns");
        let avg_ns = rtt_avg_ns.expect("rtt_avg_ns");
        let bytes = bulk_bytes.expect("bulk_bytes");
        let b_ns = bulk_ns.expect("bulk_ns").max(1);

        let secs = (b_ns as f64) / 1e9;
        let mbps = ((bytes as f64) * 8.0) / secs / 1e6;
        let mib_s = ((bytes as f64) / (1024.0 * 1024.0)) / secs;

        BenchSample {
            rtt_p50_us: (p50_ns as f64) / 1_000.0,
            rtt_p99_us: (p99_ns as f64) / 1_000.0,
            rtt_avg_us: (avg_ns as f64) / 1_000.0,
            bulk_mbps: mbps,
            bulk_mib_s: mib_s,
            bulk_ms: (b_ns as f64) / 1e6,
        }
    }

    fn med_min_max(mut vals: Vec<f64>) -> (f64, f64, f64) {
        vals.sort_by(|a, b| a.total_cmp(b));
        let min = vals[0];
        let max = vals[vals.len() - 1];
        let med = vals[vals.len() / 2];
        (med, min, max)
    }

    // ========================================================================
    // RAII Guards
    // ========================================================================

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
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
        fn wait_with_timeout(
            &mut self,
            timeout: Duration,
            label: &str,
        ) -> std::process::ExitStatus {
            let deadline = Instant::now() + timeout;
            let child = self.0.as_mut().expect("child present");
            loop {
                if let Some(status) = child.try_wait().expect("try_wait child") {
                    self.0 = None;
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out after {timeout:?} waiting for {label}"
                );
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

    struct WatchdogGuard {
        done: Arc<(Mutex<bool>, Condvar)>,
        handle: Option<JoinHandle<bool>>,
    }

    impl WatchdogGuard {
        fn spawn(
            control: TaskControl,
            quiescence: Arc<QuiescenceDomain>,
            timeout: Duration,
        ) -> Self {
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
                .expect("watchdog panicked")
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

    struct HostTcpEchoServerGuard {
        addr: StdSocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl HostTcpEchoServerGuard {
        fn spawn() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind host tcp echo server");
            let addr = listener.local_addr().expect("host tcp local_addr");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handle = thread::Builder::new()
                .name("rvisor-bench-host-tcp-echo".to_owned())
                .spawn(move || {
                    let mut buf = vec![0u8; 65_536];
                    for conn in listener.incoming() {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(mut stream) = conn else {
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    if stream.write_all(&buf[..n]).is_err() {
                                        break;
                                    }
                                }
                                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                    }
                })
                .expect("spawn host tcp echo thread");
            Self {
                addr,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for HostTcpEchoServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    // ========================================================================
    // Production 4-Layer NIC Driver + Switch Pump + Peer NetStack Echo Guard
    // ========================================================================

    #[inline]
    const fn ring_meta_to_net(m: RingNicMeta) -> NetNicMeta {
        NetNicMeta::new(m.flags, m.gso_mss, m.payload_len)
    }

    #[inline]
    const fn net_meta_to_ring(m: NetNicMeta) -> RingNicMeta {
        RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
    }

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

    struct SwitchPumpGuard {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl SwitchPumpGuard {
        fn spawn(sw: Arc<Switch>) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handle = thread::Builder::new()
                .name("rvisor-bench-switch-pump".to_owned())
                .spawn(move || {
                    let mut idle_iters = 0u32;
                    while !stop_bg.load(Ordering::Acquire) {
                        if sw.poll_once() > 0 {
                            idle_iters = 0;
                        } else {
                            idle_iters = idle_iters.saturating_add(1);
                            if idle_iters < 4_000 {
                                core::hint::spin_loop();
                            } else if idle_iters < 4_200 {
                                thread::yield_now();
                            } else {
                                thread::sleep(Duration::from_micros(50));
                            }
                        }
                    }
                })
                .expect("spawn switch pump");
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

    struct PeerConnState {
        sock: TcpSocketId,
        pending_echo: VecDeque<u8>,
        eof_rx: bool,
    }

    struct InternetPeerEchoGuard {
        stop: Arc<AtomicBool>,
        peer_udp_addr: StdSocketAddr,
        handle: Option<JoinHandle<()>>,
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
                .name("rvisor-bench-peer-echo".to_owned())
                .spawn(move || {
                    let start = Instant::now();
                    let mut udp_buf = [0u8; 65_536];
                    let mut echo_buf = [0u8; 16_384];
                    let mut conns: Vec<PeerConnState> = Vec::new();
                    let mut p_tx = VecTxSink::new();
                    let mut last_timer = Instant::now();
                    let nodelay_one = 1i32.to_ne_bytes();

                    while !stop_bg.load(Ordering::Acquire) {
                        let now_us =
                            1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);

                        match peer_udp.recv_from(&mut udp_buf) {
                            Ok((n, _)) if n > 0 => {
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

                        while let Ok((conn, _peer_addr)) = peer_stack.tcp_accept(peer_listener) {
                            let _ = peer_stack.tcp_setsockopt(
                                conn,
                                IPPROTO_TCP,
                                LINUX_TCP_NODELAY,
                                &nodelay_one,
                                now_us,
                            );
                            conns.push(PeerConnState {
                                sock: conn,
                                pending_echo: VecDeque::new(),
                                eof_rx: false,
                            });
                        }

                        let mut idx = 0usize;
                        while idx < conns.len() {
                            let mut close_conn = false;
                            {
                                let conn = &mut conns[idx];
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

                                while !close_conn
                                    && !conn.eof_rx
                                    && conn.pending_echo.len() < 256 * 1024
                                {
                                    match peer_stack.tcp_recv(
                                        conn.sock,
                                        &mut echo_buf,
                                        false,
                                        now_us,
                                    ) {
                                        Ok((0, _)) => {
                                            conn.eof_rx = true;
                                            break;
                                        }
                                        Ok((n, _)) => {
                                            if conn.pending_echo.is_empty() {
                                                match peer_stack.tcp_send(
                                                    conn.sock,
                                                    &echo_buf[..n],
                                                    now_us,
                                                ) {
                                                    Ok((sent, _)) if sent < n => {
                                                        conn.pending_echo
                                                            .extend(&echo_buf[sent..n]);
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

                        p_tx.clear();
                        let _ = peer_stack.drain_tx_batch(&mut p_tx, now_us);
                        for f in &p_tx.frames {
                            let _ = peer_udp.send_to(&f.bytes, edge_internet_addr);
                        }
                    }

                    let now_us = 1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);
                    for conn in conns {
                        let _ = peer_stack.tcp_close(conn.sock, now_us);
                    }
                })
                .expect("spawn internet peer echo");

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

        fn stop_and_join(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.wake_socket();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for InternetPeerEchoGuard {
        fn drop(&mut self) {
            self.stop_and_join();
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
                .name("rvisor-bench-lo-timers".to_owned())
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

    // ========================================================================
    // Shared Musl-Static Guest ELF Binary (`guest_tcp_bench`)
    // ========================================================================

    const GUEST_TCP_BENCH_SRC: &str = r#"#![no_main]

use std::ffi::{c_int, c_void};

const AF_INET: c_int = 2;
const SOCK_STREAM: c_int = 1;
const SOCK_NONBLOCK: c_int = 0x800;
const SOCK_CLOEXEC: c_int = 0x80000;
const SOL_SOCKET: c_int = 1;
const SO_ERROR: c_int = 4;
const IPPROTO_TCP: c_int = 6;
const TCP_NODELAY: c_int = 1;
const O_NONBLOCK: c_int = 0o4000;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const EAGAIN: c_int = 11;
const EINTR: c_int = 4;
const EINPROGRESS: c_int = 115;
const CLOCK_MONOTONIC: c_int = 1;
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
const MAX_RTT_SAMPLES: usize = 2048;
const MAX_CHUNK: usize = 16_384;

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

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

unsafe extern "C" {
    fn __errno_location() -> *mut c_int;
    fn clock_gettime(clk_id: c_int, tp: *mut Timespec) -> c_int;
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
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

#[inline]
fn last_errno() -> c_int {
    unsafe { *__errno_location() }
}

#[inline]
fn now_ns() -> u64 {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        let _ = clock_gettime(CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

fn cstr_bytes<'a>(ptr: *const u8) -> &'a [u8] {
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(ptr, len)
    }
}

fn parse_usize(s: &[u8]) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut acc = 0usize;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as usize)?;
    }
    Some(acc)
}

fn parse_ipv4(s: &[u8]) -> Option<[u8; 4]> {
    let mut octets = [0u8; 4];
    let mut part = 0usize;
    let mut val = 0u32;
    let mut digits = 0usize;
    for &b in s {
        if b == b'.' {
            if digits == 0 || val > 255 || part >= 3 {
                return None;
            }
            octets[part] = val as u8;
            part += 1;
            val = 0;
            digits = 0;
        } else if b.is_ascii_digit() {
            val = val * 10 + (b - b'0') as u32;
            digits += 1;
            if val > 255 {
                return None;
            }
        } else {
            return None;
        }
    }
    if part != 3 || digits == 0 || val > 255 {
        return None;
    }
    octets[3] = val as u8;
    Some(octets)
}

struct LineBuf {
    buf: [u8; 256],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self {
            buf: [0u8; 256],
            len: 0,
        }
    }

    fn push_bytes(&mut self, s: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.len);
        let n = s.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&s[..n]);
        self.len += n;
    }

    fn push_u64(&mut self, mut v: u64) {
        if v == 0 {
            self.push_bytes(b"0");
            return;
        }
        let mut tmp = [0u8; 24];
        let mut idx = tmp.len();
        while v > 0 {
            idx -= 1;
            tmp[idx] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push_bytes(&tmp[idx..]);
    }

    fn flush_stdout(&self) -> bool {
        let mut off = 0usize;
        while off < self.len {
            let n = unsafe {
                write(
                    1,
                    self.buf[off..].as_ptr().cast::<c_void>(),
                    self.len - off,
                )
            };
            if n <= 0 {
                return false;
            }
            off += n as usize;
        }
        true
    }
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

fn emit_result(
    mode: &[u8],
    samples: &mut [u64],
    bulk_bytes: u64,
    bulk_ns: u64,
) -> c_int {
    samples.sort_unstable();
    let n = samples.len();
    let p50 = samples[n / 2];
    let p99_idx = ((n.saturating_sub(1)) * 99) / 100;
    let p99 = samples[p99_idx];
    let mut sum = 0u128;
    for &s in samples.iter() {
        sum += s as u128;
    }
    let avg = (sum / (n as u128)) as u64;

    let mut out = LineBuf::new();
    out.push_bytes(b"RESULT mode=");
    out.push_bytes(mode);
    out.push_bytes(b" rtt_iters=");
    out.push_u64(n as u64);
    out.push_bytes(b" rtt_p50_ns=");
    out.push_u64(p50);
    out.push_bytes(b" rtt_p99_ns=");
    out.push_u64(p99);
    out.push_bytes(b" rtt_avg_ns=");
    out.push_u64(avg);
    out.push_bytes(b" bulk_bytes=");
    out.push_u64(bulk_bytes);
    out.push_bytes(b" bulk_ns=");
    out.push_u64(bulk_ns);
    out.push_bytes(b"\n");
    if out.flush_stdout() { 0 } else { 99 }
}

fn run_loopback(
    rtt_warmup: usize,
    rtt_iters: usize,
    bulk_chunks: usize,
    bulk_chunk_bytes: usize,
) -> c_int {
    if rtt_iters == 0 || rtt_iters > MAX_RTT_SAMPLES || bulk_chunk_bytes == 0 || bulk_chunk_bytes > MAX_CHUNK {
        return 2;
    }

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

    // Phase A: 64 B ping-pong RTT.
    let mut samples = [0u64; MAX_RTT_SAMPLES];
    let mut tx = [0xA5u8; 64];
    let mut sbuf = [0u8; 64];
    let mut cbuf = [0u8; 64];

    for i in 0..(rtt_warmup + rtt_iters) {
        tx[0] = (i & 0xff) as u8;
        tx[63] = ((i >> 8) & 0xff) as u8;

        let t0 = now_ns();
        let w1 = unsafe { write(cfd, tx.as_ptr().cast::<c_void>(), 64) };
        if w1 != 64 {
            return 30;
        }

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

        let w2 = unsafe { write(sfd, sbuf.as_ptr().cast::<c_void>(), 64) };
        if w2 != 64 {
            return 33;
        }

        let mut cgot = 0usize;
        while cgot < 64 {
            let n = unsafe { epoll_pwait(epfd, events.as_mut_ptr(), 4, 5000, std::ptr::null()) };
            if n <= 0 {
                return 34;
            }
            let r = unsafe { read(cfd, cbuf[cgot..].as_mut_ptr().cast::<c_void>(), 64 - cgot) };
            if r < 0 && last_errno() == EAGAIN {
                continue;
            }
            if r <= 0 {
                return 35;
            }
            cgot += r as usize;
        }
        let dt = now_ns().saturating_sub(t0);
        if cbuf != tx {
            return 36;
        }
        if i >= rtt_warmup {
            samples[i - rtt_warmup] = dt;
        }
    }

    // Phase B: bulk loopback transfer (`bulk_chunks * bulk_chunk_bytes`).
    let total_bytes = bulk_chunks * bulk_chunk_bytes;
    let mut tx_chunk = [0u8; MAX_CHUNK];
    for (idx, slot) in tx_chunk[..bulk_chunk_bytes].iter_mut().enumerate() {
        *slot = ((idx.wrapping_mul(131).wrapping_add(17)) & 0xff) as u8;
    }
    let mut rx_chunk = [0u8; MAX_CHUNK];

    let ev_c_out = EpollEvent {
        events: EPOLLOUT,
        data: TAG_CLIENT,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_MOD, cfd, &ev_c_out) } != 0 {
        return 40;
    }

    let mut sent = 0usize;
    let mut recvd = 0usize;
    let mut checksum = 0u8;
    let t0 = now_ns();

    while recvd < total_bytes {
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
                    if recvd >= total_bytes {
                        break;
                    }
                    let want = (total_bytes - recvd).min(bulk_chunk_bytes);
                    let r = unsafe { read(sfd, rx_chunk.as_mut_ptr().cast::<c_void>(), want) };
                    if r < 0 {
                        let err = last_errno();
                        if err == EAGAIN {
                            break;
                        }
                        if err == EINTR {
                            continue;
                        }
                        return 43;
                    }
                    if r == 0 {
                        return 44;
                    }
                    let r_usize = r as usize;
                    checksum ^= rx_chunk[0] ^ rx_chunk[r_usize - 1];
                    recvd += r_usize;
                }
            }
            if tag == TAG_CLIENT && (bits & EPOLLOUT) != 0 && sent < total_bytes {
                loop {
                    if sent >= total_bytes {
                        break;
                    }
                    let off = sent % bulk_chunk_bytes;
                    let want = (total_bytes - sent).min(bulk_chunk_bytes - off);
                    let w = unsafe {
                        write(cfd, tx_chunk[off..].as_ptr().cast::<c_void>(), want)
                    };
                    if w < 0 {
                        let err = last_errno();
                        if err == EAGAIN {
                            break;
                        }
                        if err == EINTR {
                            continue;
                        }
                        return 45;
                    }
                    if w == 0 {
                        return 46;
                    }
                    sent += w as usize;
                }
                if sent >= total_bytes {
                    let _ = unsafe { epoll_ctl(epfd, EPOLL_CTL_DEL, cfd, std::ptr::null()) };
                }
            }
        }
    }
    let bulk_ns = now_ns().saturating_sub(t0);
    std::hint::black_box(checksum);

    let _ = unsafe { close(sfd) };
    let _ = unsafe { close(cfd) };
    let _ = unsafe { close(lfd) };
    let _ = unsafe { close(epfd) };

    emit_result(
        b"loopback",
        &mut samples[..rtt_iters],
        total_bytes as u64,
        bulk_ns,
    )
}

fn run_external(
    ip: [u8; 4],
    port: u16,
    rtt_warmup: usize,
    rtt_iters: usize,
    bulk_chunks: usize,
    bulk_chunk_bytes: usize,
) -> c_int {
    if rtt_iters == 0 || rtt_iters > MAX_RTT_SAMPLES || bulk_chunk_bytes == 0 || bulk_chunk_bytes > MAX_CHUNK {
        return 2;
    }

    let fd = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if fd < 3 || !set_nodelay(fd) {
        return 50;
    }
    let peer = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: port.to_be(),
        sin_addr: ip,
        sin_zero: [0; 8],
    };
    if unsafe { connect(fd, &peer, 16) } != 0 {
        return 51;
    }

    let epfd = unsafe { epoll_create1(EPOLL_CLOEXEC) };
    if epfd < 0 {
        return 52;
    }
    let ev_in = EpollEvent {
        events: EPOLLIN,
        data: TAG_CLIENT,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, fd, &ev_in) } != 0 {
        return 53;
    }

    // Phase A: 64 B echo RTT over blocking write + epoll_pwait + read.
    let mut samples = [0u64; MAX_RTT_SAMPLES];
    let mut tx = [0x5Au8; 64];
    let mut rx = [0u8; 64];

    for i in 0..(rtt_warmup + rtt_iters) {
        tx[0] = (i & 0xff) as u8;
        tx[63] = ((i >> 8) & 0xff) as u8;

        let t0 = now_ns();
        let mut woff = 0usize;
        while woff < 64 {
            let w = unsafe { write(fd, tx[woff..].as_ptr().cast::<c_void>(), 64 - woff) };
            if w < 0 {
                if last_errno() == EINTR {
                    continue;
                }
                return 54;
            }
            if w == 0 {
                return 55;
            }
            woff += w as usize;
        }

        let mut got = 0usize;
        while got < 64 {
            let mut ev = EpollEvent { events: 0, data: 0 };
            let n = unsafe { epoll_pwait(epfd, &mut ev, 1, 5000, std::ptr::null()) };
            if n < 0 {
                if last_errno() == EINTR {
                    continue;
                }
                return 56;
            }
            if n != 1 {
                return 57;
            }
            let r = unsafe { read(fd, rx[got..].as_mut_ptr().cast::<c_void>(), 64 - got) };
            if r < 0 {
                if last_errno() == EINTR {
                    continue;
                }
                return 58;
            }
            if r == 0 {
                return 59;
            }
            got += r as usize;
        }
        let dt = now_ns().saturating_sub(t0);
        if rx != tx {
            return 60;
        }
        if i >= rtt_warmup {
            samples[i - rtt_warmup] = dt;
        }
    }

    // Phase B: full-duplex bulk echo (`bulk_chunks * bulk_chunk_bytes` sent & echoed back).
    let fl = unsafe { fcntl(fd, F_GETFL, 0) };
    if fl < 0 || unsafe { fcntl(fd, F_SETFL, fl | O_NONBLOCK) } != 0 {
        return 61;
    }
    let ev_rw = EpollEvent {
        events: EPOLLIN | EPOLLOUT,
        data: TAG_CLIENT,
    };
    if unsafe { epoll_ctl(epfd, EPOLL_CTL_MOD, fd, &ev_rw) } != 0 {
        return 62;
    }

    let total_bytes = bulk_chunks * bulk_chunk_bytes;
    let mut tx_chunk = [0u8; MAX_CHUNK];
    for (idx, slot) in tx_chunk[..bulk_chunk_bytes].iter_mut().enumerate() {
        *slot = ((idx.wrapping_mul(197).wrapping_add(31)) & 0xff) as u8;
    }
    let mut rx_chunk = [0u8; MAX_CHUNK];

    let mut sent = 0usize;
    let mut recvd = 0usize;
    let mut checksum = 0u8;
    let t0 = now_ns();

    while recvd < total_bytes {
        let mut ev = EpollEvent { events: 0, data: 0 };
        let n = unsafe { epoll_pwait(epfd, &mut ev, 1, 5000, std::ptr::null()) };
        if n < 0 {
            if last_errno() == EINTR {
                continue;
            }
            return 63;
        }
        if n != 1 {
            return 64;
        }
        let bits = ev.events;
        if (bits & (EPOLLERR | EPOLLHUP)) != 0 && (bits & EPOLLIN) == 0 {
            return 65;
        }
        if (bits & EPOLLIN) != 0 {
            loop {
                if recvd >= total_bytes {
                    break;
                }
                let want = (total_bytes - recvd).min(bulk_chunk_bytes);
                let r = unsafe { read(fd, rx_chunk.as_mut_ptr().cast::<c_void>(), want) };
                if r < 0 {
                    let err = last_errno();
                    if err == EAGAIN {
                        break;
                    }
                    if err == EINTR {
                        continue;
                    }
                    return 66;
                }
                if r == 0 {
                    return 67;
                }
                let r_usize = r as usize;
                checksum ^= rx_chunk[0] ^ rx_chunk[r_usize - 1];
                recvd += r_usize;
            }
        }
        if (bits & EPOLLOUT) != 0 && sent < total_bytes {
            loop {
                if sent >= total_bytes {
                    break;
                }
                let off = sent % bulk_chunk_bytes;
                let want = (total_bytes - sent).min(bulk_chunk_bytes - off);
                let w = unsafe { write(fd, tx_chunk[off..].as_ptr().cast::<c_void>(), want) };
                if w < 0 {
                    let err = last_errno();
                    if err == EAGAIN {
                        break;
                    }
                    if err == EINTR {
                        continue;
                    }
                    return 68;
                }
                if w == 0 {
                    return 69;
                }
                sent += w as usize;
            }
            if sent >= total_bytes {
                let ev_ro = EpollEvent {
                    events: EPOLLIN,
                    data: TAG_CLIENT,
                };
                if unsafe { epoll_ctl(epfd, EPOLL_CTL_MOD, fd, &ev_ro) } != 0 {
                    return 70;
                }
            }
        }
    }
    let bulk_ns = now_ns().saturating_sub(t0);
    std::hint::black_box(checksum);

    let _ = unsafe { close(epfd) };
    let _ = unsafe { close(fd) };

    emit_result(
        b"external",
        &mut samples[..rtt_iters],
        total_bytes as u64,
        bulk_ns,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const u8) -> c_int {
    if argc < 2 {
        return 1;
    }
    let mode = cstr_bytes(unsafe { *argv.add(1) });
    if mode == b"loopback" {
        if argc != 6 {
            return 1;
        }
        let Some(warmup) = parse_usize(cstr_bytes(unsafe { *argv.add(2) })) else {
            return 1;
        };
        let Some(iters) = parse_usize(cstr_bytes(unsafe { *argv.add(3) })) else {
            return 1;
        };
        let Some(chunks) = parse_usize(cstr_bytes(unsafe { *argv.add(4) })) else {
            return 1;
        };
        let Some(chunk_bytes) = parse_usize(cstr_bytes(unsafe { *argv.add(5) })) else {
            return 1;
        };
        return run_loopback(warmup, iters, chunks, chunk_bytes);
    }
    if mode == b"external" {
        if argc != 8 {
            return 1;
        }
        let Some(ip) = parse_ipv4(cstr_bytes(unsafe { *argv.add(2) })) else {
            return 1;
        };
        let Some(port_u) = parse_usize(cstr_bytes(unsafe { *argv.add(3) })) else {
            return 1;
        };
        if port_u == 0 || port_u > u16::MAX as usize {
            return 1;
        }
        let Some(warmup) = parse_usize(cstr_bytes(unsafe { *argv.add(4) })) else {
            return 1;
        };
        let Some(iters) = parse_usize(cstr_bytes(unsafe { *argv.add(5) })) else {
            return 1;
        };
        let Some(chunks) = parse_usize(cstr_bytes(unsafe { *argv.add(6) })) else {
            return 1;
        };
        let Some(chunk_bytes) = parse_usize(cstr_bytes(unsafe { *argv.add(7) })) else {
            return 1;
        };
        return run_external(ip, port_u as u16, warmup, iters, chunks, chunk_bytes);
    }
    1
}
"#;

    fn compile_guest_bench(tmp_dir: &Path) -> (PathBuf, Vec<u8>) {
        let src_path = tmp_dir.join("guest_tcp_bench.rs");
        let bin_path = tmp_dir.join("guest_tcp_bench");
        let stderr_path = tmp_dir.join("rustc.stderr");
        fs::write(&src_path, GUEST_TCP_BENCH_SRC).expect("write guest_tcp_bench.rs");
        let stderr_file = fs::File::create(&stderr_path).expect("create rustc.stderr");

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
            .expect("spawn rustc for guest_tcp_bench");

        let mut guard = ChildGuard(Some(child));
        let status = guard.wait_with_timeout(COMPILE_TIMEOUT, "rustc guest_tcp_bench");
        if !status.success() {
            let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("rustc failed to compile guest_tcp_bench ({status}):\n{stderr}");
        }
        let _ = fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755));
        let elf = fs::read(&bin_path).expect("read compiled guest_tcp_bench ELF");
        (bin_path, elf)
    }

    // ========================================================================
    // Runners: Native Linux, gVisor `runsc`, rvisor Loopback, rvisor 4-Layer
    // ========================================================================

    fn detect_runsc() -> Option<String> {
        let child = match Command::new("runsc")
            .arg("--version")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return None,
        };
        let mut guard = ChildGuard(Some(child));
        let mut child_out = {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let c = guard.0.as_mut().expect("runsc child");
                if c.try_wait().ok().flatten().is_some() {
                    break guard.0.take().unwrap();
                }
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
        };
        let mut out = String::new();
        if let Some(mut stdout) = child_out.stdout.take() {
            let _ = stdout.read_to_string(&mut out);
        }
        let status = child_out.wait().ok()?;
        if !status.success() {
            return None;
        }
        let cleaned = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    }

    fn run_subprocess_guest(
        tmp_dir: &Path,
        program: &Path,
        args: &[String],
        expected_mode: &str,
        label: &str,
    ) -> BenchSample {
        static OUT_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = OUT_SEQ.fetch_add(1, Ordering::Relaxed);
        let stdout_path = tmp_dir.join(format!("out-{seq}.txt"));
        let stderr_path = tmp_dir.join(format!("err-{seq}.txt"));
        let stdout_file = fs::File::create(&stdout_path).expect("create stdout capture");
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr capture");

        let child = Command::new(program)
            .args(args)
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {label}: {e}"));

        let mut guard = ChildGuard(Some(child));
        let status = guard.wait_with_timeout(BENCH_TIMEOUT, label);
        let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
        let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
        let _ = fs::remove_file(&stdout_path);
        let _ = fs::remove_file(&stderr_path);

        assert!(
            status.success(),
            "{label} failed ({status})\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        parse_guest_result(&stdout, expected_mode)
    }

    fn run_rvisor_loopback<P: Platform + 'static>(
        platform: Arc<P>,
        platform_label: &str,
        guest_elf: &[u8],
        argv: &[&[u8]],
    ) -> BenchSample {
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
        vfs.register_file_ops(stdio_kind, Arc::new(BenchStdioFileOps));
        for expected_fd in 0..3u32 {
            let fd = vfs
                .create_anon_fd(&thread, &fds, stdio_kind, OpenFlags::RDWR, 0, 0)
                .expect("install stdio fd");
            assert_eq!(fd, expected_fd);
        }

        let guest_stack = Arc::new(NetStack::new(
            SandboxNetworkIdentity::new_default(SandboxId::new(3, next_job_seq())),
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
            &ElfLoadSpec::new(argv, &[]),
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
        host_state()
            .host
            .set_console_sink(Some(Arc::new(move |bytes| {
                sink_buf
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(bytes);
            })));

        let control = TaskControl::new(
            Arc::clone(&platform) as Arc<dyn Platform>,
            Arc::clone(&tasks),
            thread_group,
            vcpu,
        );
        let watchdog =
            WatchdogGuard::spawn(control.clone(), Arc::clone(&quiescence), BENCH_TIMEOUT);

        let mut hooks = NoopHooks;
        let services = RunLoopServices {
            vfs: Some(&vfs),
            fd_table: Some(&fds),
            fs_ctx: Some(fs_ctx),
            net: Some(&guest_net),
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
        .unwrap_or_else(|e| panic!("rvisor loopback failed on {platform_label}: {e:?}"));

        host_state().host.set_console_sink(None);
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

        let stdout = String::from_utf8_lossy(&console_buf.lock().unwrap()).into_owned();

        vfs.close_all_fds(&thread, &fds);
        vfs.unpin_fs_context(&thread, fs_ctx);
        let mut deferred = DeferredList::new();
        tasks.exit_task(outcome.owner, 0, &thread);
        let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
        tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
        mm.destroy_address_space(&thread, as_handle)
            .expect("destroy_address_space");
        drop(mm);
        assert_eq!(pool.live_frames(), 0, "[{platform_label}] leaked frames");

        parse_guest_result(&stdout, "loopback")
    }

    fn run_rvisor_external_4layer<P: Platform + 'static>(
        platform: Arc<P>,
        platform_label: &str,
        guest_elf: &[u8],
        argv: &[&[u8]],
    ) -> BenchSample {
        let region_id = 1u16;
        let tenant_id = 88u64;
        let network_id = 800u64;
        let job_id = JobId::new(1, next_job_seq());
        let shared_nat_ip = Ipv4Addr::new(203, 0, 113, 10);
        let peer_ip = Ipv4Addr::new(198, 51, 100, 10);
        let intra_key = Some([0x7Au8; 32]);

        let pool_cfg = PoolConfig::default();
        let allocator = Arc::new(RwLock::new(
            PortBlockAllocator::new(pool_cfg).expect("PortBlockAllocator::new"),
        ));
        let grant = {
            let mut alloc = allocator.write().unwrap();
            alloc
                .register_address(PoolId::Shared, shared_nat_ip, region_id)
                .expect("register shared ip");
            alloc
                .allocate_block(PoolId::Shared, job_id, 1_000)
                .expect("allocate block")
        };

        let peer_udp = UdpSocket::bind("127.0.0.1:0").expect("bind peer udp");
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

        let (shm_port, warden_nic) = SharedMemNicPort::pair().expect("SharedMemNicPort::pair");
        let shm_port = Arc::new(shm_port);
        let _sw_ipv6 = switch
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
            .expect("register sandbox");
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
        vfs.register_file_ops(stdio_kind, Arc::new(BenchStdioFileOps));
        for expected_fd in 0..3u32 {
            let fd = vfs
                .create_anon_fd(&thread, &fds, stdio_kind, OpenFlags::RDWR, 0, 0)
                .expect("install stdio fd");
            assert_eq!(fd, expected_fd);
        }

        let guest_ident =
            SandboxNetworkIdentity::new_default(NetJobId::new(job_id.shard, job_id.sequence));
        assert_eq!(guest_ident.local_ipv4, DEFAULT_LOCAL_IPV4);
        // Size TCP windows to 64 KiB (~44 MSS segments = ~100 KiB kernel sk_buffs) so
        // full-duplex bursts stay within Linux's default 212 KiB UDP SO_RCVBUF on the
        // loopback Switch <-> EdgeUdpNode <-> peer UDP sockets.
        let ext_tcp_cfg = TcpConfig {
            default_rcvbuf: 64 * 1024,
            default_sndbuf: 64 * 1024,
            max_rcvbuf: 64 * 1024,
            max_sndbuf: 64 * 1024,
            enable_rcv_autotuning: false,
            ..Default::default()
        };
        let guest_stack = Arc::new(NetStack::new(guest_ident, 4, ext_tcp_cfg));
        guest_stack.add_egress_block(EgressPortBlock::from_placement_u64(
            grant.to_placement_u64(),
            region_id,
            pool_cfg.port_start,
        ));
        let guest_net = NetSubsystem::new(guest_stack);
        guest_net.register_with_vfs(&vfs);

        let nic_driver = Arc::new(NetSubsystemNicDriver::new(Arc::clone(&guest_net)));
        let mut warden_pump = WardenShmNicPump::spawn(
            warden_nic,
            nic_driver as Arc<dyn WardenNicDriver>,
            WardenNicPumpConfig::default(),
        )
        .expect("WardenShmNicPump::spawn");
        guest_net.set_tx_waker(Some(warden_pump.tx_waker()));

        let peer_ident = SandboxNetworkIdentity::new(
            SandboxId::new(99, next_job_seq()),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            peer_ip,
            SandboxEpoch::INITIAL,
        );
        let peer_stack = Arc::new(NetStack::new(peer_ident, 4, ext_tcp_cfg));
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
            &ElfLoadSpec::new(argv, &[]),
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
        host_state()
            .host
            .set_console_sink(Some(Arc::new(move |bytes| {
                sink_buf
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(bytes);
            })));

        let control = TaskControl::new(
            Arc::clone(&platform) as Arc<dyn Platform>,
            Arc::clone(&tasks),
            thread_group,
            vcpu,
        );
        let mut switch_pump = SwitchPumpGuard::spawn(Arc::clone(&switch));
        let mut peer_guard = InternetPeerEchoGuard::spawn(
            peer_udp,
            edge.internet_addr(),
            Arc::clone(&peer_stack),
            peer_listener,
        );
        let watchdog =
            WatchdogGuard::spawn(control.clone(), Arc::clone(&quiescence), BENCH_TIMEOUT);

        let mut hooks = NoopHooks;
        let services = RunLoopServices {
            vfs: Some(&vfs),
            fd_table: Some(&fds),
            fs_ctx: Some(fs_ctx),
            net: Some(&guest_net),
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
        .unwrap_or_else(|e| panic!("rvisor 4-layer failed on {platform_label}: {e:?}"));

        host_state().host.set_console_sink(None);
        let _ = platform.destroy_vcpu(vcpu);
        control.notify_exited(outcome.exit);
        let watchdog_fired = watchdog.disarm();

        guest_net.set_tx_waker(None);
        warden_pump.shutdown();
        switch_pump.stop_and_join();
        peer_guard.stop_and_join();
        edge.shutdown();

        assert!(
            !watchdog_fired,
            "[{platform_label}] 4-layer external guest timed out"
        );
        assert_eq!(
            outcome.exit,
            TaskExit::GroupExited(0),
            "[{platform_label}] 4-layer external guest exited nonzero: {:?}",
            outcome.exit
        );

        let stdout = String::from_utf8_lossy(&console_buf.lock().unwrap()).into_owned();

        vfs.close_all_fds(&thread, &fds);
        vfs.unpin_fs_context(&thread, fs_ctx);
        let mut deferred = DeferredList::new();
        tasks.exit_task(outcome.owner, 0, &thread);
        let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
        tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
        mm.destroy_address_space(&thread, as_handle)
            .expect("destroy_address_space");
        drop(mm);
        assert_eq!(pool.live_frames(), 0, "[{platform_label}] leaked frames");

        parse_guest_result(&stdout, "external")
    }

    // ========================================================================
    // Summary Formatting
    // ========================================================================

    fn print_summary_row(name: &str, samples: Option<&[BenchSample]>, empty_reason: &str) {
        let Some(rows) = samples else {
            println!("| {name} | — ({empty_reason}) | — | — | — |");
            return;
        };
        let (p50_m, p50_lo, p50_hi) = med_min_max(rows.iter().map(|s| s.rtt_p50_us).collect());
        let (p99_m, p99_lo, p99_hi) = med_min_max(rows.iter().map(|s| s.rtt_p99_us).collect());
        let (mbps_m, mbps_lo, mbps_hi) = med_min_max(rows.iter().map(|s| s.bulk_mbps).collect());
        let (mibs_m, mibs_lo, mibs_hi) = med_min_max(rows.iter().map(|s| s.bulk_mib_s).collect());
        println!(
            "| {name} | **{p50_m:.2} us** `[{p50_lo:.2}–{p50_hi:.2}]` | **{p99_m:.2} us** `[{p99_lo:.2}–{p99_hi:.2}]` | **{mbps_m:.1} Mbps** `[{mbps_lo:.1}–{mbps_hi:.1}]` | **{mibs_m:.1} MiB/s** `[{mibs_lo:.1}–{mibs_hi:.1}]` |"
        );
    }

    pub fn run() {
        let tmp = TempDirGuard::new("rvisor-guest-tcp-3col");
        let (guest_bin_path, guest_elf) = compile_guest_bench(&tmp.0);
        let state = host_state();
        let runsc_version = detect_runsc();

        println!(
            "=== End-to-End 3-Column Live Guest TCP Benchmark (native Linux | gVisor runsc | rvisor) ==="
        );
        println!("trials={TRIALS}");
        println!(
            "workload1_loopback: rtt_warmup={LO_RTT_WARMUP} rtt_iters={LO_RTT_ITERS} (64 B ping-pong), bulk={LO_BULK_CHUNKS}x{LO_BULK_CHUNK_BYTES} B ({} MiB)",
            (LO_BULK_CHUNKS * LO_BULK_CHUNK_BYTES) / (1024 * 1024)
        );
        println!(
            "workload2_external: rtt_warmup={EXT_RTT_WARMUP} rtt_iters={EXT_RTT_ITERS} (64 B echo), bulk={EXT_BULK_CHUNKS}x{EXT_BULK_CHUNK_BYTES} B ({} MiB sent + echoed)",
            (EXT_BULK_CHUNKS * EXT_BULK_CHUNK_BYTES) / (1024 * 1024)
        );
        match &runsc_version {
            Some(ver) => println!("runsc_version: {ver}"),
            None => println!("runsc_version: unavailable (not found in PATH)"),
        }
        println!("kvm_available: {}", state.kvm.is_some());

        // --------------------------------------------------------------------
        // Workload 1: In-Sandbox Loopback TCP (127.0.0.1) — 3 interleaved trials
        // --------------------------------------------------------------------
        println!(
            "\n=== Workload 1: In-Sandbox Loopback TCP (127.0.0.1) — Per-Trial Raw Output ==="
        );

        let lo_args_str: Vec<String> = vec![
            "loopback".to_owned(),
            LO_RTT_WARMUP.to_string(),
            LO_RTT_ITERS.to_string(),
            LO_BULK_CHUNKS.to_string(),
            LO_BULK_CHUNK_BYTES.to_string(),
        ];
        let lo_argv_owned: Vec<Vec<u8>> = std::iter::once(b"/bin/guest_tcp_bench".to_vec())
            .chain(lo_args_str.iter().map(|s| s.as_bytes().to_vec()))
            .collect();
        let lo_argv_refs: Vec<&[u8]> = lo_argv_owned.iter().map(Vec::as_slice).collect();

        let mut w1_native = Vec::with_capacity(TRIALS);
        let mut w1_runsc = Vec::with_capacity(TRIALS);
        let mut w1_systrap = Vec::with_capacity(TRIALS);
        let mut w1_kvm = Vec::with_capacity(TRIALS);
        let mut w1_ptrace = Vec::with_capacity(TRIALS);

        for trial in 1..=TRIALS {
            let s_native = run_subprocess_guest(
                &tmp.0,
                &guest_bin_path,
                &lo_args_str,
                "loopback",
                "native loopback",
            );
            println!(
                "  trial {trial} | {:<32} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                "native Linux",
                s_native.rtt_p50_us,
                s_native.rtt_p99_us,
                s_native.rtt_avg_us,
                s_native.bulk_mbps,
                s_native.bulk_mib_s,
                s_native.bulk_ms,
            );
            w1_native.push(s_native);

            if runsc_version.is_some() {
                let mut runsc_args = vec![
                    "--platform=systrap".to_owned(),
                    "--rootless".to_owned(),
                    "--ignore-cgroups".to_owned(),
                    "--network=none".to_owned(),
                    "do".to_owned(),
                    "-quiet".to_owned(),
                    guest_bin_path.to_string_lossy().into_owned(),
                ];
                runsc_args.extend(lo_args_str.iter().cloned());
                let s_runsc = run_subprocess_guest(
                    &tmp.0,
                    Path::new("runsc"),
                    &runsc_args,
                    "loopback",
                    "runsc loopback",
                );
                println!(
                    "  trial {trial} | {:<32} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                    "runsc (systrap, --network=none)",
                    s_runsc.rtt_p50_us,
                    s_runsc.rtt_p99_us,
                    s_runsc.rtt_avg_us,
                    s_runsc.bulk_mbps,
                    s_runsc.bulk_mib_s,
                    s_runsc.bulk_ms,
                );
                w1_runsc.push(s_runsc);
            }

            let s_sys = run_rvisor_loopback(
                Arc::clone(&state.systrap),
                "SeccompTrapPlatform",
                &guest_elf,
                &lo_argv_refs,
            );
            println!(
                "  trial {trial} | {:<32} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                "rvisor (SeccompTrapPlatform)",
                s_sys.rtt_p50_us,
                s_sys.rtt_p99_us,
                s_sys.rtt_avg_us,
                s_sys.bulk_mbps,
                s_sys.bulk_mib_s,
                s_sys.bulk_ms,
            );
            w1_systrap.push(s_sys);

            if let Some(kvm) = &state.kvm {
                let s_kvm =
                    run_rvisor_loopback(Arc::clone(kvm), "KvmPlatform", &guest_elf, &lo_argv_refs);
                println!(
                    "  trial {trial} | {:<32} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                    "rvisor (KvmPlatform)",
                    s_kvm.rtt_p50_us,
                    s_kvm.rtt_p99_us,
                    s_kvm.rtt_avg_us,
                    s_kvm.bulk_mbps,
                    s_kvm.bulk_mib_s,
                    s_kvm.bulk_ms,
                );
                w1_kvm.push(s_kvm);
            }

            let s_pt = run_rvisor_loopback(
                Arc::clone(&state.ptrace),
                "PtracePlatform",
                &guest_elf,
                &lo_argv_refs,
            );
            println!(
                "  trial {trial} | {:<32} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                "rvisor (PtracePlatform)",
                s_pt.rtt_p50_us,
                s_pt.rtt_p99_us,
                s_pt.rtt_avg_us,
                s_pt.bulk_mbps,
                s_pt.bulk_mib_s,
                s_pt.bulk_ms,
            );
            w1_ptrace.push(s_pt);
        }

        // --------------------------------------------------------------------
        // Workload 2: External TCP Peer (Host Echo vs Full 4-Layer rvisor Path)
        // --------------------------------------------------------------------
        println!(
            "\n=== Workload 2: External TCP Peer (Host Loopback Peer vs Full 4-Layer rvisor Path) — Per-Trial Raw Output ==="
        );

        let host_echo = HostTcpEchoServerGuard::spawn();
        let host_port_str = host_echo.addr.port().to_string();

        let host_ext_args: Vec<String> = vec![
            "external".to_owned(),
            "127.0.0.1".to_owned(),
            host_port_str,
            EXT_RTT_WARMUP.to_string(),
            EXT_RTT_ITERS.to_string(),
            EXT_BULK_CHUNKS.to_string(),
            EXT_BULK_CHUNK_BYTES.to_string(),
        ];

        let rvisor_ext_args: Vec<String> = vec![
            "external".to_owned(),
            "198.51.100.10".to_owned(),
            PEER_PORT.to_string(),
            EXT_RTT_WARMUP.to_string(),
            EXT_RTT_ITERS.to_string(),
            EXT_BULK_CHUNKS.to_string(),
            EXT_BULK_CHUNK_BYTES.to_string(),
        ];
        let rvisor_ext_argv_owned: Vec<Vec<u8>> = std::iter::once(b"/bin/guest_tcp_bench".to_vec())
            .chain(rvisor_ext_args.iter().map(|s| s.as_bytes().to_vec()))
            .collect();
        let rvisor_ext_argv_refs: Vec<&[u8]> =
            rvisor_ext_argv_owned.iter().map(Vec::as_slice).collect();

        let mut w2_native = Vec::with_capacity(TRIALS);
        let mut w2_runsc = Vec::with_capacity(TRIALS);
        let mut w2_systrap = Vec::with_capacity(TRIALS);
        let mut w2_kvm = Vec::with_capacity(TRIALS);

        for trial in 1..=TRIALS {
            let s_native = run_subprocess_guest(
                &tmp.0,
                &guest_bin_path,
                &host_ext_args,
                "external",
                "native external",
            );
            println!(
                "  trial {trial} | {:<40} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                "native Linux -> host TCP echo",
                s_native.rtt_p50_us,
                s_native.rtt_p99_us,
                s_native.rtt_avg_us,
                s_native.bulk_mbps,
                s_native.bulk_mib_s,
                s_native.bulk_ms,
            );
            w2_native.push(s_native);

            if runsc_version.is_some() {
                let mut runsc_args = vec![
                    "--platform=systrap".to_owned(),
                    "--rootless".to_owned(),
                    "--ignore-cgroups".to_owned(),
                    "--network=host".to_owned(),
                    "do".to_owned(),
                    "-quiet".to_owned(),
                    guest_bin_path.to_string_lossy().into_owned(),
                ];
                runsc_args.extend(host_ext_args.iter().cloned());
                let s_runsc = run_subprocess_guest(
                    &tmp.0,
                    Path::new("runsc"),
                    &runsc_args,
                    "external",
                    "runsc external",
                );
                println!(
                    "  trial {trial} | {:<40} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                    "runsc (systrap, --network=host)",
                    s_runsc.rtt_p50_us,
                    s_runsc.rtt_p99_us,
                    s_runsc.rtt_avg_us,
                    s_runsc.bulk_mbps,
                    s_runsc.bulk_mib_s,
                    s_runsc.bulk_ms,
                );
                w2_runsc.push(s_runsc);
            }

            let s_sys = run_rvisor_external_4layer(
                Arc::clone(&state.systrap),
                "SeccompTrapPlatform",
                &guest_elf,
                &rvisor_ext_argv_refs,
            );
            println!(
                "  trial {trial} | {:<40} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                "rvisor 4-layer (SeccompTrapPlatform)",
                s_sys.rtt_p50_us,
                s_sys.rtt_p99_us,
                s_sys.rtt_avg_us,
                s_sys.bulk_mbps,
                s_sys.bulk_mib_s,
                s_sys.bulk_ms,
            );
            w2_systrap.push(s_sys);

            if let Some(kvm) = &state.kvm {
                let s_kvm = run_rvisor_external_4layer(
                    Arc::clone(kvm),
                    "KvmPlatform",
                    &guest_elf,
                    &rvisor_ext_argv_refs,
                );
                println!(
                    "  trial {trial} | {:<40} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
                    "rvisor 4-layer (KvmPlatform)",
                    s_kvm.rtt_p50_us,
                    s_kvm.rtt_p99_us,
                    s_kvm.rtt_avg_us,
                    s_kvm.bulk_mbps,
                    s_kvm.bulk_mib_s,
                    s_kvm.bulk_ms,
                );
                w2_kvm.push(s_kvm);
            }
        }

        drop(host_echo);

        // --------------------------------------------------------------------
        // Markdown Summary Tables (3-Trial Median [min–max] Spread)
        // --------------------------------------------------------------------
        println!(
            "\n=== Summary Table — Workload 1: In-Sandbox Loopback TCP (127.0.0.1, 3-Trial Median [min–max]) ==="
        );
        println!(
            "| Runtime | 64 B RTT p50 | 64 B RTT p99 | 4 MiB Bulk (Mbps) | 4 MiB Bulk (MiB/s) |"
        );
        println!("|---|---:|---:|---:|---:|");
        print_summary_row("native Linux", Some(&w1_native), "");
        print_summary_row(
            "runsc (`--platform=systrap --network=none`)",
            if w1_runsc.is_empty() {
                None
            } else {
                Some(&w1_runsc)
            },
            "runsc not found in PATH",
        );
        print_summary_row("rvisor (`SeccompTrapPlatform`)", Some(&w1_systrap), "");
        print_summary_row(
            "rvisor (`KvmPlatform`)",
            if w1_kvm.is_empty() {
                None
            } else {
                Some(&w1_kvm)
            },
            "/dev/kvm unavailable",
        );
        print_summary_row("rvisor (`PtracePlatform`)", Some(&w1_ptrace), "");

        println!(
            "\n=== Summary Table — Workload 2: External TCP Peer (3-Trial Median [min–max]) ==="
        );
        println!(
            "Note: native Linux and runsc (--network=host) hit a direct host loopback TCP echo server;"
        );
        println!(
            "rvisor traverses the full 4-layer path (NetSubsystem NAT -> WardenShmNicPump -> Switch RVTN v2 HMAC-SHA256 -> EdgeUdpNode -> peer NetStack)."
        );
        println!(
            "| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2 MiB Echo Goodput (Mbps) | 2 MiB Echo Goodput (MiB/s) |"
        );
        println!("|---|---:|---:|---:|---:|");
        print_summary_row("native Linux -> host TCP echo", Some(&w2_native), "");
        print_summary_row(
            "runsc (`--platform=systrap --network=host`) -> host TCP echo",
            if w2_runsc.is_empty() {
                None
            } else {
                Some(&w2_runsc)
            },
            "runsc not found in PATH",
        );
        print_summary_row(
            "rvisor 4-layer (`SeccompTrapPlatform`, NAT+ShmNic+Switch+HMAC+Edge)",
            Some(&w2_systrap),
            "",
        );
        print_summary_row(
            "rvisor 4-layer (`KvmPlatform`, NAT+ShmNic+Switch+HMAC+Edge)",
            if w2_kvm.is_empty() {
                None
            } else {
                Some(&w2_kvm)
            },
            "/dev/kvm unavailable",
        );
    }
}
