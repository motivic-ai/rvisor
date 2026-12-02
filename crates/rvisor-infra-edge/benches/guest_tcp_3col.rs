#![forbid(unsafe_code)]

//! End-to-end 3-column live guest TCP benchmark (`native Linux` | `gVisor runsc` | `rvisor`)
//! with like-for-like `veth` (`mtu 1500`) comparison and layer-by-layer rvisor cost attribution.
//!
//! Compiles a single `#![no_main]` musl-static x86-64 guest ELF binary (`guest_tcp_bench`)
//! and executes the exact same binary across 3 interleaved back-to-back trials in two
//! workloads:
//!
//! 1. **Workload 1 — In-Sandbox Loopback TCP (`127.0.0.1`)**:
//!    - `native Linux` (direct host execution)
//!    - `runsc --platform=systrap --rootless --ignore-cgroups --network=none` (gVisor netstack `lo`)
//!    - `rvisor (SeccompTrapPlatform)`
//!    - `rvisor (KvmPlatform)` (when `/dev/kvm` is available)
//!    - `rvisor (PtracePlatform)`
//!    - `rvisor-warden binary (SeccompTrap)` and `(Kvm)`: the same ELF under
//!      `rvisor-warden --run` in its own process (`RVISOR_PLATFORM=systrap|kvm`)
//!
//! 2. **Workload 2 — External TCP Peer (Like-for-Like `veth mtu 1500` + Layer-by-Layer Attribution)**:
//!    - Row 1: `native Linux (loopback)` -> host TCP echo (`127.0.0.1`)
//!    - Row 2: `native Linux (veth mtu 1500)` -> external peer TCP echo (`10.200.0.1` across real 2-netns `veth0 <-> veth1`)
//!    - Row 3: `runsc (--platform=systrap --network=host)` -> host TCP echo (`127.0.0.1`, hostinet reference)
//!    - Row 4: `runsc (--platform=systrap --network=sandbox, veth mtu 1500)` -> external peer TCP echo (`10.200.0.1` across same `veth0 <-> veth1` via gVisor Go netstack `AF_PACKET`)
//!    - Row 5: `rvisor Layer 1 (SeccompTrapPlatform, direct NIC -> peer NetStack)`
//!    - Row 6: `rvisor Layer 2 (SeccompTrapPlatform, + WardenShmNicPump + Switch local)`
//!    - Row 6k: `rvisor Layer 2 (KvmPlatform)` (when `/dev/kvm` available)
//!    - Rows 6w: `rvisor-warden binary Layer 2 (SeccompTrap|Kvm)`: the Row 6 switch and peer,
//!      with the guest in `rvisor-warden --run --job-id --nic-socket`, which receives its
//!      `SharedMemNicPort` rings over `SCM_RIGHTS` (Layers 3/4 need egress port blocks the
//!      warden does not take yet)
//!    - Row 7: `rvisor Layer 3 (SeccompTrapPlatform, + NAT + Switch RVTN v2 plain UDP + EdgeUdpNode)`
//!    - Row 8: `rvisor Layer 4 (SeccompTrapPlatform, + RVTN v2 HMAC-SHA256 — Full Production Stack)`
//!    - Row 9: `rvisor Layer 1 (KvmPlatform, direct NIC -> peer NetStack)` (when `/dev/kvm` available)
//!    - Row 10: `rvisor Layer 4 (KvmPlatform, + RVTN v2 HMAC-SHA256 — Full Production Stack)` (when `/dev/kvm` available)
//!
//! All rvisor rows run unmodified `TcpConfig::default()` (`mtu = 1500`, `256 KiB -> 4 MiB`
//! receive autotuning) with `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` on `UdpTunnelTransport`,
//! `EdgeUdpNode`, and the external peer UDP socket.
//!
//! Run in optimized mode:
//! ```sh
//! cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
//! ```
//!
//! `GUEST_TCP_3COL_SNDBUF=<bytes>` makes both ends of the rvisor rows' Workload 2 connection
//! request that `SO_SNDBUF` (`2097152` gives 4 MiB, doubled as on Linux); the native and
//! `runsc` rows ignore it.
//!
//! The warden rows use `RVISOR_WARDEN_BIN` if set, else run
//! `cargo build --release -p rvisor-warden` first.
//!
//! Two-host real-NIC mode (`RVISOR_NET_ROLE=peer|guest|multihost_smoke`):
//! - Peer host:  `RVISOR_NET_ROLE=peer RVISOR_LISTEN=<peer_ip>:<port> cargo bench -p rvisor-infra-edge --bench guest_tcp_3col`
//! - Guest host: `RVISOR_NET_ROLE=guest RVISOR_NET_PEER_ADDR=<peer_ip>:<port> cargo bench -p rvisor-infra-edge --bench guest_tcp_3col`
//! - Local smoke: `RVISOR_NET_ROLE=multihost_smoke cargo bench -p rvisor-infra-edge --bench guest_tcp_3col`
//!
//! Multihost runs rvisor Layer 4 HMAC-SHA256 in-process; `rvisor-warden` binary rows remain
//! single-host Layer 2 until `rvisor-warden` accepts egress port blocks.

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
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::fs;
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::net::{
        Ipv4Addr, Ipv6Addr, SocketAddr as StdSocketAddr, TcpListener, TcpStream, UdpSocket,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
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
    use rvisor_kernel_core::{Platform, PlatformError, VcpuConfig, VcpuId, host, init_host};
    use rvisor_kernel_frames::ExtentPool;
    use rvisor_kernel_fs::{
        FdTable, FileKind, FileOpContext, FileOps, MemFs, MountFlags, OpenFlags, Vfs,
    };
    use rvisor_kernel_mm::{MmConfig, MmManager};
    use rvisor_kernel_net::abi::{AF_INET, AF_INET6, IPPROTO_TCP, SandboxEpoch};
    use rvisor_kernel_net::addr::{
        DEFAULT_CONTROL_PREFIX, DEFAULT_LOCAL_IPV4, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId,
        SandboxId, SandboxNetworkIdentity,
    };
    use rvisor_kernel_net::nat::EgressPortBlock;
    use rvisor_kernel_net::stack::NetStack;
    use rvisor_kernel_net::tcp::{
        RecoveryStats, SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId,
    };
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
        InMemoryLocationDirectory, IpCidr, LocationEntry, LocationLookup, ManualClock, MeshSet,
        MockUpstreamResolver, MonotonicClock, NicPort, RateLimits, SandboxRegistration,
        SharedMemNicPort, ShmNicError, Switch, SwitchConfig, UdpTunnelTransport, UpstreamResolver,
        WardenNicDriver, WardenNicPumpConfig, WardenShmNicPump,
    };

    const TRIALS: usize = 3;
    const BENCH_TIMEOUT: Duration = Duration::from_secs(30);
    const COMPILE_TIMEOUT: Duration = Duration::from_secs(30);
    const WARDEN_BUILD_TIMEOUT: Duration = Duration::from_secs(900);
    const LINUX_TCP_NODELAY: i32 = 1;
    const LINUX_SOL_SOCKET: i32 = 1;
    const LINUX_SO_SNDBUF: i32 = 7;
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
    const EXT_BULK_TOTAL_BYTES: u64 = (EXT_BULK_CHUNKS * EXT_BULK_CHUNK_BYTES) as u64;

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
        snd_mss: u64,
        a_retrans: u64,
        peer_retrans: Option<u64>,
        /// Segments each stack's PAWS check dropped: `(guest, peer)`.
        paws_drops: Option<(u64, u64)>,
        /// Fast recoveries and RTOs of each stack: `(guest, peer)`.
        recovery: Option<(RecoveryStats, RecoveryStats)>,
        shm_rx_drops: u64,
        udp_rcvbuf_drops: Option<u64>,
    }

    fn read_linux_udp_rcvbuf_errors() -> Option<u64> {
        let snmp = fs::read_to_string("/proc/net/snmp").ok()?;
        let mut lines = snmp.lines();
        while let Some(header) = lines.next() {
            if let Some(hdr_rest) = header.strip_prefix("Udp:") {
                let values = lines.next()?.strip_prefix("Udp:")?;
                let col_idx = hdr_rest
                    .split_whitespace()
                    .position(|name| name == "RcvbufErrors")?;
                return values.split_whitespace().nth(col_idx)?.parse().ok();
            }
        }
        None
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
        let mut snd_mss: u64 = 0;
        let mut retrans: u64 = 0;

        for tok in line.split_whitespace().skip(1) {
            if let Some((k, v)) = tok.split_once('=') {
                match k {
                    "mode" => mode = v,
                    "rtt_p50_ns" => rtt_p50_ns = v.parse().ok(),
                    "rtt_p99_ns" => rtt_p99_ns = v.parse().ok(),
                    "rtt_avg_ns" => rtt_avg_ns = v.parse().ok(),
                    "bulk_bytes" => bulk_bytes = v.parse().ok(),
                    "bulk_ns" => bulk_ns = v.parse().ok(),
                    "snd_mss" => snd_mss = v.parse().unwrap_or(0),
                    "retrans" => retrans = v.parse().unwrap_or(0),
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
            snd_mss,
            a_retrans: retrans,
            peer_retrans: None,
            paws_drops: None,
            recovery: None,
            shm_rx_drops: 0,
            udp_rcvbuf_drops: None,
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
    // Unprivileged 2-Netns `veth0 (10.200.0.1) <-> veth1 (10.200.0.2)` Guard
    // ========================================================================

    const VETH_HELPER_SCRIPT: &str = r#"
set -euo pipefail
VETH_DIR="$1"
GUEST_BIN="$2"
WARMUP="$3"
ITERS="$4"
CHUNKS="$5"
CHUNK_BYTES="$6"
PORT_FILE="$VETH_DIR/echo.port"
CHILD=""
ECHO_PID=""

cleanup() {
  if [ -n "$ECHO_PID" ]; then
    kill "$ECHO_PID" 2>/dev/null || true
  fi
  if [ -n "$CHILD" ]; then
    kill "$CHILD" 2>/dev/null || true
  fi
  wait 2>/dev/null || true
}
trap cleanup EXIT INT TERM HUP

ip link set lo up
ip link add veth0 type veth peer name veth1
ip link set veth0 mtu 1500
ip link set veth1 mtu 1500
ip addr add 10.200.0.1/24 dev veth0
ip link set veth0 up

"$GUEST_BIN" echo-server 10.200.0.1 "$PORT_FILE" </dev/null &
ECHO_PID=$!

PORT=""
for _ in $(seq 1 150); do
  if [ -s "$PORT_FILE" ]; then
    PORT=$(tr -d '[:space:]' < "$PORT_FILE")
    if [ -n "$PORT" ]; then
      break
    fi
  fi
  sleep 0.02
done
if [ -z "$PORT" ]; then
  echo "ERR echo-server failed to write port" >&2
  exit 1
fi

SELF_NETNS=$(readlink /proc/self/ns/net)
unshare -n sleep 300 </dev/null &
CHILD=$!
for _ in $(seq 1 150); do
  CHILD_NETNS=$(readlink "/proc/$CHILD/ns/net" 2>/dev/null || true)
  if [ -n "$CHILD_NETNS" ] && [ "$CHILD_NETNS" != "$SELF_NETNS" ]; then
    break
  fi
  sleep 0.02
done

ip link set veth1 netns "$CHILD"
nsenter -t "$CHILD" -n ip link set lo up
nsenter -t "$CHILD" -n ip link set veth1 mtu 1500
nsenter -t "$CHILD" -n ip addr add 10.200.0.2/24 dev veth1
nsenter -t "$CHILD" -n ip link set veth1 up

veth0_counters() {
  local line rest rxb rxp d1 d2 d3 d4 d5 d6 txb txp _
  while IFS= read -r line; do
    case "$line" in
      *veth0:*)
        rest="${line#*:}"
        read -r rxb rxp d1 d2 d3 d4 d5 d6 txb txp _ <<< "$rest"
        printf '%s %s %s %s\n' "$rxb" "$rxp" "$txb" "$txp"
        return 0
        ;;
    esac
  done < /proc/net/dev
  printf '0 0 0 0\n'
}

ensure_veth1_addr() {
  nsenter -t "$CHILD" -n ip link set lo up
  nsenter -t "$CHILD" -n ip link set veth1 mtu 1500 up
  nsenter -t "$CHILD" -n ip addr replace 10.200.0.2/24 dev veth1
}

echo "READY port=$PORT"

while read -r cmd a1 a2 a3 a4 a5; do
  case "$cmd" in
    NATIVE)
      ensure_veth1_addr
      read -r rx_b0 rx_p0 tx_b0 tx_p0 <<< "$(veth0_counters)"
      rc=0
      timeout 30s nsenter -t "$CHILD" -n "$GUEST_BIN" external 10.200.0.1 "$PORT" "$WARMUP" "$ITERS" "$CHUNKS" "$CHUNK_BYTES" </dev/null >"$a1" 2>"$a2" || rc=$?
      read -r rx_b1 rx_p1 tx_b1 tx_p1 <<< "$(veth0_counters)"
      echo "DONE rc=$rc rx_bytes=$((rx_b1 - rx_b0)) tx_bytes=$((tx_b1 - tx_b0)) rx_pkts=$((rx_p1 - rx_p0)) tx_pkts=$((tx_p1 - tx_p0))"
      ;;
    RUNSC)
      ensure_veth1_addr
      read -r rx_b0 rx_p0 tx_b0 tx_p0 <<< "$(veth0_counters)"
      rc=0
      timeout 30s nsenter -t "$CHILD" -n runsc --root="$a3" --platform=systrap --ignore-cgroups --network=sandbox run --bundle="$a2" "$a1" </dev/null >"$a4" 2>"$a5" || rc=$?
      read -r rx_b1 rx_p1 tx_b1 tx_p1 <<< "$(veth0_counters)"
      echo "DONE rc=$rc rx_bytes=$((rx_b1 - rx_b0)) tx_bytes=$((tx_b1 - tx_b0)) rx_pkts=$((rx_p1 - rx_p0)) tx_pkts=$((tx_p1 - tx_p0))"
      ;;
    QUIT)
      break
      ;;
    *)
      echo "DONE rc=99 rx_bytes=0 tx_bytes=0 rx_pkts=0 tx_pkts=0"
      ;;
  esac
done
"#;

    #[derive(Copy, Clone, Debug)]
    struct VethRunStats {
        rc: i32,
        rx_bytes: u64,
        tx_bytes: u64,
        rx_pkts: u64,
        tx_pkts: u64,
    }

    struct VethSandboxGuard {
        veth_dir: PathBuf,
        guest_bin: PathBuf,
        port: u16,
        stdin: Option<ChildStdin>,
        lines_rx: Receiver<String>,
        reader_thread: Option<JoinHandle<()>>,
        stderr_thread: Option<JoinHandle<String>>,
        child: Option<Child>,
    }

    impl VethSandboxGuard {
        fn try_spawn(tmp_dir: &Path, guest_bin: &Path) -> Result<Self, String> {
            let veth_dir = tmp_dir.join("veth-env");
            fs::create_dir_all(&veth_dir).map_err(|e| format!("mkdir veth-env: {e}"))?;
            let _ = fs::set_permissions(&veth_dir, fs::Permissions::from_mode(0o755));

            let mut child = Command::new("unshare")
                .args([
                    "-Urn",
                    "--pid",
                    "--fork",
                    "--mount-proc",
                    "--kill-child",
                    "bash",
                    "-c",
                    VETH_HELPER_SCRIPT,
                    "_",
                ])
                .arg(&veth_dir)
                .arg(guest_bin)
                .arg(EXT_RTT_WARMUP.to_string())
                .arg(EXT_RTT_ITERS.to_string())
                .arg(EXT_BULK_CHUNKS.to_string())
                .arg(EXT_BULK_CHUNK_BYTES.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("unshare/ip unavailable ({e})"))?;

            let stdin = child.stdin.take().ok_or("missing unshare stdin")?;
            let stdout = child.stdout.take().ok_or("missing unshare stdout")?;
            let stderr = child.stderr.take().ok_or("missing unshare stderr")?;

            let (tx, rx) = mpsc::channel::<String>();
            let reader_thread = thread::Builder::new()
                .name("rvisor-bench-veth-stdout".to_owned())
                .spawn(move || {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines().map_while(Result::ok) {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|e| format!("spawn veth stdout reader: {e}"))?;

            let stderr_thread = thread::Builder::new()
                .name("rvisor-bench-veth-stderr".to_owned())
                .spawn(move || {
                    let mut buf = String::new();
                    let mut r = stderr;
                    let _ = r.read_to_string(&mut buf);
                    buf
                })
                .map_err(|e| format!("spawn veth stderr reader: {e}"))?;

            let mut guard = Self {
                veth_dir,
                guest_bin: guest_bin.to_path_buf(),
                port: 0,
                stdin: Some(stdin),
                lines_rx: rx,
                reader_thread: Some(reader_thread),
                stderr_thread: Some(stderr_thread),
                child: Some(child),
            };

            let ready = guard
                .lines_rx
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| {
                    let err = guard.shutdown_and_collect_stderr();
                    format!("unshare/ip unavailable ({})", err.trim())
                })?;

            let port = ready
                .strip_prefix("READY port=")
                .and_then(|p| p.trim().parse::<u16>().ok())
                .ok_or_else(|| {
                    let err = guard.shutdown_and_collect_stderr();
                    format!("unshare/ip setup failed: ready={ready:?} stderr={err}")
                })?;

            guard.port = port;
            Ok(guard)
        }

        fn parse_done_line(line: &str) -> VethRunStats {
            let rest = line
                .strip_prefix("DONE ")
                .unwrap_or_else(|| panic!("unexpected veth helper response: {line:?}"));
            let mut rc = -1i32;
            let mut rx_bytes = 0u64;
            let mut tx_bytes = 0u64;
            let mut rx_pkts = 0u64;
            let mut tx_pkts = 0u64;
            for tok in rest.split_whitespace() {
                if let Some((k, v)) = tok.split_once('=') {
                    match k {
                        "rc" => rc = v.parse().unwrap_or(-1),
                        "rx_bytes" => rx_bytes = v.parse().unwrap_or(0),
                        "tx_bytes" => tx_bytes = v.parse().unwrap_or(0),
                        "rx_pkts" => rx_pkts = v.parse().unwrap_or(0),
                        "tx_pkts" => tx_pkts = v.parse().unwrap_or(0),
                        _ => {}
                    }
                }
            }
            VethRunStats {
                rc,
                rx_bytes,
                tx_bytes,
                rx_pkts,
                tx_pkts,
            }
        }

        fn run_native(&mut self, trial: usize) -> (BenchSample, VethRunStats) {
            let out_path = self.veth_dir.join(format!("native-t{trial}.out"));
            let err_path = self.veth_dir.join(format!("native-t{trial}.err"));
            let cmd = format!("NATIVE {} {}\n", out_path.display(), err_path.display());
            {
                let stdin = self.stdin.as_mut().expect("veth stdin");
                stdin
                    .write_all(cmd.as_bytes())
                    .expect("write NATIVE command");
                stdin.flush().expect("flush NATIVE command");
            }
            let line = self
                .lines_rx
                .recv_timeout(BENCH_TIMEOUT + Duration::from_secs(5))
                .expect("timed out waiting for native veth trial");
            let stats = Self::parse_done_line(&line);
            let stdout = fs::read_to_string(&out_path).unwrap_or_default();
            let stderr = fs::read_to_string(&err_path).unwrap_or_default();
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            assert_eq!(
                stats.rc, 0,
                "native Linux (veth mtu 1500) failed (rc={})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                stats.rc
            );
            let sample = parse_guest_result(&stdout, "external");
            assert!(
                stats.rx_bytes >= EXT_BULK_TOTAL_BYTES && stats.tx_bytes >= EXT_BULK_TOTAL_BYTES,
                "native Linux (veth) did not traverse veth0: {stats:?}"
            );
            assert!(
                sample.snd_mss > 0 && sample.snd_mss <= 1460,
                "native Linux (veth) expected mtu-1500 MSS <= 1460, got {}",
                sample.snd_mss
            );
            (sample, stats)
        }

        fn run_runsc_sandbox(&mut self, trial: usize) -> (BenchSample, VethRunStats) {
            let bundle_dir = self.veth_dir.join(format!("bundle-t{trial}"));
            let state_dir = self.veth_dir.join(format!("state-t{trial}"));
            fs::create_dir_all(&bundle_dir).expect("create runsc bundle dir");
            fs::create_dir_all(&state_dir).expect("create runsc state dir");
            let _ = fs::set_permissions(&bundle_dir, fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o755));

            let guest_bin_str = self.guest_bin.to_string_lossy();
            let config_json = format!(
                r#"{{
  "ociVersion": "1.0.0",
  "process": {{
    "terminal": false,
    "user": {{ "uid": 0, "gid": 0 }},
    "args": [
      "{guest_bin_str}",
      "external",
      "10.200.0.1",
      "{port}",
      "{warmup}",
      "{iters}",
      "{chunks}",
      "{chunk_bytes}"
    ],
    "env": ["PATH=/usr/sbin:/usr/bin:/sbin:/bin"],
    "cwd": "/"
  }},
  "root": {{ "path": "/", "readonly": true }},
  "linux": {{
    "namespaces": [
      {{ "type": "pid" }},
      {{ "type": "ipc" }},
      {{ "type": "uts" }},
      {{ "type": "mount" }},
      {{ "type": "network", "path": "/proc/self/ns/net" }}
    ]
  }}
}}
"#,
                port = self.port,
                warmup = EXT_RTT_WARMUP,
                iters = EXT_RTT_ITERS,
                chunks = EXT_BULK_CHUNKS,
                chunk_bytes = EXT_BULK_CHUNK_BYTES,
            );
            fs::write(bundle_dir.join("config.json"), config_json)
                .expect("write runsc OCI config.json");

            let cid = format!("rvisor-3col-{}-t{trial}", std::process::id());
            let out_path = self.veth_dir.join(format!("runsc-t{trial}.out"));
            let err_path = self.veth_dir.join(format!("runsc-t{trial}.err"));
            let cmd = format!(
                "RUNSC {cid} {} {} {} {}\n",
                bundle_dir.display(),
                state_dir.display(),
                out_path.display(),
                err_path.display()
            );
            {
                let stdin = self.stdin.as_mut().expect("veth stdin");
                stdin
                    .write_all(cmd.as_bytes())
                    .expect("write RUNSC command");
                stdin.flush().expect("flush RUNSC command");
            }
            let line = self
                .lines_rx
                .recv_timeout(BENCH_TIMEOUT + Duration::from_secs(5))
                .expect("timed out waiting for runsc --network=sandbox trial");
            let stats = Self::parse_done_line(&line);
            let stdout = fs::read_to_string(&out_path).unwrap_or_default();
            let stderr = fs::read_to_string(&err_path).unwrap_or_default();
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            assert_eq!(
                stats.rc, 0,
                "runsc --network=sandbox (veth mtu 1500) failed (rc={})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                stats.rc
            );
            let sample = parse_guest_result(&stdout, "external");
            assert!(
                stats.rx_bytes >= EXT_BULK_TOTAL_BYTES && stats.tx_bytes >= EXT_BULK_TOTAL_BYTES,
                "runsc --network=sandbox did not traverse veth0: {stats:?}"
            );
            assert!(
                sample.snd_mss > 0 && sample.snd_mss <= 1460,
                "runsc --network=sandbox expected mtu-1500 MSS <= 1460, got {}",
                sample.snd_mss
            );
            (sample, stats)
        }

        fn shutdown_and_collect_stderr(&mut self) -> String {
            if let Some(mut stdin) = self.stdin.take() {
                let _ = stdin.write_all(b"QUIT\n");
                let _ = stdin.flush();
            }
            if let Some(mut child) = self.child.take() {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    if child.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
            if let Some(h) = self.reader_thread.take() {
                let _ = h.join();
            }
            self.stderr_thread
                .take()
                .and_then(|h| h.join().ok())
                .unwrap_or_default()
        }
    }

    impl Drop for VethSandboxGuard {
        fn drop(&mut self) {
            let _ = self.shutdown_and_collect_stderr();
        }
    }

    // ========================================================================
    // Shared Peer NetStack Echo Server (Reused Across Layers 1, 2, 3, and 4)
    // ========================================================================

    struct PeerConnState {
        sock: TcpSocketId,
        pending_echo: VecDeque<u8>,
        eof_rx: bool,
    }

    struct PeerEchoState {
        peer_stack: Arc<NetStack>,
        peer_listener: TcpSocketId,
        conns: Vec<PeerConnState>,
        echo_buf: Vec<u8>,
        total_retrans: u64,
    }

    impl PeerEchoState {
        fn new(peer_stack: Arc<NetStack>, peer_listener: TcpSocketId) -> Self {
            Self {
                peer_stack,
                peer_listener,
                conns: Vec::new(),
                echo_buf: vec![0u8; 16_384],
                total_retrans: 0,
            }
        }

        fn record_and_close(&mut self, sock: TcpSocketId, now_us: u64) {
            if let Some(info) = self.peer_stack.tcp_engine().tcp_info(sock, now_us) {
                self.total_retrans = self
                    .total_retrans
                    .saturating_add(u64::from(info.tcpi_total_retrans));
            }
            let _ = self.peer_stack.tcp_close(sock, now_us);
        }

        fn step(&mut self, now_us: u64) {
            let nodelay_one = 1i32.to_ne_bytes();
            while let Ok((conn, _peer_addr)) = self.peer_stack.tcp_accept(self.peer_listener) {
                let _ = self.peer_stack.tcp_setsockopt(
                    conn,
                    IPPROTO_TCP,
                    LINUX_TCP_NODELAY,
                    &nodelay_one,
                    now_us,
                );
                let sndbuf = ext_sndbuf();
                if sndbuf > 0 {
                    let _ = self.peer_stack.tcp_setsockopt(
                        conn,
                        LINUX_SOL_SOCKET,
                        LINUX_SO_SNDBUF,
                        &sndbuf.to_ne_bytes(),
                        now_us,
                    );
                }
                self.conns.push(PeerConnState {
                    sock: conn,
                    pending_echo: VecDeque::new(),
                    eof_rx: false,
                });
            }

            let mut idx = 0usize;
            while idx < self.conns.len() {
                let mut close_conn = false;
                {
                    let conn = &mut self.conns[idx];
                    while !conn.pending_echo.is_empty() {
                        let (front, _) = conn.pending_echo.as_slices();
                        if front.is_empty() {
                            conn.pending_echo.make_contiguous();
                            continue;
                        }
                        match self.peer_stack.tcp_send(conn.sock, front, now_us) {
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

                    while !close_conn && !conn.eof_rx && conn.pending_echo.len() < 512 * 1024 {
                        match self
                            .peer_stack
                            .tcp_recv(conn.sock, &mut self.echo_buf, false, now_us)
                        {
                            Ok((0, _)) => {
                                conn.eof_rx = true;
                                break;
                            }
                            Ok((n, _)) => {
                                if conn.pending_echo.is_empty() {
                                    match self.peer_stack.tcp_send(
                                        conn.sock,
                                        &self.echo_buf[..n],
                                        now_us,
                                    ) {
                                        Ok((sent, _)) if sent < n => {
                                            conn.pending_echo.extend(&self.echo_buf[sent..n]);
                                        }
                                        Ok(_) => {}
                                        Err(Errno::EAGAIN) => {
                                            conn.pending_echo.extend(&self.echo_buf[..n]);
                                        }
                                        Err(_) => {
                                            close_conn = true;
                                        }
                                    }
                                } else {
                                    conn.pending_echo.extend(&self.echo_buf[..n]);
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
                    let removed = self.conns.swap_remove(idx);
                    self.record_and_close(removed.sock, now_us);
                } else {
                    idx += 1;
                }
            }
        }

        fn close_all_and_retrans(&mut self, now_us: u64) -> u64 {
            let remaining = std::mem::take(&mut self.conns);
            for conn in remaining {
                self.record_and_close(conn.sock, now_us);
            }
            self.total_retrans
        }
    }

    // ========================================================================
    // Layer 1 Direct In-Proc NIC Pump (Guest NetSubsystem <-> Peer NetStack)
    // ========================================================================

    struct DirectWakeState {
        lock: Mutex<(bool, bool)>, // (notified, stopped)
        cv: Condvar,
    }

    impl DirectWakeState {
        fn new() -> Self {
            Self {
                lock: Mutex::new((false, false)),
                cv: Condvar::new(),
            }
        }

        fn wake(&self) {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.0 = true;
            self.cv.notify_one();
        }

        fn stop(&self) {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.1 = true;
            self.cv.notify_all();
        }
    }

    struct DirectNicPeerGuard {
        wake: Arc<DirectWakeState>,
        handle: Option<JoinHandle<u64>>,
    }

    impl DirectNicPeerGuard {
        fn spawn(
            guest_net: Arc<NetSubsystem>,
            peer_stack: Arc<NetStack>,
            peer_listener: TcpSocketId,
        ) -> Self {
            let wake = Arc::new(DirectWakeState::new());
            let wake_bg = Arc::clone(&wake);
            let handle = thread::Builder::new()
                .name("rvisor-bench-l1-direct-nic".to_owned())
                .spawn(move || {
                    let start = Instant::now();
                    let mut peer = PeerEchoState::new(Arc::clone(&peer_stack), peer_listener);
                    let mut g_tx = VecTxSink::new();
                    let mut p_tx = VecTxSink::new();
                    let mut last_timer = Instant::now();

                    loop {
                        let mut did_work = false;
                        let now_us =
                            1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);

                        g_tx.clear();
                        let _ = guest_net.drain_nic_tx(&mut g_tx);
                        if !g_tx.frames.is_empty() {
                            did_work = true;
                            let batch: Vec<(NetNicMeta, &[u8])> = g_tx
                                .frames
                                .iter()
                                .map(|f| (f.meta, f.bytes.as_slice()))
                                .collect();
                            let _ = peer_stack.process_rx_batch(&batch, now_us);
                        }

                        peer.step(now_us);

                        p_tx.clear();
                        let _ = peer_stack.drain_tx_batch(&mut p_tx, now_us);
                        if !p_tx.frames.is_empty() {
                            did_work = true;
                            let batch: Vec<(NetNicMeta, &[u8])> = p_tx
                                .frames
                                .iter()
                                .map(|f| (f.meta, f.bytes.as_slice()))
                                .collect();
                            let _ = guest_net.process_nic_rx(&batch);
                        }

                        if last_timer.elapsed() >= Duration::from_millis(5) {
                            last_timer = Instant::now();
                            guest_net.poll_timers();
                            let _ = peer_stack.poll_timers(now_us);
                            peer.step(now_us);
                            did_work = true;
                        }

                        if did_work {
                            continue;
                        }

                        let mut st = wake_bg.lock.lock().unwrap_or_else(|e| e.into_inner());
                        if st.1 {
                            break;
                        }
                        if st.0 {
                            st.0 = false;
                            continue;
                        }
                        let (mut g, _) = wake_bg
                            .cv
                            .wait_timeout(st, Duration::from_millis(5))
                            .unwrap_or_else(|e| e.into_inner());
                        g.0 = false;
                        if g.1 {
                            break;
                        }
                    }

                    let now_us = 1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);
                    peer.close_all_and_retrans(now_us)
                })
                .expect("spawn direct NIC peer thread");

            Self {
                wake,
                handle: Some(handle),
            }
        }

        fn tx_waker(&self) -> Arc<dyn Fn() + Send + Sync> {
            let w = Arc::clone(&self.wake);
            Arc::new(move || w.wake())
        }

        fn finish(mut self) -> u64 {
            self.wake.stop();
            self.handle
                .take()
                .expect("direct peer handle")
                .join()
                .expect("direct peer panicked")
        }
    }

    impl Drop for DirectNicPeerGuard {
        fn drop(&mut self) {
            self.wake.stop();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    // ========================================================================
    // Production NIC Drivers + Switch Pump + Internet Peer Echo Guard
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

    /// Layer 2 peer-side [`WardenNicDriver`] running inside a real peer [`WardenShmNicPump`]
    /// attached to the local [`Switch`] via a second [`SharedMemNicPort`].
    struct PeerEchoNicDriver {
        start: Instant,
        peer_stack: Arc<NetStack>,
        state: Mutex<PeerEchoState>,
        pending_tx: Mutex<VecDeque<CapturedFrame>>,
    }

    impl PeerEchoNicDriver {
        fn new(peer_stack: Arc<NetStack>, peer_listener: TcpSocketId) -> Self {
            let state = PeerEchoState::new(Arc::clone(&peer_stack), peer_listener);
            Self {
                start: Instant::now(),
                peer_stack,
                state: Mutex::new(state),
                pending_tx: Mutex::new(VecDeque::new()),
            }
        }

        fn now_us(&self) -> u64 {
            1_000_000u64.saturating_add(self.start.elapsed().as_micros() as u64)
        }

        fn finish_retrans(&self) -> u64 {
            let now_us = self.now_us();
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.close_all_and_retrans(now_us)
        }
    }

    impl WardenNicDriver for PeerEchoNicDriver {
        fn process_rx_batch(&self, frames: &[(RingNicMeta, &[u8])]) {
            if frames.is_empty() {
                return;
            }
            let now_us = self.now_us();
            const STACK_CAP: usize = 64;
            if frames.len() <= STACK_CAP {
                let mut stack_batch = [(NetNicMeta::new(0, 0, 0), &[][..]); STACK_CAP];
                for (dst, &(meta, bytes)) in stack_batch.iter_mut().zip(frames.iter()) {
                    *dst = (ring_meta_to_net(meta), bytes);
                }
                let _ = self
                    .peer_stack
                    .process_rx_batch(&stack_batch[..frames.len()], now_us);
            } else {
                let heap_batch: Vec<(NetNicMeta, &[u8])> = frames
                    .iter()
                    .map(|&(meta, bytes)| (ring_meta_to_net(meta), bytes))
                    .collect();
                let _ = self.peer_stack.process_rx_batch(&heap_batch, now_us);
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.step(now_us);
        }

        fn drain_tx_batch(
            &self,
            emit: &mut dyn FnMut(RingNicMeta, &[u8]) -> Result<(), ShmNicError>,
        ) -> usize {
            let now_us = self.now_us();
            let mut sink = VecTxSink::new();
            let _ = self.peer_stack.drain_tx_batch(&mut sink, now_us);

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
            let now_us = self.now_us();
            let _ = self.peer_stack.poll_timers(now_us);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.step(now_us);
        }

        fn next_timer_wait(&self) -> Option<Duration> {
            Some(Duration::from_millis(5))
        }
    }

    /// Runs the switch on its own thread: the production event loop ([`Switch::run`]), or with
    /// `GUEST_TCP_3COL_SWITCH_LOOP=spin` the pre-event-loop pump (spin, yield, 50 us sleeps).
    struct SwitchPumpGuard {
        sw: Arc<Switch>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl SwitchPumpGuard {
        fn spawn(sw: Arc<Switch>) -> Self {
            let spin = std::env::var("GUEST_TCP_3COL_SWITCH_LOOP").is_ok_and(|v| v == "spin");
            let stop = Arc::new(AtomicBool::new(false));
            let (bg, stop_bg) = (Arc::clone(&sw), Arc::clone(&stop));
            let handle = thread::Builder::new()
                .name("rvisor-bench-switch-pump".to_owned())
                .spawn(move || {
                    if !spin {
                        bg.run();
                        return;
                    }
                    let mut idle_iters = 0u32;
                    while !stop_bg.load(Ordering::Acquire) {
                        if bg.poll_once() > 0 {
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
                sw,
                stop,
                handle: Some(handle),
            }
        }

        fn stop_and_join(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.sw.stop();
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

    struct InternetPeerEchoGuard {
        stop: Arc<AtomicBool>,
        peer_udp_addr: StdSocketAddr,
        handle: Option<JoinHandle<u64>>,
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
                    let mut peer = PeerEchoState::new(Arc::clone(&peer_stack), peer_listener);
                    let mut p_tx = VecTxSink::new();
                    let mut last_timer = Instant::now();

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

                        peer.step(now_us);

                        if last_timer.elapsed() >= Duration::from_millis(5) {
                            last_timer = Instant::now();
                            let _ = peer_stack.poll_timers(now_us);
                            peer.step(now_us);
                        }

                        p_tx.clear();
                        let _ = peer_stack.drain_tx_batch(&mut p_tx, now_us);
                        for f in &p_tx.frames {
                            let _ = peer_udp.send_to(&f.bytes, edge_internet_addr);
                        }
                    }

                    let now_us = 1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);
                    peer.close_all_and_retrans(now_us)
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

        fn finish(mut self) -> u64 {
            self.stop.store(true, Ordering::Release);
            self.wake_socket();
            self.handle
                .take()
                .expect("internet peer handle")
                .join()
                .expect("internet peer panicked")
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
const AF_INET6: c_int = 10;
const SOCK_STREAM: c_int = 1;
const SOCK_NONBLOCK: c_int = 0x800;
const SOCK_CLOEXEC: c_int = 0x80000;
const SOL_SOCKET: c_int = 1;
const SO_REUSEADDR: c_int = 2;
const SO_SNDBUF: c_int = 7;
const SO_ERROR: c_int = 4;
const IPPROTO_TCP: c_int = 6;
const TCP_NODELAY: c_int = 1;
const TCP_INFO: c_int = 11;
const O_WRONLY: c_int = 1;
const O_CREAT: c_int = 0o100;
const O_TRUNC: c_int = 0o1000;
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

#[repr(C)]
struct SockAddrIn6 {
    sin6_family: u16,
    sin6_port: u16,
    sin6_flowinfo: u32,
    sin6_addr: [u8; 16],
    sin6_scope_id: u32,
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
    fn bind(fd: c_int, addr: *const c_void, addrlen: u32) -> c_int;
    fn listen(fd: c_int, backlog: c_int) -> c_int;
    fn connect(fd: c_int, addr: *const c_void, addrlen: u32) -> c_int;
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
    fn open(pathname: *const u8, flags: c_int, ...) -> c_int;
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

fn parse_hex_group(s: &[u8]) -> Option<u16> {
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let mut v = 0u16;
    for &b in s {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        v = (v << 4) | d;
    }
    Some(v)
}

fn parse_ipv6_groups(s: &[u8], out: &mut [u16; 8]) -> Option<usize> {
    if s.is_empty() {
        return Some(0);
    }
    let mut count = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= s.len() {
        if i == s.len() || s[i] == b':' {
            if count >= 8 {
                return None;
            }
            out[count] = parse_hex_group(&s[start..i])?;
            count += 1;
            start = i + 1;
        }
        i += 1;
    }
    Some(count)
}

fn parse_ipv6(s: &[u8]) -> Option<[u8; 16]> {
    let mut double_colon: Option<usize> = None;
    let mut i = 0usize;
    while i + 1 < s.len() {
        if s[i] == b':' && s[i + 1] == b':' {
            if double_colon.is_some() {
                return None;
            }
            double_colon = Some(i);
            i += 2;
        } else {
            i += 1;
        }
    }

    let mut groups = [0u16; 8];
    if let Some(pos) = double_colon {
        let mut left = [0u16; 8];
        let mut right = [0u16; 8];
        let l_cnt = parse_ipv6_groups(&s[..pos], &mut left)?;
        let r_cnt = parse_ipv6_groups(&s[pos + 2..], &mut right)?;
        if l_cnt + r_cnt >= 8 {
            return None;
        }
        groups[..l_cnt].copy_from_slice(&left[..l_cnt]);
        let r_start = 8 - r_cnt;
        groups[r_start..].copy_from_slice(&right[..r_cnt]);
    } else {
        let cnt = parse_ipv6_groups(s, &mut groups)?;
        if cnt != 8 {
            return None;
        }
    }

    let mut out = [0u8; 16];
    for (idx, &g) in groups.iter().enumerate() {
        let b = g.to_be_bytes();
        out[idx * 2] = b[0];
        out[idx * 2 + 1] = b[1];
    }
    Some(out)
}

struct LineBuf {
    buf: [u8; 320],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self {
            buf: [0u8; 320],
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

    fn flush_fd(&self, fd: c_int) -> bool {
        let mut off = 0usize;
        while off < self.len {
            let n = unsafe {
                write(
                    fd,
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

fn set_sndbuf(fd: c_int, bytes: usize) -> bool {
    let v = bytes as c_int;
    bytes == 0
        || unsafe {
            setsockopt(
                fd,
                SOL_SOCKET,
                SO_SNDBUF,
                (&v as *const c_int).cast::<c_void>(),
                4,
            ) == 0
        }
}

fn query_tcp_info(fd: c_int) -> (u64, u64) {
    let mut info_buf = [0u8; 104];
    let mut info_len: u32 = info_buf.len() as u32;
    let rc = unsafe {
        getsockopt(
            fd,
            IPPROTO_TCP,
            TCP_INFO,
            info_buf.as_mut_ptr().cast::<c_void>(),
            &mut info_len,
        )
    };
    if rc == 0 && info_len >= 104 {
        let snd_mss =
            u32::from_ne_bytes([info_buf[16], info_buf[17], info_buf[18], info_buf[19]]) as u64;
        let total_retrans =
            u32::from_ne_bytes([info_buf[100], info_buf[101], info_buf[102], info_buf[103]]) as u64;
        (snd_mss, total_retrans)
    } else {
        (0, 0)
    }
}

fn emit_result(
    mode: &[u8],
    samples: &mut [u64],
    bulk_bytes: u64,
    bulk_ns: u64,
    snd_mss: u64,
    retrans: u64,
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
    out.push_bytes(b" snd_mss=");
    out.push_u64(snd_mss);
    out.push_bytes(b" retrans=");
    out.push_u64(retrans);
    out.push_bytes(b"\n");
    if out.flush_fd(1) { 0 } else { 99 }
}

fn run_echo_server(bind_ip: [u8; 4], port_file_ptr: *const u8) -> c_int {
    let lfd = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if lfd < 3 {
        return 80;
    }
    let one: c_int = 1;
    let _ = unsafe {
        setsockopt(
            lfd,
            SOL_SOCKET,
            SO_REUSEADDR,
            (&one as *const c_int).cast::<c_void>(),
            4,
        )
    };
    let bind_addr = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: 0,
        sin_addr: bind_ip,
        sin_zero: [0; 8],
    };
    if unsafe { bind(lfd, (&bind_addr as *const SockAddrIn).cast::<c_void>(), 16) } != 0 {
        return 81;
    }
    let mut bound = SockAddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: [0; 4],
        sin_zero: [0; 8],
    };
    let mut bound_len: u32 = 16;
    if unsafe { getsockname(lfd, &mut bound, &mut bound_len) } != 0 || bound.sin_port == 0 {
        return 82;
    }
    if unsafe { listen(lfd, 16) } != 0 {
        return 83;
    }

    let pfd = unsafe { open(port_file_ptr, O_WRONLY | O_CREAT | O_TRUNC, 0o644u32) };
    if pfd < 0 {
        return 84;
    }
    let mut pline = LineBuf::new();
    pline.push_u64(u16::from_be(bound.sin_port) as u64);
    pline.push_bytes(b"\n");
    let ok = pline.flush_fd(pfd);
    let _ = unsafe { close(pfd) };
    if !ok {
        return 85;
    }

    let mut buf = [0u8; 65_536];
    loop {
        let cfd = unsafe { accept4(lfd, std::ptr::null_mut(), std::ptr::null_mut(), 0) };
        if cfd < 0 {
            if last_errno() == EINTR {
                continue;
            }
            return 86;
        }
        let _ = set_nodelay(cfd);
        loop {
            let r = unsafe { read(cfd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
            if r < 0 {
                if last_errno() == EINTR {
                    continue;
                }
                break;
            }
            if r == 0 {
                break;
            }
            let total = r as usize;
            let mut off = 0usize;
            let mut write_failed = false;
            while off < total {
                let w = unsafe {
                    write(
                        cfd,
                        buf[off..].as_ptr().cast::<c_void>(),
                        total - off,
                    )
                };
                if w < 0 {
                    if last_errno() == EINTR {
                        continue;
                    }
                    write_failed = true;
                    break;
                }
                if w == 0 {
                    write_failed = true;
                    break;
                }
                off += w as usize;
            }
            if write_failed {
                break;
            }
        }
        let _ = unsafe { close(cfd) };
    }
}

fn run_loopback(
    rtt_warmup: usize,
    rtt_iters: usize,
    bulk_chunks: usize,
    bulk_chunk_bytes: usize,
) -> c_int {
    if rtt_iters == 0
        || rtt_iters > MAX_RTT_SAMPLES
        || bulk_chunk_bytes == 0
        || bulk_chunk_bytes > MAX_CHUNK
    {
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
    if unsafe { bind(lfd, (&bind_addr as *const SockAddrIn).cast::<c_void>(), 16) } != 0 {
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
    let rc = unsafe { connect(cfd, (&bound as *const SockAddrIn).cast::<c_void>(), 16) };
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

    let (snd_mss, retrans) = query_tcp_info(cfd);

    let _ = unsafe { close(sfd) };
    let _ = unsafe { close(cfd) };
    let _ = unsafe { close(lfd) };
    let _ = unsafe { close(epfd) };

    emit_result(
        b"loopback",
        &mut samples[..rtt_iters],
        total_bytes as u64,
        bulk_ns,
        snd_mss,
        retrans,
    )
}

fn run_external_connected(
    fd: c_int,
    rtt_warmup: usize,
    rtt_iters: usize,
    bulk_chunks: usize,
    bulk_chunk_bytes: usize,
) -> c_int {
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

    let (snd_mss, retrans) = query_tcp_info(fd);

    let _ = unsafe { close(epfd) };
    let _ = unsafe { close(fd) };

    emit_result(
        b"external",
        &mut samples[..rtt_iters],
        total_bytes as u64,
        bulk_ns,
        snd_mss,
        retrans,
    )
}

fn run_external_v4(
    ip: [u8; 4],
    port: u16,
    rtt_warmup: usize,
    rtt_iters: usize,
    bulk_chunks: usize,
    bulk_chunk_bytes: usize,
    sndbuf: usize,
) -> c_int {
    if rtt_iters == 0
        || rtt_iters > MAX_RTT_SAMPLES
        || bulk_chunk_bytes == 0
        || bulk_chunk_bytes > MAX_CHUNK
    {
        return 2;
    }

    let fd = unsafe { socket(AF_INET, SOCK_STREAM, 0) };
    if fd < 3 || !set_nodelay(fd) || !set_sndbuf(fd, sndbuf) {
        return 50;
    }
    let peer = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: port.to_be(),
        sin_addr: ip,
        sin_zero: [0; 8],
    };
    if unsafe { connect(fd, (&peer as *const SockAddrIn).cast::<c_void>(), 16) } != 0 {
        return 51;
    }
    run_external_connected(fd, rtt_warmup, rtt_iters, bulk_chunks, bulk_chunk_bytes)
}

fn run_external_v6(
    ip: [u8; 16],
    port: u16,
    rtt_warmup: usize,
    rtt_iters: usize,
    bulk_chunks: usize,
    bulk_chunk_bytes: usize,
    sndbuf: usize,
) -> c_int {
    if rtt_iters == 0
        || rtt_iters > MAX_RTT_SAMPLES
        || bulk_chunk_bytes == 0
        || bulk_chunk_bytes > MAX_CHUNK
    {
        return 2;
    }

    let fd = unsafe { socket(AF_INET6, SOCK_STREAM, 0) };
    if fd < 3 || !set_nodelay(fd) || !set_sndbuf(fd, sndbuf) {
        return 50;
    }
    let peer = SockAddrIn6 {
        sin6_family: AF_INET6 as u16,
        sin6_port: port.to_be(),
        sin6_flowinfo: 0,
        sin6_addr: ip,
        sin6_scope_id: 0,
    };
    if unsafe { connect(fd, (&peer as *const SockAddrIn6).cast::<c_void>(), 28) } != 0 {
        return 51;
    }
    run_external_connected(fd, rtt_warmup, rtt_iters, bulk_chunks, bulk_chunk_bytes)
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
        if argc != 8 && argc != 9 {
            return 1;
        }
        let sndbuf = if argc == 9 {
            let Some(v) = parse_usize(cstr_bytes(unsafe { *argv.add(8) })) else {
                return 1;
            };
            v
        } else {
            0
        };
        let ip_bytes = cstr_bytes(unsafe { *argv.add(2) });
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
        if let Some(ip4) = parse_ipv4(ip_bytes) {
            return run_external_v4(
                ip4,
                port_u as u16,
                warmup,
                iters,
                chunks,
                chunk_bytes,
                sndbuf,
            );
        }
        if let Some(ip6) = parse_ipv6(ip_bytes) {
            return run_external_v6(
                ip6,
                port_u as u16,
                warmup,
                iters,
                chunks,
                chunk_bytes,
                sndbuf,
            );
        }
        return 1;
    }
    if mode == b"echo-server" {
        if argc != 4 {
            return 1;
        }
        let Some(ip4) = parse_ipv4(cstr_bytes(unsafe { *argv.add(2) })) else {
            return 1;
        };
        let port_file_ptr = unsafe { *argv.add(3) };
        return run_echo_server(ip4, port_file_ptr);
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
    // Runners: Native Linux, gVisor `runsc`, rvisor Loopback, rvisor Layers 1–4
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

    /// A guest process whose stdout/stderr go to files in the bench temp dir.
    struct CapturedGuest {
        guard: ChildGuard,
        stdout_path: PathBuf,
        stderr_path: PathBuf,
        label: String,
    }

    impl CapturedGuest {
        fn spawn(tmp_dir: &Path, mut cmd: Command, label: &str) -> Self {
            static OUT_SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = OUT_SEQ.fetch_add(1, Ordering::Relaxed);
            let stdout_path = tmp_dir.join(format!("out-{seq}.txt"));
            let stderr_path = tmp_dir.join(format!("err-{seq}.txt"));
            let stdout_file = fs::File::create(&stdout_path).expect("create stdout capture");
            let stderr_file = fs::File::create(&stderr_path).expect("create stderr capture");
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::from(stdout_file))
                .stderr(Stdio::from(stderr_file))
                .spawn()
                .unwrap_or_else(|e| panic!("failed to spawn {label}: {e}"));
            Self {
                guard: ChildGuard(Some(child)),
                stdout_path,
                stderr_path,
                label: label.to_owned(),
            }
        }

        /// Panic with the child's status and stderr if it has already exited.
        fn fail_if_exited(&mut self) {
            let child = self.guard.0.as_mut().expect("child present");
            if let Some(status) = child.try_wait().expect("try_wait child") {
                let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
                panic!("{} exited early ({status})\nstderr:\n{stderr}", self.label);
            }
        }

        fn finish(mut self, expected_mode: &str) -> BenchSample {
            let label = &self.label;
            let status = self.guard.wait_with_timeout(BENCH_TIMEOUT, label);
            let stdout = fs::read_to_string(&self.stdout_path).unwrap_or_default();
            let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
            let _ = fs::remove_file(&self.stdout_path);
            let _ = fs::remove_file(&self.stderr_path);
            assert!(
                status.success(),
                "{label} failed ({status})\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            parse_guest_result(&stdout, expected_mode)
        }
    }

    fn run_subprocess_guest(
        tmp_dir: &Path,
        program: &Path,
        args: &[String],
        expected_mode: &str,
        label: &str,
    ) -> BenchSample {
        let mut cmd = Command::new(program);
        cmd.args(args);
        CapturedGuest::spawn(tmp_dir, cmd, label).finish(expected_mode)
    }

    /// `RVISOR_WARDEN_BIN` if set, else `cargo build --release -p rvisor-warden` (a no-op
    /// when it is already built) and the executable path cargo reports for it.
    fn locate_warden(tmp_dir: &Path) -> PathBuf {
        if let Some(path) = std::env::var_os("RVISOR_WARDEN_BIN") {
            return PathBuf::from(path);
        }
        let json_path = tmp_dir.join("warden-build.json");
        let json_file = fs::File::create(&json_path).expect("create warden-build.json");
        let child = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args([
                "build",
                "--release",
                "-p",
                "rvisor-warden",
                "--bin",
                "rvisor-warden",
                "--message-format=json-render-diagnostics",
            ])
            .stdout(Stdio::from(json_file))
            .spawn()
            .expect("spawn cargo build -p rvisor-warden");
        let status = ChildGuard(Some(child))
            .wait_with_timeout(WARDEN_BUILD_TIMEOUT, "cargo build -p rvisor-warden");
        assert!(status.success(), "cargo build -p rvisor-warden: {status}");
        let json = fs::read_to_string(&json_path).expect("read warden-build.json");
        json.lines()
            .filter_map(|l| l.split_once("\"executable\":\"").map(|(_, rest)| rest))
            .filter_map(|rest| rest.split('"').next())
            .find(|path| path.ends_with("/rvisor-warden"))
            .map(PathBuf::from)
            .expect("cargo did not report an rvisor-warden executable")
    }

    fn warden_command(
        warden: &Path,
        platform: &str,
        guest_bin: &Path,
        warden_args: &[String],
        guest_args: &[String],
    ) -> Command {
        let mut cmd = Command::new(warden);
        cmd.env("RVISOR_PLATFORM", platform)
            .arg("--run")
            .arg(guest_bin)
            .args(warden_args)
            .arg("--")
            .args(guest_args);
        cmd
    }

    /// Execute `guest_elf` inside rvisor against a pre-wired [`NetSubsystem`], returning
    /// captured stdout after verifying exit status `0`, no watchdog kill, and `0` leaked frames.
    fn execute_rvisor_guest<P: Platform + 'static>(
        platform: Arc<P>,
        label: &str,
        guest_net: &Arc<NetSubsystem>,
        guest_elf: &[u8],
        argv: &[&[u8]],
    ) -> String {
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

        guest_net.register_with_vfs(&vfs);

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
            net: Some(guest_net),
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
        .unwrap_or_else(|e| panic!("rvisor guest run failed on {label}: {e:?}"));

        host_state().host.set_console_sink(None);
        let _ = platform.destroy_vcpu(vcpu);
        control.notify_exited(outcome.exit);
        let watchdog_fired = watchdog.disarm();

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
        assert_eq!(pool.live_frames(), 0, "[{label}] leaked frames");

        assert!(!watchdog_fired, "[{label}] guest timed out");
        assert_eq!(
            outcome.exit,
            TaskExit::GroupExited(0),
            "[{label}] guest exited nonzero: {:?}\nstdout:\n{stdout}",
            outcome.exit
        );

        stdout
    }

    fn build_external_argv(ip: &str, port: u16) -> Vec<Vec<u8>> {
        vec![
            b"/bin/guest_tcp_bench".to_vec(),
            b"external".to_vec(),
            ip.as_bytes().to_vec(),
            port.to_string().into_bytes(),
            EXT_RTT_WARMUP.to_string().into_bytes(),
            EXT_RTT_ITERS.to_string().into_bytes(),
            EXT_BULK_CHUNKS.to_string().into_bytes(),
            EXT_BULK_CHUNK_BYTES.to_string().into_bytes(),
            ext_sndbuf().to_string().into_bytes(),
        ]
    }

    /// `GUEST_TCP_3COL_SNDBUF`: the `SO_SNDBUF` both ends of the rvisor rows' TCP connection
    /// request (the kernel doubles it, as Linux does); 0 or unset leaves the default.
    fn ext_sndbuf() -> u32 {
        std::env::var("GUEST_TCP_3COL_SNDBUF")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    fn run_rvisor_loopback<P: Platform + 'static>(
        platform: Arc<P>,
        platform_label: &str,
        guest_elf: &[u8],
        argv: &[&[u8]],
    ) -> BenchSample {
        let guest_stack = Arc::new(NetStack::new(
            SandboxNetworkIdentity::new_default(SandboxId::new(3, next_job_seq())),
            4,
            TcpConfig::default(),
        ));
        let guest_net = NetSubsystem::new(guest_stack);
        let _lo_timers = LoopbackTimerGuard::spawn(Arc::clone(&guest_net));
        let stdout = execute_rvisor_guest(
            platform,
            &format!("{platform_label} loopback"),
            &guest_net,
            guest_elf,
            argv,
        );
        parse_guest_result(&stdout, "loopback")
    }

    /// **Layer 1**: Guest ELF -> Platform -> `rvisor-kernel-sys` -> `NetSubsystem` (`10.0.0.1`,
    /// unmodified `TcpConfig::default()`, NO NAT, NO `rvisor-ring`, NO `Switch`, NO UDP, NO HMAC,
    /// NO `EdgeUdpNode`) -> direct in-proc NIC bridge -> peer `NetStack` (`10.0.0.2:9090`).
    fn run_rvisor_external_layer1<P: Platform + 'static>(
        platform: Arc<P>,
        platform_label: &str,
        guest_elf: &[u8],
    ) -> BenchSample {
        let guest_ip = Ipv4Addr::new(10, 0, 0, 1);
        let peer_ip = Ipv4Addr::new(10, 0, 0, 2);

        let guest_ident = SandboxNetworkIdentity::new(
            SandboxId::new(1, next_job_seq()),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            guest_ip,
            SandboxEpoch::INITIAL,
        );
        let guest_stack = Arc::new(NetStack::new(guest_ident, 4, TcpConfig::default()));
        let guest_net = NetSubsystem::new(guest_stack);

        let peer_ident = SandboxNetworkIdentity::new(
            SandboxId::new(99, next_job_seq()),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            peer_ip,
            SandboxEpoch::INITIAL,
        );
        let peer_stack = Arc::new(NetStack::new(peer_ident, 4, TcpConfig::default()));
        let peer_listener = peer_stack.tcp_socket(AF_INET).expect("l1 peer tcp_socket");
        peer_stack
            .tcp_bind(
                peer_listener,
                NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), PEER_PORT),
            )
            .expect("l1 peer tcp_bind");
        peer_stack
            .tcp_listen(peer_listener, 16)
            .expect("l1 peer tcp_listen");

        let direct_guard = DirectNicPeerGuard::spawn(
            Arc::clone(&guest_net),
            Arc::clone(&peer_stack),
            peer_listener,
        );
        guest_net.set_tx_waker(Some(direct_guard.tx_waker()));

        let argv_owned = build_external_argv("10.0.0.2", PEER_PORT);
        let argv_refs: Vec<&[u8]> = argv_owned.iter().map(Vec::as_slice).collect();

        let stdout = execute_rvisor_guest(
            platform,
            &format!("{platform_label} L1 direct"),
            &guest_net,
            guest_elf,
            &argv_refs,
        );

        guest_net.set_tx_waker(None);
        let peer_retrans = direct_guard.finish();

        let mut sample = parse_guest_result(&stdout, "external");
        sample.peer_retrans = Some(peer_retrans);
        sample.paws_drops = Some(paws_drops(&guest_net, &peer_stack));
        sample.recovery = Some((
            guest_net.stack().tcp_engine().recovery_stats(),
            peer_stack.tcp_engine().recovery_stats(),
        ));
        sample
    }

    /// Layer 2 switch side shared by the in-process and the warden-binary rows: a `Switch`
    /// with local forwarding and a peer `NetStack` echo server (`[sandbox B]:9090`) on its own
    /// `SharedMemNicPort` + `WardenShmNicPump`. The guest registers as sandbox A.
    struct L2SwitchPeer {
        switch: Arc<Switch>,
        peer_port: Arc<SharedMemNicPort>,
        peer_ip6: Ipv6Addr,
        peer_stack: Arc<NetStack>,
        peer_driver: Arc<PeerEchoNicDriver>,
        peer_pump: WardenShmNicPump,
        switch_pump: SwitchPumpGuard,
    }

    impl L2SwitchPeer {
        fn spawn() -> Self {
            let locations = Arc::new(InMemoryLocationDirectory::new());
            let aliases = Arc::new(InMemoryAliasDirectory::new());
            let upstream = Arc::new(MockUpstreamResolver::new());
            let clock = Arc::new(ManualClock::new(10_000));
            let sw_cfg = SwitchConfig::new(1, 1, [0x5Au8; 32], [0xC3u8; 32]);
            let sw_transport = Arc::new(
                UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
            );
            let switch = Arc::new(
                Switch::new(
                    sw_cfg,
                    sw_transport,
                    locations as Arc<dyn LocationLookup>,
                    aliases as Arc<dyn AliasDirectory>,
                    upstream as Arc<dyn UpstreamResolver>,
                    clock as Arc<dyn MonotonicClock>,
                    None,
                )
                .expect("Switch::new"),
            );

            let job_b = JobId::new(1, next_job_seq());
            let (peer_port, peer_nic) = SharedMemNicPort::pair().expect("SharedMemNicPort::pair B");
            let peer_port = Arc::new(peer_port);
            let peer_ip6 = Self::register_on(&switch, job_b, Arc::clone(&peer_port));
            let peer_ident =
                SandboxNetworkIdentity::new_default(NetJobId::new(job_b.shard, job_b.sequence));
            assert_eq!(peer_ident.ipv6_addr, peer_ip6);
            let peer_stack = Arc::new(NetStack::new(peer_ident, 4, TcpConfig::default()));
            let peer_listener = peer_stack.tcp_socket(AF_INET6).expect("l2 peer tcp_socket");
            peer_stack
                .tcp_bind(
                    peer_listener,
                    NetSocketAddr::new(IpAddrBytes::from_v6(peer_ip6), PEER_PORT),
                )
                .expect("l2 peer tcp_bind");
            peer_stack
                .tcp_listen(peer_listener, 16)
                .expect("l2 peer tcp_listen");
            let peer_driver = Arc::new(PeerEchoNicDriver::new(
                Arc::clone(&peer_stack),
                peer_listener,
            ));
            let peer_pump = WardenShmNicPump::spawn(
                peer_nic,
                Arc::clone(&peer_driver) as Arc<dyn WardenNicDriver>,
                WardenNicPumpConfig::default(),
            )
            .expect("WardenShmNicPump::spawn B");
            let switch_pump = SwitchPumpGuard::spawn(Arc::clone(&switch));
            Self {
                switch,
                peer_port,
                peer_ip6,
                peer_stack,
                peer_driver,
                peer_pump,
                switch_pump,
            }
        }

        fn register_on(switch: &Switch, job_id: JobId, nic: Arc<SharedMemNicPort>) -> Ipv6Addr {
            switch
                .register_sandbox(SandboxRegistration {
                    job_id,
                    tenant_id: 88,
                    network_id: 800,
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

        fn register_guest(&self, job_id: JobId, nic: Arc<SharedMemNicPort>) {
            let ip6 = Self::register_on(&self.switch, job_id, nic);
            let ident =
                SandboxNetworkIdentity::new_default(NetJobId::new(job_id.shard, job_id.sequence));
            assert_eq!(ident.ipv6_addr, ip6);
        }

        fn guest_argv(&self) -> Vec<Vec<u8>> {
            build_external_argv(&self.peer_ip6.to_string(), PEER_PORT)
        }

        /// Stop the peer and switch pumps, check the frames took the local path, and fill the
        /// peer-side counters into `sample`. Call after the guest side has stopped.
        fn finish(mut self, guest_port: &SharedMemNicPort, mut sample: BenchSample) -> BenchSample {
            self.peer_pump.shutdown();
            self.switch_pump.stop_and_join();
            let sw_stats = self.switch.stats();
            assert!(
                sw_stats.local_forwarded_frames > 0
                    && sw_stats.egress_forwarded_datagrams == 0
                    && sw_stats.tunnel_rx_datagrams == 0,
                "Layer 2 must use Switch local forwarding with zero UDP tunnel traffic, got {sw_stats:?}"
            );
            sample.peer_retrans = Some(self.peer_driver.finish_retrans());
            sample.shm_rx_drops =
                guest_port.stats().rx_dropped_frames + self.peer_port.stats().rx_dropped_frames;
            sample
        }
    }

    /// **Layer 2**: Guest ELF -> Platform -> `rvisor-kernel-sys` -> `NetSubsystem` ->
    /// `WardenShmNicPump` (`rvisor-ring` memfd + eventfd) -> `Switch` (`SharedMemNicPort` local
    /// forwarding over bijective `/48` ULA IPv6) -> peer `SharedMemNicPort` + `WardenShmNicPump`
    /// -> peer `NetStack` (unmodified `TcpConfig::default()`, NO NAT, NO UDP, NO HMAC, NO Edge).
    fn run_rvisor_external_layer2<P: Platform + 'static>(
        platform: Arc<P>,
        platform_label: &str,
        guest_elf: &[u8],
    ) -> BenchSample {
        let fixture = L2SwitchPeer::spawn();
        let job_a = JobId::new(1, next_job_seq());
        let (guest_port, warden_nic_a) =
            SharedMemNicPort::pair().expect("SharedMemNicPort::pair A");
        let guest_port = Arc::new(guest_port);
        fixture.register_guest(job_a, Arc::clone(&guest_port));

        let guest_ident =
            SandboxNetworkIdentity::new_default(NetJobId::new(job_a.shard, job_a.sequence));
        let guest_stack = Arc::new(NetStack::new(guest_ident, 4, TcpConfig::default()));
        let guest_net = NetSubsystem::new(guest_stack);
        let guest_driver = Arc::new(NetSubsystemNicDriver::new(Arc::clone(&guest_net)));
        let mut warden_pump_a = WardenShmNicPump::spawn(
            warden_nic_a,
            guest_driver as Arc<dyn WardenNicDriver>,
            WardenNicPumpConfig::default(),
        )
        .expect("WardenShmNicPump::spawn A");
        guest_net.set_tx_waker(Some(warden_pump_a.tx_waker()));

        let argv_owned = fixture.guest_argv();
        let argv_refs: Vec<&[u8]> = argv_owned.iter().map(Vec::as_slice).collect();
        let stdout = execute_rvisor_guest(
            platform,
            &format!("{platform_label} L2 shm+switch-local"),
            &guest_net,
            guest_elf,
            &argv_refs,
        );

        guest_net.set_tx_waker(None);
        warden_pump_a.shutdown();
        let mut sample = parse_guest_result(&stdout, "external");
        sample.paws_drops = Some(paws_drops(&guest_net, &fixture.peer_stack));
        sample.recovery = Some((
            guest_net.stack().tcp_engine().recovery_stats(),
            fixture.peer_stack.tcp_engine().recovery_stats(),
        ));
        fixture.finish(&guest_port, sample)
    }

    /// **Layer 2, warden binary**: the same switch and peer as [`run_rvisor_external_layer2`],
    /// but the guest runs in a separate `rvisor-warden --run --job-id --nic-socket` process,
    /// which receives its `SharedMemNicPort` rings over `SCM_RIGHTS` and pumps `eth0` itself.
    fn run_warden_external_layer2(
        tmp_dir: &Path,
        warden: &Path,
        platform: &str,
        guest_bin: &Path,
    ) -> BenchSample {
        let fixture = L2SwitchPeer::spawn();
        let job_a = JobId::new(1, next_job_seq());
        let sock_dir = TempDirGuard::new("rvisor-3col-nic");
        let sock_path = sock_dir.0.join("nic.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind --nic-socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking nic listener");

        let guest_args: Vec<String> = fixture.guest_argv()[1..]
            .iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let cmd = warden_command(
            warden,
            platform,
            guest_bin,
            &[
                format!("--job-id={}:{}", job_a.shard, job_a.sequence),
                format!("--nic-socket={}", sock_path.display()),
            ],
            &guest_args,
        );
        let mut guest = CapturedGuest::spawn(tmp_dir, cmd, &format!("rvisor-warden {platform} L2"));
        let sampler = std::env::var_os("RVISOR_3COL_THREAD_CPU")
            .map(|_| ThreadSampler::start(guest.guard.0.as_ref().unwrap().id()));

        let deadline = Instant::now() + BENCH_TIMEOUT;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    guest.fail_if_exited();
                    assert!(
                        Instant::now() < deadline,
                        "warden never connected to --nic-socket"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("accept --nic-socket: {e}"),
            }
        };
        stream.set_nonblocking(false).expect("blocking nic stream");
        let guest_port =
            Arc::new(SharedMemNicPort::send_to_peer_default(&stream).expect("send NIC to warden"));
        fixture.register_guest(job_a, Arc::clone(&guest_port));

        let sample = guest.finish("external");
        if let Some(s) = sampler {
            s.report(&format!("warden {platform}"));
        }
        drop(stream);
        fixture.finish(&guest_port, sample)
    }

    /// **Layer 3 (`intra_key = None`)** and **Layer 4 (`intra_key = Some(...)`)**:
    /// Full 4-layer production stack with unmodified `TcpConfig::default()` (`256 KiB -> 4 MiB`
    /// autotuning) and `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` across `UdpTunnelTransport`, `EdgeUdpNode`,
    /// and the external peer UDP socket.
    fn run_rvisor_external_4layer<P: Platform + 'static>(
        platform: Arc<P>,
        platform_label: &str,
        guest_elf: &[u8],
        argv: &[&[u8]],
        intra_key: Option<[u8; 32]>,
    ) -> BenchSample {
        let region_id = 1u16;
        let tenant_id = 88u64;
        let network_id = 800u64;
        let job_id = JobId::new(1, next_job_seq());
        let shared_nat_ip = Ipv4Addr::new(203, 0, 113, 10);
        let peer_ip = Ipv4Addr::new(198, 51, 100, 10);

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
            tenant_id,
            environment_id: 0,
            network_id,
            mesh_ids: MeshSet::EMPTY,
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

        let guest_ident =
            SandboxNetworkIdentity::new_default(NetJobId::new(job_id.shard, job_id.sequence));
        assert_eq!(guest_ident.local_ipv4, DEFAULT_LOCAL_IPV4);
        // Unmodified production TcpConfig::default() (`mtu = 1500`, `256 KiB -> 4 MiB` autotuning).
        let guest_stack = Arc::new(NetStack::new(guest_ident, 4, TcpConfig::default()));
        guest_stack.add_egress_block(EgressPortBlock::from_placement_u64(
            grant.to_placement_u64(),
            region_id,
            pool_cfg.port_start,
        ));
        let guest_net = NetSubsystem::new(guest_stack);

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

        let mut switch_pump = SwitchPumpGuard::spawn(Arc::clone(&switch));
        let peer_guard = InternetPeerEchoGuard::spawn(
            peer_udp,
            edge.internet_addr(),
            Arc::clone(&peer_stack),
            peer_listener,
        );

        let udp_err_before = read_linux_udp_rcvbuf_errors();
        let layer_tag = if intra_key.is_some() {
            "L4 HMAC"
        } else {
            "L3 plain"
        };
        let stdout = execute_rvisor_guest(
            platform,
            &format!("{platform_label} {layer_tag}"),
            &guest_net,
            guest_elf,
            argv,
        );
        let udp_err_after = read_linux_udp_rcvbuf_errors();
        let udp_drops = match (udp_err_before, udp_err_after) {
            (Some(b), Some(a)) => Some(a.saturating_sub(b)),
            _ => None,
        };

        guest_net.set_tx_waker(None);
        warden_pump.shutdown();
        switch_pump.stop_and_join();
        let peer_retrans = peer_guard.finish();
        let shm_rx_drops = shm_port.stats().rx_dropped_frames;
        edge.shutdown();

        let mut sample = parse_guest_result(&stdout, "external");
        sample.peer_retrans = Some(peer_retrans);
        sample.paws_drops = Some(paws_drops(&guest_net, &peer_stack));
        sample.recovery = Some((
            guest_net.stack().tcp_engine().recovery_stats(),
            peer_stack.tcp_engine().recovery_stats(),
        ));
        sample.shm_rx_drops = shm_rx_drops;
        sample.udp_rcvbuf_drops = udp_drops;
        sample
    }

    // ========================================================================
    // Summary Formatting
    // ========================================================================

    fn print_w1_trial_line(trial: usize, label: &str, s: &BenchSample) {
        println!(
            "  trial {trial} | {label:<32} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms)",
            s.rtt_p50_us, s.rtt_p99_us, s.rtt_avg_us, s.bulk_mbps, s.bulk_mib_s, s.bulk_ms,
        );
    }

    fn paws_drops(guest_net: &NetSubsystem, peer_stack: &NetStack) -> (u64, u64) {
        (
            guest_net.stack().tcp_engine().paws_drops(),
            peer_stack.tcp_engine().paws_drops(),
        )
    }

    /// `RVISOR_3COL_ONLY_L2=1`: only the Layer 2 pairs (in-process harness against the
    /// `rvisor-warden` binary, same switch and peer), `RVISOR_3COL_TRIALS` trials (default 15),
    /// the order inside each pair alternating trial by trial. Prints the warden/in-process
    /// 2 MiB goodput ratio per pair and its median per platform.
    fn run_layer2_pairs(tmp: &Path, warden: &Path, guest_bin: &Path, guest_elf: &[u8]) {
        let trials: usize = std::env::var("RVISOR_3COL_TRIALS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15)
            .max(1);
        let state = host_state();
        println!(
            "=== Layer 2 pairs: in-process harness vs rvisor-warden binary, trials={trials} ==="
        );
        println!("kvm_available: {}", state.kvm.is_some());
        match std::env::var_os("RVISOR_WARDEN_BIN") {
            Some(_) => println!("rvisor_warden: RVISOR_WARDEN_BIN"),
            None => println!("rvisor_warden: cargo build --release -p rvisor-warden"),
        }
        println!(
            "thread_cpu: {}",
            std::env::var_os("RVISOR_3COL_THREAD_CPU").is_some()
        );
        let mut ratios: Vec<(&str, Vec<f64>)> = vec![("SeccompTrap", Vec::new())];
        if state.kvm.is_some() {
            ratios.push(("Kvm", Vec::new()));
        }
        for trial in 1..=trials {
            for (name, rows) in &mut ratios {
                let in_process = || match *name {
                    "SeccompTrap" => run_rvisor_external_layer2(
                        Arc::clone(&state.systrap),
                        "SeccompTrapPlatform",
                        guest_elf,
                    ),
                    _ => run_rvisor_external_layer2(
                        Arc::clone(state.kvm.as_ref().unwrap()),
                        "KvmPlatform",
                        guest_elf,
                    ),
                };
                let env = if *name == "SeccompTrap" {
                    "systrap"
                } else {
                    "kvm"
                };
                let binary = || run_warden_external_layer2(tmp, warden, env, guest_bin);
                let timed = |f: &dyn Fn() -> BenchSample| {
                    let c0 = self_cpu_ms();
                    let s = f();
                    (s, self_cpu_ms() - c0)
                };
                let ((a, ca), (b, cb)) = if trial % 2 == 1 {
                    let a = timed(&in_process);
                    (a, timed(&binary))
                } else {
                    let b = timed(&binary);
                    (timed(&in_process), b)
                };
                println!(
                    "  trial {trial} | {name} cpu in-process {ca:.0} ms, warden {cb:.0} ms (whole run incl. RTT phase)"
                );
                print_w2_trial_line(trial, &format!("rvisor L2 ({name}, in-process)"), &a, "");
                print_w2_trial_line(trial, &format!("rvisor-warden L2 ({name}, binary)"), &b, "");
                let r = b.bulk_mbps / a.bulk_mbps;
                println!("  trial {trial} | {name} warden/in-process goodput {r:.2}");
                rows.push(r);
            }
        }
        for (name, mut rows) in ratios {
            rows.sort_by(f64::total_cmp);
            let below = rows.iter().filter(|&&r| r < 1.0).count();
            println!(
                "{name}: warden/in-process 2 MiB goodput median {:.2} [{:.2}-{:.2}], {below} of {} pairs below 1",
                rows[rows.len() / 2],
                rows[0],
                rows[rows.len() - 1],
                rows.len()
            );
        }
    }

    /// CPU of this process and its reaped children (`/proc/self/stat` utime + stime + cutime +
    /// cstime), in ms, assuming the usual 100 Hz `CLK_TCK`.
    fn self_cpu_ms() -> f64 {
        let stat = fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let after = stat.rsplit_once(')').map_or("", |(_, r)| r);
        let f: Vec<u64> = after
            .split_whitespace()
            .map(|x| x.parse().unwrap_or(0))
            .collect();
        // Fields 14-17 of stat(5); `after` starts at field 3.
        f.get(11..15)
            .map_or(0.0, |v| v.iter().sum::<u64>() as f64 * 10.0)
    }

    type ThreadSamples = HashMap<u64, (String, u64, u64, u64)>;

    /// Per-thread CPU (ms) and context switches of a process and its children, sampled every
    /// 5 ms until it exits, keeping each thread's last sample. `RVISOR_3COL_THREAD_CPU=1`.
    struct ThreadSampler {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<ThreadSamples>>,
    }

    impl ThreadSampler {
        fn start(pid: u32) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let st = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                let mut last: ThreadSamples = HashMap::new();
                while !st.load(Ordering::Relaxed) {
                    let mut pids = vec![pid.to_string()];
                    let mut i = 0;
                    while i < pids.len() {
                        let Ok(tasks) = fs::read_dir(format!("/proc/{}/task", pids[i])) else {
                            i += 1;
                            continue;
                        };
                        let prefix = if i == 0 { "" } else { "child:" };
                        for t in tasks.flatten() {
                            let dir = t.path();
                            let tid: u64 = t.file_name().to_string_lossy().parse().unwrap_or(0);
                            let Ok(stat) = fs::read_to_string(dir.join("stat")) else {
                                continue;
                            };
                            let Ok(comm) = fs::read_to_string(dir.join("comm")) else {
                                continue;
                            };
                            let after = stat.rsplit_once(')').map_or("", |(_, r)| r);
                            let f: Vec<u64> = after
                                .split_whitespace()
                                .map(|x| x.parse().unwrap_or(0))
                                .collect();
                            let ticks =
                                f.get(11).copied().unwrap_or(0) + f.get(12).copied().unwrap_or(0);
                            let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
                            let field = |k: &str| {
                                status
                                    .lines()
                                    .find(|l| l.starts_with(k))
                                    .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
                                    .unwrap_or(0u64)
                            };
                            let trimmed = comm.trim_end();
                            if ticks > 0 || !trimmed.is_empty() {
                                last.insert(
                                    tid,
                                    (
                                        format!("{prefix}{trimmed}"),
                                        ticks,
                                        field("voluntary_ctxt_switches:"),
                                        field("nonvoluntary_ctxt_switches:"),
                                    ),
                                );
                            }
                            if let Ok(children) = fs::read_to_string(dir.join("children")) {
                                pids.extend(children.split_whitespace().map(str::to_owned));
                            }
                        }
                        i += 1;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                last
            });
            Self {
                stop,
                handle: Some(handle),
            }
        }

        /// Stop and print CPU ms, voluntary and involuntary switches per thread name.
        fn report(mut self, label: &str) {
            self.stop.store(true, Ordering::Relaxed);
            let last = self.handle.take().unwrap().join().unwrap_or_default();
            let mut by_name: std::collections::BTreeMap<String, (u64, u64, u64, u64)> =
                Default::default();
            for (comm, ticks, vcs, nvcs) in last.into_values() {
                let e = by_name.entry(comm).or_default();
                e.0 += ticks;
                e.1 += vcs;
                e.2 += nvcs;
                e.3 += 1;
            }
            for (comm, (ticks, vcs, nvcs, n)) in by_name {
                println!(
                    "    {label} thread {comm:<22} x{n:<3} cpu={:>6} ms vcs={vcs:>7} nvcs={nvcs:>6}",
                    ticks * 10
                );
            }
        }
    }

    impl Drop for ThreadSampler {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn print_w2_trial_line(trial: usize, label: &str, s: &BenchSample, extra: &str) {
        let mut retrans_str = match s.peer_retrans {
            Some(pr) => format!("retrans={}/{pr}", s.a_retrans),
            None => format!("retrans={}/-", s.a_retrans),
        };
        if let Some((guest, peer)) = s.paws_drops {
            retrans_str.push_str(&format!(" paws={guest}/{peer}"));
        }
        if let Some((g, p)) = s.recovery {
            retrans_str.push_str(&format!(
                " fr={}/{} rto={}/{}",
                g.fast_recoveries, p.fast_recoveries, g.rtos, p.rtos
            ));
        }
        println!(
            "  trial {trial} | {label:<56} | rtt p50={:8.2} us p99={:8.2} us avg={:8.2} us | bulk={:8.1} Mbps ({:6.1} MiB/s, {:7.2} ms) | mss={:5} {retrans_str}{extra}",
            s.rtt_p50_us,
            s.rtt_p99_us,
            s.rtt_avg_us,
            s.bulk_mbps,
            s.bulk_mib_s,
            s.bulk_ms,
            s.snd_mss,
        );
    }

    fn print_summary_row_w1(name: &str, samples: Option<&[BenchSample]>, empty_reason: &str) {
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

    fn print_summary_row_w2(name: &str, samples: Option<&[BenchSample]>, empty_reason: &str) {
        let Some(rows) = samples else {
            println!("| {name} | — ({empty_reason}) | — | — | — | — |");
            return;
        };
        let (p50_m, p50_lo, p50_hi) = med_min_max(rows.iter().map(|s| s.rtt_p50_us).collect());
        let (p99_m, p99_lo, p99_hi) = med_min_max(rows.iter().map(|s| s.rtt_p99_us).collect());
        let (mbps_m, mbps_lo, mbps_hi) = med_min_max(rows.iter().map(|s| s.bulk_mbps).collect());
        let (mibs_m, mibs_lo, mibs_hi) = med_min_max(rows.iter().map(|s| s.bulk_mib_s).collect());
        let a_ret_sum: u64 = rows.iter().map(|s| s.a_retrans).sum();
        let ret_cell = if rows.iter().all(|s| s.peer_retrans.is_some()) {
            let p_ret_sum: u64 = rows.iter().filter_map(|s| s.peer_retrans).sum();
            format!("`{a_ret_sum} / {p_ret_sum}`")
        } else {
            format!("`{a_ret_sum} / —`")
        };
        println!(
            "| {name} | **{p50_m:.2} us** `[{p50_lo:.2}–{p50_hi:.2}]` | **{p99_m:.2} us** `[{p99_lo:.2}–{p99_hi:.2}]` | **{mbps_m:.1} Mbps** `[{mbps_lo:.1}–{mbps_hi:.1}]` | **{mibs_m:.1} MiB/s** `[{mibs_lo:.1}–{mibs_hi:.1}]` | {ret_cell} |"
        );
    }

    fn median_p50(rows: &[BenchSample]) -> f64 {
        med_min_max(rows.iter().map(|s| s.rtt_p50_us).collect()).0
    }

    fn median_mbps(rows: &[BenchSample]) -> f64 {
        med_min_max(rows.iter().map(|s| s.bulk_mbps).collect()).0
    }

    pub fn run() {
        let role = std::env::var("RVISOR_NET_ROLE").unwrap_or_default();
        if !role.is_empty() {
            if let Err(e) = multihost::run_role(&role) {
                eprintln!("guest_tcp_3col: error: {e}");
                std::process::exit(1);
            }
            return;
        }

        let tmp = TempDirGuard::new("rvisor-guest-tcp-3col");
        let (guest_bin_path, guest_elf) = compile_guest_bench(&tmp.0);
        let state = host_state();
        let runsc_version = detect_runsc();
        let warden = locate_warden(&tmp.0);
        let warden_platforms: Vec<(&str, &str)> = std::iter::once(("systrap", "SeccompTrap"))
            .chain(state.kvm.as_ref().map(|_| ("kvm", "Kvm")))
            .collect();
        if std::env::var_os("RVISOR_3COL_ONLY_L2").is_some() {
            run_layer2_pairs(&tmp.0, &warden, &guest_bin_path, &guest_elf);
            return;
        }

        // Probe effective 4 MiB UDP socket buffer scaling once for transparent reporting.
        let probe_udp = UdpSocket::bind("127.0.0.1:0").expect("bind probe udp");
        let (udp_eff_rcv, udp_eff_snd) = configure_udp_socket_buffers(
            &probe_udp,
            DEFAULT_UDP_SOCKET_BUF_BYTES,
            DEFAULT_UDP_SOCKET_BUF_BYTES,
        );
        drop(probe_udp);

        let tcp_default = TcpConfig::default();

        println!(
            "=== End-to-End 3-Column Live Guest TCP Benchmark (native Linux | gVisor runsc | rvisor) ==="
        );
        println!("trials={TRIALS}");
        println!(
            "switch_loop={}",
            std::env::var("GUEST_TCP_3COL_SWITCH_LOOP").unwrap_or_else(|_| "epoll".to_owned())
        );
        println!(
            "workload1_loopback: rtt_warmup={LO_RTT_WARMUP} rtt_iters={LO_RTT_ITERS} (64 B ping-pong), bulk={LO_BULK_CHUNKS}x{LO_BULK_CHUNK_BYTES} B ({} MiB)",
            (LO_BULK_CHUNKS * LO_BULK_CHUNK_BYTES) / (1024 * 1024)
        );
        println!(
            "workload2_external: rtt_warmup={EXT_RTT_WARMUP} rtt_iters={EXT_RTT_ITERS} (64 B echo), bulk={EXT_BULK_CHUNKS}x{EXT_BULK_CHUNK_BYTES} B ({} MiB sent + echoed), rvisor SO_SNDBUF request={}",
            (EXT_BULK_CHUNKS * EXT_BULK_CHUNK_BYTES) / (1024 * 1024),
            ext_sndbuf()
        );
        println!(
            "rvisor_tcp_config: TcpConfig::default() (mtu={}, rcvbuf={}->{}, sndbuf={}->{}, autotuning={})",
            tcp_default.mtu,
            tcp_default.default_rcvbuf,
            tcp_default.max_rcvbuf,
            tcp_default.default_sndbuf,
            tcp_default.max_sndbuf,
            tcp_default.enable_rcv_autotuning,
        );
        println!(
            "udp_socket_buffers: requested={} B effective=(rcv={udp_eff_rcv} B, snd={udp_eff_snd} B)",
            DEFAULT_UDP_SOCKET_BUF_BYTES
        );
        match &runsc_version {
            Some(ver) => println!("runsc_version: {ver}"),
            None => println!("runsc_version: unavailable (not found in PATH)"),
        }
        println!("kvm_available: {}", state.kvm.is_some());
        match std::env::var_os("RVISOR_WARDEN_BIN") {
            Some(_) => println!("rvisor_warden: RVISOR_WARDEN_BIN"),
            None => println!("rvisor_warden: cargo build --release -p rvisor-warden"),
        }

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
        let mut w1_warden: Vec<Vec<BenchSample>> = vec![Vec::new(); warden_platforms.len()];

        for trial in 1..=TRIALS {
            let s_native = run_subprocess_guest(
                &tmp.0,
                &guest_bin_path,
                &lo_args_str,
                "loopback",
                "native loopback",
            );
            print_w1_trial_line(trial, "native Linux", &s_native);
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
                print_w1_trial_line(trial, "runsc (systrap, --network=none)", &s_runsc);
                w1_runsc.push(s_runsc);
            }

            let s_sys = run_rvisor_loopback(
                Arc::clone(&state.systrap),
                "SeccompTrapPlatform",
                &guest_elf,
                &lo_argv_refs,
            );
            print_w1_trial_line(trial, "rvisor (SeccompTrapPlatform)", &s_sys);
            w1_systrap.push(s_sys);

            for ((env, name), rows) in warden_platforms.iter().zip(&mut w1_warden) {
                let label = format!("rvisor-warden ({name})");
                let cmd = warden_command(&warden, env, &guest_bin_path, &[], &lo_args_str);
                let s = CapturedGuest::spawn(&tmp.0, cmd, &label).finish("loopback");
                print_w1_trial_line(trial, &label, &s);
                rows.push(s);
            }

            if let Some(kvm) = &state.kvm {
                let s_kvm =
                    run_rvisor_loopback(Arc::clone(kvm), "KvmPlatform", &guest_elf, &lo_argv_refs);
                print_w1_trial_line(trial, "rvisor (KvmPlatform)", &s_kvm);
                w1_kvm.push(s_kvm);
            }

            let s_pt = run_rvisor_loopback(
                Arc::clone(&state.ptrace),
                "PtracePlatform",
                &guest_elf,
                &lo_argv_refs,
            );
            print_w1_trial_line(trial, "rvisor (PtracePlatform)", &s_pt);
            w1_ptrace.push(s_pt);
        }

        // --------------------------------------------------------------------
        // Workload 2: External TCP Peer (Like-for-Like veth + Layers 1–4)
        // --------------------------------------------------------------------
        println!(
            "\n=== Workload 2: External TCP Peer (Like-for-Like veth mtu 1500 + rvisor Layers 1–4) — Per-Trial Raw Output ==="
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

        let mut veth_env = match VethSandboxGuard::try_spawn(&tmp.0, &guest_bin_path) {
            Ok(g) => {
                println!(
                    "veth_2netns: active (veth0 10.200.0.1:{} <-> veth1 10.200.0.2, mtu 1500, unprivileged unshare -Urn)",
                    g.port
                );
                Ok(g)
            }
            Err(reason) => {
                println!("veth_2netns: unavailable ({reason})");
                Err(reason)
            }
        };

        let rvisor_ext_argv_owned = build_external_argv("198.51.100.10", PEER_PORT);
        let rvisor_ext_argv_refs: Vec<&[u8]> =
            rvisor_ext_argv_owned.iter().map(Vec::as_slice).collect();
        let hmac_key = Some([0x7Au8; 32]);

        let mut w2_native_lo = Vec::with_capacity(TRIALS);
        let mut w2_native_veth = Vec::with_capacity(TRIALS);
        let mut w2_runsc_host = Vec::with_capacity(TRIALS);
        let mut w2_runsc_sandbox = Vec::with_capacity(TRIALS);
        let mut w2_l1_systrap = Vec::with_capacity(TRIALS);
        let mut w2_l2_systrap = Vec::with_capacity(TRIALS);
        let mut w2_l3_systrap = Vec::with_capacity(TRIALS);
        let mut w2_l4_systrap = Vec::with_capacity(TRIALS);
        let mut w2_l1_kvm = Vec::with_capacity(TRIALS);
        let mut w2_l2_kvm = Vec::with_capacity(TRIALS);
        let mut w2_l4_kvm = Vec::with_capacity(TRIALS);
        let mut w2_warden_l2: Vec<Vec<BenchSample>> = vec![Vec::new(); warden_platforms.len()];

        for trial in 1..=TRIALS {
            // Row 1: native Linux (loopback) -> host TCP echo
            let s_nat_lo = run_subprocess_guest(
                &tmp.0,
                &guest_bin_path,
                &host_ext_args,
                "external",
                "native loopback external",
            );
            print_w2_trial_line(trial, "native Linux (loopback) -> 127.0.0.1", &s_nat_lo, "");
            w2_native_lo.push(s_nat_lo);

            // Row 2: native Linux (veth mtu 1500) -> 10.200.0.1
            if let Ok(veth) = &mut veth_env {
                let (s_nat_veth, vstats) = veth.run_native(trial);
                let extra = format!(
                    " veth0_rx={}B/{}p tx={}B/{}p",
                    vstats.rx_bytes, vstats.rx_pkts, vstats.tx_bytes, vstats.tx_pkts
                );
                print_w2_trial_line(
                    trial,
                    "native Linux (veth mtu 1500) -> 10.200.0.1",
                    &s_nat_veth,
                    &extra,
                );
                w2_native_veth.push(s_nat_veth);
            }

            // Row 3: runsc (--platform=systrap --network=host) -> 127.0.0.1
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
                let s_runsc_h = run_subprocess_guest(
                    &tmp.0,
                    Path::new("runsc"),
                    &runsc_args,
                    "external",
                    "runsc --network=host external",
                );
                print_w2_trial_line(
                    trial,
                    "runsc (systrap, --network=host) -> 127.0.0.1",
                    &s_runsc_h,
                    "",
                );
                w2_runsc_host.push(s_runsc_h);
            }

            // Row 4: runsc (--platform=systrap --network=sandbox, veth mtu 1500) -> 10.200.0.1
            if runsc_version.is_some()
                && let Ok(veth) = &mut veth_env
            {
                let (s_runsc_s, vstats) = veth.run_runsc_sandbox(trial);
                let extra = format!(
                    " veth0_rx={}B/{}p tx={}B/{}p",
                    vstats.rx_bytes, vstats.rx_pkts, vstats.tx_bytes, vstats.tx_pkts
                );
                print_w2_trial_line(
                    trial,
                    "runsc (systrap, --network=sandbox, veth mtu 1500)",
                    &s_runsc_s,
                    &extra,
                );
                w2_runsc_sandbox.push(s_runsc_s);
            }

            // Row 5: rvisor Layer 1 (SeccompTrapPlatform, direct NIC -> peer NetStack)
            let s_l1_sys = run_rvisor_external_layer1(
                Arc::clone(&state.systrap),
                "SeccompTrapPlatform",
                &guest_elf,
            );
            print_w2_trial_line(
                trial,
                "rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)",
                &s_l1_sys,
                "",
            );
            w2_l1_systrap.push(s_l1_sys);

            // Row 6: rvisor Layer 2 (SeccompTrapPlatform, + WardenShmNicPump + Switch local)
            let s_l2_sys = run_rvisor_external_layer2(
                Arc::clone(&state.systrap),
                "SeccompTrapPlatform",
                &guest_elf,
            );
            let extra_l2 = format!(" shm_drops={}", s_l2_sys.shm_rx_drops);
            print_w2_trial_line(
                trial,
                "rvisor L2 (SeccompTrap, + ShmNic + Switch local)",
                &s_l2_sys,
                &extra_l2,
            );
            w2_l2_systrap.push(s_l2_sys);

            if let Some(kvm) = &state.kvm {
                let s = run_rvisor_external_layer2(Arc::clone(kvm), "KvmPlatform", &guest_elf);
                let extra = format!(" shm_drops={}", s.shm_rx_drops);
                print_w2_trial_line(
                    trial,
                    "rvisor L2 (KvmPlatform, + ShmNic + Switch local)",
                    &s,
                    &extra,
                );
                w2_l2_kvm.push(s);
            }

            for ((env, name), rows) in warden_platforms.iter().zip(&mut w2_warden_l2) {
                let s = run_warden_external_layer2(&tmp.0, &warden, env, &guest_bin_path);
                let extra = format!(" shm_drops={}", s.shm_rx_drops);
                let label = format!("rvisor-warden L2 ({name}, + ShmNic + Switch local)");
                print_w2_trial_line(trial, &label, &s, &extra);
                rows.push(s);
            }

            // Row 7: rvisor Layer 3 (SeccompTrapPlatform, + NAT + RVTN v2 plain UDP + EdgeUdpNode)
            let s_l3_sys = run_rvisor_external_4layer(
                Arc::clone(&state.systrap),
                "SeccompTrapPlatform",
                &guest_elf,
                &rvisor_ext_argv_refs,
                None,
            );
            let extra_l3 = format!(
                " shm_drops={} udp_drops={}",
                s_l3_sys.shm_rx_drops,
                s_l3_sys
                    .udp_rcvbuf_drops
                    .map_or_else(|| "-".to_owned(), |d| d.to_string())
            );
            print_w2_trial_line(
                trial,
                "rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)",
                &s_l3_sys,
                &extra_l3,
            );
            w2_l3_systrap.push(s_l3_sys);

            // Row 8: rvisor Layer 4 (SeccompTrapPlatform, + RVTN v2 HMAC-SHA256 — Full Production)
            let s_l4_sys = run_rvisor_external_4layer(
                Arc::clone(&state.systrap),
                "SeccompTrapPlatform",
                &guest_elf,
                &rvisor_ext_argv_refs,
                hmac_key,
            );
            let extra_l4 = format!(
                " shm_drops={} udp_drops={}",
                s_l4_sys.shm_rx_drops,
                s_l4_sys
                    .udp_rcvbuf_drops
                    .map_or_else(|| "-".to_owned(), |d| d.to_string())
            );
            print_w2_trial_line(
                trial,
                "rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)",
                &s_l4_sys,
                &extra_l4,
            );
            w2_l4_systrap.push(s_l4_sys);

            // Row 9 & Row 10: KvmPlatform Layer 1 & Layer 4
            if let Some(kvm) = &state.kvm {
                let s_l1_kvm =
                    run_rvisor_external_layer1(Arc::clone(kvm), "KvmPlatform", &guest_elf);
                print_w2_trial_line(
                    trial,
                    "rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)",
                    &s_l1_kvm,
                    "",
                );
                w2_l1_kvm.push(s_l1_kvm);

                let s_l4_kvm = run_rvisor_external_4layer(
                    Arc::clone(kvm),
                    "KvmPlatform",
                    &guest_elf,
                    &rvisor_ext_argv_refs,
                    hmac_key,
                );
                let extra_l4k = format!(
                    " shm_drops={} udp_drops={}",
                    s_l4_kvm.shm_rx_drops,
                    s_l4_kvm
                        .udp_rcvbuf_drops
                        .map_or_else(|| "-".to_owned(), |d| d.to_string())
                );
                print_w2_trial_line(
                    trial,
                    "rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)",
                    &s_l4_kvm,
                    &extra_l4k,
                );
                w2_l4_kvm.push(s_l4_kvm);
            }
        }

        // Explicitly shut down veth user/pid/mount namespace BEFORE `tmp` drops so runsc's
        // `null-netns` bind mount inside the private mount namespace is cleanly released first.
        drop(veth_env);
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
        print_summary_row_w1("native Linux", Some(&w1_native), "");
        print_summary_row_w1(
            "runsc (`--platform=systrap --network=none`)",
            if w1_runsc.is_empty() {
                None
            } else {
                Some(&w1_runsc)
            },
            "runsc not found in PATH",
        );
        print_summary_row_w1("rvisor (`SeccompTrapPlatform`)", Some(&w1_systrap), "");
        print_summary_row_w1(
            "rvisor (`KvmPlatform`)",
            if w1_kvm.is_empty() {
                None
            } else {
                Some(&w1_kvm)
            },
            "/dev/kvm unavailable",
        );
        print_summary_row_w1("rvisor (`PtracePlatform`)", Some(&w1_ptrace), "");
        for ((_, name), rows) in warden_platforms.iter().zip(&w1_warden) {
            print_summary_row_w1(&format!("rvisor-warden binary (`{name}`)"), Some(rows), "");
        }
        if state.kvm.is_none() {
            print_summary_row_w1("rvisor-warden binary (`Kvm`)", None, "/dev/kvm unavailable");
        }

        println!(
            "\n=== Summary Table — Workload 2: External TCP Peer — Like-for-Like & Layer-by-Layer (3-Trial Median [min–max]) ==="
        );
        println!(
            "| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2 MiB Echo Goodput (Mbps) | 2 MiB Echo Goodput (MiB/s) | Total Retrans (`a/peer`, 3 trials) |"
        );
        println!("|---|---:|---:|---:|---:|---:|");
        print_summary_row_w2(
            "native Linux (loopback) -> host TCP echo (`127.0.0.1`)",
            Some(&w2_native_lo),
            "",
        );
        print_summary_row_w2(
            "native Linux (`veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`)",
            if w2_native_veth.is_empty() {
                None
            } else {
                Some(&w2_native_veth)
            },
            "unshare/ip unavailable",
        );
        print_summary_row_w2(
            "runsc (`--platform=systrap --network=host`) -> host TCP echo (`127.0.0.1`)",
            if w2_runsc_host.is_empty() {
                None
            } else {
                Some(&w2_runsc_host)
            },
            "runsc not found in PATH",
        );
        let runsc_sandbox_empty_reason = if runsc_version.is_none() {
            "runsc not found in PATH"
        } else {
            "unshare/ip unavailable"
        };
        print_summary_row_w2(
            "runsc (`--platform=systrap --network=sandbox`, `veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`)",
            if w2_runsc_sandbox.is_empty() {
                None
            } else {
                Some(&w2_runsc_sandbox)
            },
            runsc_sandbox_empty_reason,
        );
        print_summary_row_w2(
            "rvisor Layer 1 (`SeccompTrapPlatform`, direct NIC -> peer `NetStack`)",
            Some(&w2_l1_systrap),
            "",
        );
        print_summary_row_w2(
            "rvisor Layer 2 (`SeccompTrapPlatform`, + `WardenShmNicPump` + `Switch` local)",
            Some(&w2_l2_systrap),
            "",
        );
        print_summary_row_w2(
            "rvisor Layer 2 (`KvmPlatform`, + `WardenShmNicPump` + `Switch` local)",
            (!w2_l2_kvm.is_empty()).then_some(&w2_l2_kvm[..]),
            "/dev/kvm unavailable",
        );
        for ((_, name), rows) in warden_platforms.iter().zip(&w2_warden_l2) {
            print_summary_row_w2(
                &format!(
                    "rvisor-warden binary Layer 2 (`{name}`, `--nic-socket` + `Switch` local)"
                ),
                Some(rows),
                "",
            );
        }
        if state.kvm.is_none() {
            print_summary_row_w2(
                "rvisor-warden binary Layer 2 (`Kvm`, `--nic-socket` + `Switch` local)",
                None,
                "/dev/kvm unavailable",
            );
        }
        print_summary_row_w2(
            "rvisor-warden binary Layer 3/4 (NAT + `Switch` RVTN + `EdgeUdpNode`)",
            None,
            "the warden takes no egress port block yet",
        );
        print_summary_row_w2(
            "rvisor Layer 3 (`SeccompTrapPlatform`, + NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`)",
            Some(&w2_l3_systrap),
            "",
        );
        print_summary_row_w2(
            "rvisor Layer 4 (`SeccompTrapPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack)",
            Some(&w2_l4_systrap),
            "",
        );
        print_summary_row_w2(
            "rvisor Layer 1 (`KvmPlatform`, direct NIC -> peer `NetStack`)",
            if w2_l1_kvm.is_empty() {
                None
            } else {
                Some(&w2_l1_kvm)
            },
            "/dev/kvm unavailable",
        );
        print_summary_row_w2(
            "rvisor Layer 4 (`KvmPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack)",
            if w2_l4_kvm.is_empty() {
                None
            } else {
                Some(&w2_l4_kvm)
            },
            "/dev/kvm unavailable",
        );

        // --------------------------------------------------------------------
        // Layer Cost Attribution Delta Summary (SeccompTrapPlatform, 3-Trial Medians)
        // --------------------------------------------------------------------
        let l1_p50 = median_p50(&w2_l1_systrap);
        let l2_p50 = median_p50(&w2_l2_systrap);
        let l3_p50 = median_p50(&w2_l3_systrap);
        let l4_p50 = median_p50(&w2_l4_systrap);

        let l1_mbps = median_mbps(&w2_l1_systrap);
        let l2_mbps = median_mbps(&w2_l2_systrap);
        let l3_mbps = median_mbps(&w2_l3_systrap);
        let l4_mbps = median_mbps(&w2_l4_systrap);

        println!(
            "\n=== Layer Cost Attribution Delta Summary (`SeccompTrapPlatform`, 3-Trial Medians) ==="
        );
        println!(
            "| Layer / Added Component | Cumulative 64 B RTT p50 | Added RTT Delta | Cumulative 2 MiB Goodput | Goodput Delta |"
        );
        println!("|---|---:|---:|---:|---:|");
        println!(
            "| **L1 Base** (Guest ELF + `SeccompTrap` + `rvisor-kernel-sys` + `rvisor-kernel-net`, direct NIC) | **{l1_p50:.2} us** | base | **{l1_mbps:.1} Mbps** | base |"
        );
        println!(
            "| **+L2** (`+ WardenShmNicPump` `rvisor-ring` + `Switch` local forwarding) | **{l2_p50:.2} us** | `{:+.2} us` | **{l2_mbps:.1} Mbps** | `{:+.1} Mbps` |",
            l2_p50 - l1_p50,
            l2_mbps - l1_mbps,
        );
        println!(
            "| **+L3** (`+ EgressPortBlock` NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **{l3_p50:.2} us** | `{:+.2} us` | **{l3_mbps:.1} Mbps** | `{:+.1} Mbps` |",
            l3_p50 - l2_p50,
            l3_mbps - l2_mbps,
        );
        println!(
            "| **+L4** (`+ RVTN` v2 HMAC-SHA256 authentication — Full Production Stack) | **{l4_p50:.2} us** | `{:+.2} us` | **{l4_mbps:.1} Mbps** | `{:+.1} Mbps` |",
            l4_p50 - l3_p50,
            l4_mbps - l3_mbps,
        );
        if !w2_runsc_sandbox.is_empty() {
            let rs_p50 = median_p50(&w2_runsc_sandbox);
            let rs_mbps = median_mbps(&w2_runsc_sandbox);
            println!(
                "| *Comparator: `runsc --platform=systrap --network=sandbox` (`veth mtu 1500`)* | **{rs_p50:.2} us** | vs L1: `{:+.2} us` / vs L4: `{:+.2} us` | **{rs_mbps:.1} Mbps** | L1/runsc: `{:.2}x` / L4/runsc: `{:.2}x` |",
                l1_p50 - rs_p50,
                l4_p50 - rs_p50,
                l1_mbps / rs_mbps.max(0.01),
                l4_mbps / rs_mbps.max(0.01),
            );
        }
    }

    // ========================================================================
    // Two-Host Real-Hop Mode (`RVISOR_NET_ROLE=peer|guest|multihost_smoke`)
    // ========================================================================

    mod multihost {
        use super::*;
        use rvisor_worker_switch::TunnelTransport;
        use std::env;
        use std::fmt::Display;
        use std::net::IpAddr;

        const MH_REGION: u16 = 1;
        const MH_TENANT_ID: u64 = 88;
        const MH_NETWORK_ID: u64 = 800;
        const MH_JOB_ID: JobId = JobId::new(1, 7001);
        const MH_SHARED_NAT_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 10);
        const MH_PEER_NETSTACK_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);
        const MH_INTRA_KEY: [u8; 32] = [0x7Au8; 32];

        const ACCEPT_DEADLINE: Duration = Duration::from_secs(900);
        const CONNECT_DEADLINE: Duration = Duration::from_secs(600);
        const IDLE_DEADLINE: Duration = Duration::from_secs(300);
        const POLL: Duration = Duration::from_millis(50);

        const MAX_RTT_SAMPLES: usize = 2048;
        const MAX_CHUNK_BYTES: usize = 16_384;

        type Res<T> = Result<T, String>;

        trait Ctx<T> {
            fn ctx(self, what: &str) -> Res<T>;
        }

        impl<T, E: Display> Ctx<T> for Result<T, E> {
            fn ctx(self, what: &str) -> Res<T> {
                self.map_err(|e| format!("{what}: {e}"))
            }
        }

        pub(super) fn run_role(role: &str) -> Res<()> {
            match role {
                "peer" => {
                    let listen_addr = env_addr("RVISOR_LISTEN")?;
                    let listener = TcpListener::bind(listen_addr).ctx("bind RVISOR_LISTEN")?;
                    serve_peer(listener)
                }
                "guest" => {
                    let peer_addr = env_addr("RVISOR_NET_PEER_ADDR")?;
                    let params = MultihostParams::from_env()?;
                    run_guest(peer_addr, "multi-host real hop", &params)
                }
                "multihost_smoke" => run_smoke(),
                other => Err(format!(
                    "unknown RVISOR_NET_ROLE `{other}` (expected peer|guest|multihost_smoke)"
                )),
            }
        }

        fn env_addr(name: &str) -> Res<StdSocketAddr> {
            let v = env::var(name).map_err(|_| format!("{name} must be set to <ip>:<port>"))?;
            v.parse()
                .map_err(|_| format!("{name} is not an <ip>:<port>"))
        }

        fn env_usize(name: &str, default: usize) -> Res<usize> {
            let n = match env::var(name) {
                Ok(v) => v
                    .parse::<usize>()
                    .map_err(|_| format!("{name} is not a valid integer"))?,
                Err(_) => default,
            };
            if n == 0 {
                return Err(format!("{name} must be at least 1"));
            }
            Ok(n)
        }

        #[derive(Copy, Clone, Debug)]
        struct MultihostParams {
            trials: usize,
            rtt_warmup: usize,
            rtt_iters: usize,
            bulk_chunks: usize,
            bulk_chunk_bytes: usize,
        }

        impl MultihostParams {
            fn from_env() -> Res<Self> {
                let trials = env_usize("RVISOR_TRIALS", TRIALS)?;
                let rtt_warmup = env_usize("RVISOR_RTT_WARMUP", EXT_RTT_WARMUP)?;
                let rtt_iters = env_usize("RVISOR_RTT_ITERS", EXT_RTT_ITERS)?;
                let bulk_chunks = env_usize("RVISOR_BULK_CHUNKS", EXT_BULK_CHUNKS)?;
                let bulk_chunk_bytes = env_usize("RVISOR_BULK_CHUNK_BYTES", EXT_BULK_CHUNK_BYTES)?;
                if rtt_iters > MAX_RTT_SAMPLES {
                    return Err(format!(
                        "RVISOR_RTT_ITERS must be at most {MAX_RTT_SAMPLES}"
                    ));
                }
                if bulk_chunk_bytes > MAX_CHUNK_BYTES {
                    return Err(format!(
                        "RVISOR_BULK_CHUNK_BYTES must be at most {MAX_CHUNK_BYTES}"
                    ));
                }
                Ok(Self {
                    trials,
                    rtt_warmup,
                    rtt_iters,
                    bulk_chunks,
                    bulk_chunk_bytes,
                })
            }

            fn smoke() -> Self {
                // 1 fast trial: 20 warmup + 100 measured RTTs, 32 x 16 KiB = 512 KiB bulk echo.
                Self {
                    trials: 1,
                    rtt_warmup: 20,
                    rtt_iters: 100,
                    bulk_chunks: 32,
                    bulk_chunk_bytes: MAX_CHUNK_BYTES,
                }
            }

            fn bulk_total_bytes(&self) -> u64 {
                (self.bulk_chunks as u64).saturating_mul(self.bulk_chunk_bytes as u64)
            }
        }

        struct Ctl {
            reader: BufReader<TcpStream>,
            writer: TcpStream,
        }

        impl Ctl {
            fn new(conn: TcpStream) -> Res<Self> {
                conn.set_nodelay(true).ctx("control nodelay")?;
                conn.set_read_timeout(Some(IDLE_DEADLINE))
                    .ctx("control read timeout")?;
                conn.set_write_timeout(Some(IDLE_DEADLINE))
                    .ctx("control write timeout")?;
                let reader = BufReader::new(conn.try_clone().ctx("control clone")?);
                Ok(Self {
                    reader,
                    writer: conn,
                })
            }

            fn send(&mut self, line: &str) -> Res<()> {
                self.writer
                    .write_all(format!("{line}\n").as_bytes())
                    .ctx("control write")?;
                self.writer.flush().ctx("control flush")
            }

            fn recv(&mut self) -> Res<String> {
                let mut line = String::new();
                match self.reader.read_line(&mut line) {
                    Ok(0) => Err("control connection closed".to_owned()),
                    Ok(_) => Ok(line.trim().to_owned()),
                    Err(e) => Err(format!("control read: {e}")),
                }
            }

            fn call(&mut self, line: &str, expect: &str, n: usize) -> Res<Vec<u64>> {
                self.send(line)?;
                fields(&self.recv()?, expect, n)
            }
        }

        fn fields(line: &str, expect: &str, n: usize) -> Res<Vec<u64>> {
            let mut it = line.split_whitespace();
            if it.next() != Some(expect) {
                return Err(format!("expected `{expect}`, got `{line}`"));
            }
            let v: Vec<u64> = it.filter_map(|f| f.parse().ok()).collect();
            if v.len() != n {
                return Err(format!(
                    "expected {n} numbers after `{expect}`, got `{line}`"
                ));
            }
            Ok(v)
        }

        fn accept_with_deadline(listener: &TcpListener, deadline: Duration) -> Res<TcpStream> {
            listener.set_nonblocking(true).ctx("listener nonblocking")?;
            let end = Instant::now() + deadline;
            loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        s.set_nonblocking(false).ctx("stream blocking")?;
                        return Ok(s);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        if Instant::now() > end {
                            return Err(format!("no connection within {}s", deadline.as_secs()));
                        }
                        thread::sleep(POLL);
                    }
                    Err(e) => return Err(format!("accept: {e}")),
                }
            }
        }

        fn connect_with_deadline(addr: StdSocketAddr, deadline: Duration) -> Res<TcpStream> {
            let end = Instant::now() + deadline;
            loop {
                match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                    Ok(s) => return Ok(s),
                    Err(e) if Instant::now() > end => {
                        return Err(format!(
                            "peer unreachable after {}s: {e}",
                            deadline.as_secs()
                        ));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(500)),
                }
            }
        }

        fn make_peer_netstack() -> (Arc<NetStack>, TcpSocketId) {
            let peer_ident = SandboxNetworkIdentity::new(
                SandboxId::new(99, next_job_seq()),
                DEFAULT_PRIVATE_PREFIX,
                DEFAULT_CONTROL_PREFIX,
                MH_PEER_NETSTACK_IP,
                SandboxEpoch::INITIAL,
            );
            let peer_stack = Arc::new(NetStack::new(peer_ident, 4, TcpConfig::default()));
            let peer_listener = peer_stack.tcp_socket(AF_INET).expect("peer tcp_socket");
            peer_stack
                .tcp_bind(
                    peer_listener,
                    NetSocketAddr::new(IpAddrBytes::from_v4(MH_PEER_NETSTACK_IP), PEER_PORT),
                )
                .expect("peer tcp_bind");
            peer_stack
                .tcp_listen(peer_listener, 16)
                .expect("peer tcp_listen");
            (peer_stack, peer_listener)
        }

        /// Native TCP echo server on the peer host, handling sequential connections from
        /// Native Linux and `runsc` columns in `external` mode.
        struct RemoteTcpEchoGuard {
            port: u16,
            stop: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }

        impl RemoteTcpEchoGuard {
            fn spawn(bind_ip: IpAddr) -> Res<Self> {
                let listener = TcpListener::bind((bind_ip, 0)).ctx("bind native tcp echo")?;
                let port = listener.local_addr().ctx("native tcp local_addr")?.port();
                listener
                    .set_nonblocking(true)
                    .ctx("native tcp nonblocking")?;
                let stop = Arc::new(AtomicBool::new(false));
                let stop_bg = Arc::clone(&stop);
                let handle = thread::Builder::new()
                    .name("rvisor-mh-native-tcp-echo".to_owned())
                    .spawn(move || {
                        let mut buf = vec![0u8; 65_536];
                        while !stop_bg.load(Ordering::Acquire) {
                            match listener.accept() {
                                Ok((mut stream, _)) => {
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream.set_nodelay(true);
                                    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                                    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                                    loop {
                                        match stream.read(&mut buf) {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                if stream.write_all(&buf[..n]).is_err() {
                                                    break;
                                                }
                                            }
                                            Err(e) if e.kind() == ErrorKind::Interrupted => {
                                                continue;
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                }
                                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(5));
                                }
                                Err(_) => break,
                            }
                        }
                    })
                    .ctx("spawn native tcp echo thread")?;
                Ok(Self {
                    port,
                    stop,
                    handle: Some(handle),
                })
            }

            fn shutdown(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        impl Drop for RemoteTcpEchoGuard {
            fn drop(&mut self) {
                self.shutdown();
            }
        }

        /// Resettable in-process `NetStack` echo peer (`198.51.100.10:9090`) behind `EdgeUdpNode`.
        /// Resets cleanly to a fresh `NetStack` + listening socket on each `NEXT_TRIAL`.
        struct RemoteNetStackPeerGuard {
            stop: Arc<AtomicBool>,
            local_ip: IpAddr,
            peer_udp_addr: StdSocketAddr,
            reset_tx: mpsc::Sender<mpsc::Sender<u64>>,
            rx_packets: Arc<AtomicU64>,
            handle: Option<JoinHandle<u64>>,
        }

        impl RemoteNetStackPeerGuard {
            fn spawn(peer_udp: UdpSocket, edge_internet_addr: StdSocketAddr) -> Res<Self> {
                let peer_udp_addr = peer_udp.local_addr().ctx("peer_udp local_addr")?;
                let local_ip = peer_udp_addr.ip();
                peer_udp
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .ctx("peer_udp read timeout")?;

                let stop = Arc::new(AtomicBool::new(false));
                let stop_bg = Arc::clone(&stop);
                let rx_packets = Arc::new(AtomicU64::new(0));
                let rx_packets_bg = Arc::clone(&rx_packets);
                let (reset_tx, reset_rx) = mpsc::channel::<mpsc::Sender<u64>>();

                let handle = thread::Builder::new()
                    .name("rvisor-mh-peer-netstack".to_owned())
                    .spawn(move || {
                        let start = Instant::now();
                        let mut udp_buf = [0u8; 65_536];
                        let (mut peer_stack, peer_listener) = make_peer_netstack();
                        let mut peer = PeerEchoState::new(Arc::clone(&peer_stack), peer_listener);
                        let mut p_tx = VecTxSink::new();
                        let mut last_timer = Instant::now();

                        while !stop_bg.load(Ordering::Acquire) {
                            let now_us =
                                1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);

                            while let Ok(reply) = reset_rx.try_recv() {
                                let retrans = peer.close_all_and_retrans(now_us);
                                let (fresh_stack, fresh_listener) = make_peer_netstack();
                                peer_stack = fresh_stack;
                                peer = PeerEchoState::new(Arc::clone(&peer_stack), fresh_listener);
                                let _ = reply.send(retrans);
                            }

                            match peer_udp.recv_from(&mut udp_buf) {
                                Ok((n, _)) if n > 0 => {
                                    rx_packets_bg.fetch_add(1, Ordering::Relaxed);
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

                            peer.step(now_us);

                            if last_timer.elapsed() >= Duration::from_millis(5) {
                                last_timer = Instant::now();
                                let _ = peer_stack.poll_timers(now_us);
                                peer.step(now_us);
                            }

                            p_tx.clear();
                            let _ = peer_stack.drain_tx_batch(&mut p_tx, now_us);
                            for f in &p_tx.frames {
                                let _ = peer_udp.send_to(&f.bytes, edge_internet_addr);
                            }
                        }

                        let now_us =
                            1_000_000u64.saturating_add(start.elapsed().as_micros() as u64);
                        peer.close_all_and_retrans(now_us)
                    })
                    .ctx("spawn remote peer netstack thread")?;

                Ok(Self {
                    stop,
                    local_ip,
                    peer_udp_addr,
                    reset_tx,
                    rx_packets,
                    handle: Some(handle),
                })
            }

            fn wake_socket(&self) {
                if let Ok(sock) = UdpSocket::bind((self.local_ip, 0)) {
                    let _ = sock.send_to(&[], self.peer_udp_addr);
                }
            }

            fn reset_for_next_trial(&self) -> Res<u64> {
                let (tx, rx) = mpsc::channel();
                self.reset_tx
                    .send(tx)
                    .map_err(|_| "peer netstack thread exited".to_owned())?;
                self.wake_socket();
                rx.recv_timeout(Duration::from_secs(5))
                    .map_err(|_| "timed out resetting peer netstack".to_owned())
            }

            fn rx_packets(&self) -> u64 {
                self.rx_packets.load(Ordering::Acquire)
            }

            fn shutdown(&mut self) {
                self.stop.store(true, Ordering::Release);
                self.wake_socket();
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        impl Drop for RemoteNetStackPeerGuard {
            fn drop(&mut self) {
                self.shutdown();
            }
        }

        // --------------------------------------------------------------------
        // Peer Role
        // --------------------------------------------------------------------

        fn serve_peer(listener: TcpListener) -> Res<()> {
            println!(
                "role=peer waiting up to {}s for guest",
                ACCEPT_DEADLINE.as_secs()
            );
            let conn = accept_with_deadline(&listener, ACCEPT_DEADLINE)?;
            let local_ip = conn.local_addr().ctx("control local_addr")?.ip();
            let client_ip = conn.peer_addr().ctx("control peer_addr")?.ip();
            let mut ctl = Ctl::new(conn)?;

            let hello = fields(&ctl.recv()?, "HELLO", 6)?;
            let initial_switch_port = hello[0] as u16;
            let trials = hello[1];
            let rtt_warmup = hello[2];
            let rtt_iters = hello[3];
            let bulk_chunks = hello[4];
            let bulk_chunk_bytes = hello[5];
            println!(
                "role=peer handshake: trials={trials} rtt_warmup={rtt_warmup} rtt_iters={rtt_iters} bulk={bulk_chunks}x{bulk_chunk_bytes}B"
            );

            let pool_cfg = PoolConfig::default();
            let allocator = Arc::new(RwLock::new(
                PortBlockAllocator::new(pool_cfg).ctx("PortBlockAllocator::new")?,
            ));
            {
                let mut alloc = allocator.write().unwrap_or_else(|e| e.into_inner());
                alloc
                    .register_address(PoolId::Shared, MH_SHARED_NAT_IP, MH_REGION)
                    .ctx("register shared nat ip")?;
                alloc
                    .allocate_block(PoolId::Shared, MH_JOB_ID, 1_000)
                    .ctx("allocate egress port block")?;
            }

            let peer_udp = UdpSocket::bind((local_ip, 0)).ctx("bind peer udp")?;
            let (peer_rcv, peer_snd) = configure_udp_socket_buffers(
                &peer_udp,
                DEFAULT_UDP_SOCKET_BUF_BYTES,
                DEFAULT_UDP_SOCKET_BUF_BYTES,
            );
            let peer_udp_addr = peer_udp.local_addr().ctx("peer_udp local_addr")?;

            let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
            let mut shared_ips = HashSet::new();
            shared_ips.insert(MH_SHARED_NAT_IP);
            let edge_router = EdgeRouter::new(
                EdgeRouterConfig {
                    local_region_id: MH_REGION,
                    shared_egress_ips: shared_ips,
                    intra_region_key: Some(MH_INTRA_KEY),
                    ..EdgeRouterConfig::default()
                },
                edge_dir.clone(),
                Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
                edge_dir.clone(),
            );
            let any_local = StdSocketAddr::new(local_ip, 0);
            let mut edge = EdgeUdpNode::spawn(
                edge_router,
                any_local,
                any_local,
                any_local,
                Some(peer_udp_addr),
            )
            .ctx("spawn EdgeUdpNode")?;

            let (edge_rcv, edge_snd) = edge.effective_socket_buffer_sizes();
            println!(
                "role=peer socket buffers rcv/snd bytes: edge={edge_rcv}/{edge_snd} peer_udp={peer_rcv}/{peer_snd}"
            );

            let mut tcp_echo = RemoteTcpEchoGuard::spawn(local_ip)?;
            let mut peer_netstack = RemoteNetStackPeerGuard::spawn(peer_udp, edge.internet_addr())?;

            let mut epoch: u64 = 1;
            let mut active_worker_id: Option<u64> = None;
            if initial_switch_port != 0 {
                edge_dir.set_location(
                    MH_JOB_ID,
                    LookupResult::Found(SandboxLocation {
                        job_id: MH_JOB_ID,
                        worker_id: epoch,
                        worker_addr: StdSocketAddr::new(client_ip, initial_switch_port),
                        epoch: PlacementEpoch(epoch),
                        network_id: MH_NETWORK_ID,
                        region_id: MH_REGION,
                    }),
                );
                active_worker_id = Some(epoch);
            }

            let edge_tunnel_port = edge.tunnel_addr().port();
            ctl.send(&format!("READY {} {edge_tunnel_port}", tcp_echo.port))?;

            loop {
                let line = ctl.recv()?;
                let mut it = line.split_whitespace();
                match it.next() {
                    Some("NEXT_TRIAL") => {
                        let v = fields(&line, "NEXT_TRIAL", 1)?;
                        let switch_port = v[0] as u16;
                        if switch_port == 0 {
                            return Err("NEXT_TRIAL switch_tunnel_port must be nonzero".to_owned());
                        }
                        let _prev_retrans = peer_netstack.reset_for_next_trial()?;
                        if let Some(prev_worker) = active_worker_id {
                            let _ = edge.on_worker_departed(prev_worker);
                        }
                        epoch = epoch.saturating_add(1);
                        edge_dir.set_location(
                            MH_JOB_ID,
                            LookupResult::Found(SandboxLocation {
                                job_id: MH_JOB_ID,
                                worker_id: epoch,
                                worker_addr: StdSocketAddr::new(client_ip, switch_port),
                                epoch: PlacementEpoch(epoch),
                                network_id: MH_NETWORK_ID,
                                region_id: MH_REGION,
                            }),
                        );
                        active_worker_id = Some(epoch);
                        ctl.send("OK")?;
                    }
                    Some("DONE") => {
                        let edge_tunnel_rx = peer_netstack.rx_packets();
                        let edge_tunnel_tx = edge.metrics().egress_returns_routed;
                        ctl.send(&format!("BYE {edge_tunnel_rx} {edge_tunnel_tx}"))?;
                        break;
                    }
                    _ => return Err(format!("unexpected control command `{line}`")),
                }
            }

            peer_netstack.shutdown();
            tcp_echo.shutdown();
            edge.shutdown();
            println!("role=peer done");
            Ok(())
        }

        // --------------------------------------------------------------------
        // Guest Role
        // --------------------------------------------------------------------

        #[derive(Clone, Debug)]
        enum RunscMode {
            Unavailable(String),
            HostInet,
            Sandbox,
        }

        fn resolve_runsc_mode(runsc_version: &Option<String>) -> RunscMode {
            let setting = env::var("RVISOR_RUNSC_NETWORK").unwrap_or_default();
            if matches!(setting.as_str(), "unavailable" | "none") {
                return RunscMode::Unavailable("disabled via RVISOR_RUNSC_NETWORK".to_owned());
            }
            if runsc_version.is_none() {
                return RunscMode::Unavailable("runsc not found in PATH".to_owned());
            }
            match setting.as_str() {
                "sandbox" => RunscMode::Sandbox,
                "host" => RunscMode::HostInet,
                "" => RunscMode::Unavailable(
                    "requires root/netns routing to remote NIC for --network=sandbox (set RVISOR_RUNSC_NETWORK=sandbox when configured, or RVISOR_RUNSC_NETWORK=host for hostinet reference)".to_owned(),
                ),
                other => RunscMode::Unavailable(format!(
                    "unrecognized RVISOR_RUNSC_NETWORK=`{other}` (expected sandbox|host|unavailable)"
                )),
            }
        }

        fn build_mh_external_argv(ip: &str, port: u16, params: &MultihostParams) -> Vec<Vec<u8>> {
            vec![
                b"/bin/guest_tcp_bench".to_vec(),
                b"external".to_vec(),
                ip.as_bytes().to_vec(),
                port.to_string().into_bytes(),
                params.rtt_warmup.to_string().into_bytes(),
                params.rtt_iters.to_string().into_bytes(),
                params.bulk_chunks.to_string().into_bytes(),
                params.bulk_chunk_bytes.to_string().into_bytes(),
                ext_sndbuf().to_string().into_bytes(),
            ]
        }

        fn try_run_subprocess_guest(
            tmp_dir: &Path,
            program: &Path,
            args: &[String],
            expected_mode: &str,
            label: &str,
        ) -> Res<BenchSample> {
            static MH_OUT_SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = MH_OUT_SEQ.fetch_add(1, Ordering::Relaxed);
            let stdout_path = tmp_dir.join(format!("mh-out-{seq}.txt"));
            let stderr_path = tmp_dir.join(format!("mh-err-{seq}.txt"));
            let stdout_file = fs::File::create(&stdout_path).ctx("create stdout capture")?;
            let stderr_file = fs::File::create(&stderr_path).ctx("create stderr capture")?;

            let child = Command::new(program)
                .args(args)
                .stdout(Stdio::from(stdout_file))
                .stderr(Stdio::from(stderr_file))
                .spawn()
                .map_err(|e| format!("failed to spawn {label}: {e}"))?;

            let mut guard = ChildGuard(Some(child));
            let deadline = Instant::now() + BENCH_TIMEOUT;
            let status = loop {
                let Some(child_ref) = guard.0.as_mut() else {
                    return Err(format!("{label}: child handle missing"));
                };
                match child_ref.try_wait() {
                    Ok(Some(status)) => {
                        guard.0 = None;
                        break status;
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            drop(guard);
                            let _ = fs::remove_file(&stdout_path);
                            let _ = fs::remove_file(&stderr_path);
                            return Err(format!(
                                "timed out after {BENCH_TIMEOUT:?} waiting for {label}"
                            ));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        drop(guard);
                        let _ = fs::remove_file(&stdout_path);
                        let _ = fs::remove_file(&stderr_path);
                        return Err(format!("try_wait {label}: {e}"));
                    }
                }
            };
            let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
            let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
            let _ = fs::remove_file(&stdout_path);
            let _ = fs::remove_file(&stderr_path);

            if !status.success() {
                let err_tail = stderr.trim();
                return Err(format!("{label} failed ({status}): {err_tail}"));
            }
            Ok(parse_guest_result(&stdout, expected_mode))
        }

        fn try_run_runsc_sandbox_remote(
            tmp_dir: &Path,
            guest_bin: &Path,
            peer_ip: IpAddr,
            native_tcp_port: u16,
            params: &MultihostParams,
            trial: usize,
        ) -> Res<BenchSample> {
            let bundle_dir = tmp_dir.join(format!("mh-runsc-bundle-t{trial}"));
            let state_dir = tmp_dir.join(format!("mh-runsc-state-t{trial}"));
            fs::create_dir_all(&bundle_dir).ctx("create runsc bundle dir")?;
            fs::create_dir_all(&state_dir).ctx("create runsc state dir")?;
            let _ = fs::set_permissions(&bundle_dir, fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o755));

            let guest_bin_str = guest_bin.to_string_lossy();
            let config_json = format!(
                r#"{{
  "ociVersion": "1.0.0",
  "process": {{
    "terminal": false,
    "user": {{ "uid": 0, "gid": 0 }},
    "args": [
      "{guest_bin_str}",
      "external",
      "{peer_ip}",
      "{native_tcp_port}",
      "{warmup}",
      "{iters}",
      "{chunks}",
      "{chunk_bytes}"
    ],
    "env": ["PATH=/usr/sbin:/usr/bin:/sbin:/bin"],
    "cwd": "/"
  }},
  "root": {{ "path": "/", "readonly": true }},
  "linux": {{
    "namespaces": [
      {{ "type": "pid" }},
      {{ "type": "ipc" }},
      {{ "type": "uts" }},
      {{ "type": "mount" }},
      {{ "type": "network", "path": "/proc/self/ns/net" }}
    ]
  }}
}}
"#,
                warmup = params.rtt_warmup,
                iters = params.rtt_iters,
                chunks = params.bulk_chunks,
                chunk_bytes = params.bulk_chunk_bytes,
            );
            fs::write(bundle_dir.join("config.json"), config_json)
                .ctx("write runsc OCI config.json")?;

            let cid = format!("rvisor-mh-3col-{}-t{trial}", std::process::id());
            let args = vec![
                format!("--root={}", state_dir.display()),
                "--platform=systrap".to_owned(),
                "--ignore-cgroups".to_owned(),
                "--network=sandbox".to_owned(),
                "run".to_owned(),
                format!("--bundle={}", bundle_dir.display()),
                cid,
            ];
            let res = try_run_subprocess_guest(
                tmp_dir,
                Path::new("runsc"),
                &args,
                "external",
                "runsc --network=sandbox remote",
            );
            let _ = fs::remove_dir_all(&bundle_dir);
            let _ = fs::remove_dir_all(&state_dir);
            res
        }

        #[allow(clippy::too_many_arguments)]
        fn run_rvisor_multihost_l4_trial<P: Platform + 'static>(
            ctl: &mut Ctl,
            platform: Arc<P>,
            platform_label: &str,
            guest_elf: &[u8],
            argv: &[&[u8]],
            local_ip: IpAddr,
            edge_tunnel_addr: StdSocketAddr,
            epoch: u64,
        ) -> Res<BenchSample> {
            let pool_cfg = PoolConfig::default();
            let mut alloc = PortBlockAllocator::new(pool_cfg).ctx("PortBlockAllocator::new")?;
            alloc
                .register_address(PoolId::Shared, MH_SHARED_NAT_IP, MH_REGION)
                .ctx("register shared nat ip")?;
            let grant = alloc
                .allocate_block(PoolId::Shared, MH_JOB_ID, 1_000)
                .ctx("allocate egress port block")?;

            let locations = Arc::new(InMemoryLocationDirectory::new());
            let aliases = Arc::new(InMemoryAliasDirectory::new());
            let upstream = Arc::new(MockUpstreamResolver::new());
            let clock = Arc::new(ManualClock::new(10_000));
            let mut sw_cfg = SwitchConfig::new(epoch, MH_REGION, [0x5Au8; 32], [0xC3u8; 32]);
            sw_cfg.tunnel_crypto.intra_region_key = Some(MH_INTRA_KEY);
            sw_cfg.edge_addrs.insert(MH_REGION, edge_tunnel_addr);
            sw_cfg.default_edge_addr = Some(edge_tunnel_addr);
            sw_cfg.authenticated_edges.insert(edge_tunnel_addr);

            let sw_transport = Arc::new(
                UdpTunnelTransport::bind(StdSocketAddr::new(local_ip, 0))
                    .ctx("bind switch udp transport")?,
            );
            let switch_tunnel_port = sw_transport.local_addr().port();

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
                .ctx("Switch::new")?,
            );

            let (shm_port, warden_nic) = SharedMemNicPort::pair().ctx("SharedMemNicPort::pair")?;
            let shm_port = Arc::new(shm_port);
            let _sw_ipv6 = switch
                .register_sandbox(SandboxRegistration {
                    job_id: MH_JOB_ID,
                    tenant_id: MH_TENANT_ID,
                    network_id: MH_NETWORK_ID,
                    epoch: PlacementEpoch(epoch),
                    lease_deadline_ms: u64::MAX,
                    egress_blocks: vec![EgressBlock {
                        region_id: MH_REGION,
                        public_ipv4: MH_SHARED_NAT_IP,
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
                .ctx("register sandbox")?;

            locations.upsert(LocationEntry {
                job_id: MH_JOB_ID,
                worker_id: switch.worker_id(),
                worker_addr: switch.local_tunnel_addr(),
                region_id: MH_REGION,
                epoch: PlacementEpoch(epoch),
                tenant_id: MH_TENANT_ID,
                environment_id: 0,
                network_id: MH_NETWORK_ID,
                mesh_ids: MeshSet::EMPTY,
            });

            let guest_ident = SandboxNetworkIdentity::new_default(NetJobId::new(
                MH_JOB_ID.shard,
                MH_JOB_ID.sequence,
            ));
            let guest_stack = Arc::new(NetStack::new(guest_ident, 4, TcpConfig::default()));
            guest_stack.add_egress_block(EgressPortBlock::from_placement_u64(
                grant.to_placement_u64(),
                MH_REGION,
                pool_cfg.port_start,
            ));
            let guest_net = NetSubsystem::new(guest_stack);

            let nic_driver = Arc::new(NetSubsystemNicDriver::new(Arc::clone(&guest_net)));
            let mut warden_pump = WardenShmNicPump::spawn(
                warden_nic,
                nic_driver as Arc<dyn WardenNicDriver>,
                WardenNicPumpConfig::default(),
            )
            .ctx("WardenShmNicPump::spawn")?;
            guest_net.set_tx_waker(Some(warden_pump.tx_waker()));

            let mut switch_pump = SwitchPumpGuard::spawn(Arc::clone(&switch));

            // Tell remote peer to update SandboxLocation with bumped PlacementEpoch and reset
            // its NetStack echo listener before we launch the guest.
            ctl.call(&format!("NEXT_TRIAL {switch_tunnel_port}"), "OK", 0)?;

            let udp_err_before = read_linux_udp_rcvbuf_errors();
            let stdout = execute_rvisor_guest(
                platform,
                &format!("{platform_label} L4 multihost HMAC"),
                &guest_net,
                guest_elf,
                argv,
            );
            let udp_err_after = read_linux_udp_rcvbuf_errors();
            let udp_drops = match (udp_err_before, udp_err_after) {
                (Some(b), Some(a)) => Some(a.saturating_sub(b)),
                _ => None,
            };

            guest_net.set_tx_waker(None);
            warden_pump.shutdown();
            switch_pump.stop_and_join();
            let shm_rx_drops = shm_port.stats().rx_dropped_frames;

            let mut sample = parse_guest_result(&stdout, "external");
            sample.shm_rx_drops = shm_rx_drops;
            sample.udp_rcvbuf_drops = udp_drops;
            Ok(sample)
        }

        fn run_guest(
            peer_ctrl: StdSocketAddr,
            mode_label: &str,
            params: &MultihostParams,
        ) -> Res<()> {
            let tmp = TempDirGuard::new("rvisor-guest-tcp-3col-mh");
            let (guest_bin_path, guest_elf) = compile_guest_bench(&tmp.0);
            let state = host_state();
            let runsc_version = detect_runsc();
            let mut runsc_mode = resolve_runsc_mode(&runsc_version);

            let probe_udp = UdpSocket::bind("127.0.0.1:0").ctx("bind probe udp")?;
            let (udp_eff_rcv, udp_eff_snd) = configure_udp_socket_buffers(
                &probe_udp,
                DEFAULT_UDP_SOCKET_BUF_BYTES,
                DEFAULT_UDP_SOCKET_BUF_BYTES,
            );
            drop(probe_udp);

            let tcp_default = TcpConfig::default();

            println!(
                "=== Two-Host 3-Column Live Guest TCP Benchmark (native Linux | gVisor runsc | rvisor Layer 4 HMAC) ==="
            );
            println!("mode={mode_label} trials={}", params.trials);
            println!(
                "workload: rtt_warmup={} rtt_iters={} (64 B echo), bulk={}x{} B ({} KiB sent + echoed), rvisor SO_SNDBUF request={}",
                params.rtt_warmup,
                params.rtt_iters,
                params.bulk_chunks,
                params.bulk_chunk_bytes,
                params.bulk_total_bytes() / 1024,
                ext_sndbuf(),
            );
            println!(
                "rvisor_tcp_config: TcpConfig::default() (mtu={}, rcvbuf={}->{}, sndbuf={}->{}, autotuning={})",
                tcp_default.mtu,
                tcp_default.default_rcvbuf,
                tcp_default.max_rcvbuf,
                tcp_default.default_sndbuf,
                tcp_default.max_sndbuf,
                tcp_default.enable_rcv_autotuning,
            );
            println!(
                "udp_socket_buffers: requested={} B effective=(rcv={udp_eff_rcv} B, snd={udp_eff_snd} B)",
                DEFAULT_UDP_SOCKET_BUF_BYTES
            );
            match &runsc_version {
                Some(ver) => println!("runsc_version: {ver}"),
                None => println!("runsc_version: unavailable (not found in PATH)"),
            }
            println!("kvm_available: {}", state.kvm.is_some());
            println!(
                "role=guest connecting to peer control listener (deadline {}s)",
                CONNECT_DEADLINE.as_secs()
            );

            let conn = connect_with_deadline(peer_ctrl, CONNECT_DEADLINE)?;
            let local_ip = conn.local_addr().ctx("control local_addr")?.ip();
            let peer_ip = conn.peer_addr().ctx("control peer_addr")?.ip();
            let mut ctl = Ctl::new(conn)?;

            let ready = ctl.call(
                &format!(
                    "HELLO 0 {} {} {} {} {}",
                    params.trials,
                    params.rtt_warmup,
                    params.rtt_iters,
                    params.bulk_chunks,
                    params.bulk_chunk_bytes
                ),
                "READY",
                2,
            )?;
            let native_tcp_port = ready[0] as u16;
            let edge_tunnel_port = ready[1] as u16;
            let edge_tunnel_addr = StdSocketAddr::new(peer_ip, edge_tunnel_port);

            let native_ext_args: Vec<String> = vec![
                "external".to_owned(),
                peer_ip.to_string(),
                native_tcp_port.to_string(),
                params.rtt_warmup.to_string(),
                params.rtt_iters.to_string(),
                params.bulk_chunks.to_string(),
                params.bulk_chunk_bytes.to_string(),
            ];
            let rvisor_ext_argv_owned = build_mh_external_argv("198.51.100.10", PEER_PORT, params);
            let rvisor_ext_argv_refs: Vec<&[u8]> =
                rvisor_ext_argv_owned.iter().map(Vec::as_slice).collect();

            println!("\n=== Per-Trial Raw Output ({mode_label}) ===");

            let mut native_samples = Vec::with_capacity(params.trials);
            let mut runsc_samples = Vec::with_capacity(params.trials);
            let mut l4_systrap_samples = Vec::with_capacity(params.trials);
            let mut l4_kvm_samples = Vec::with_capacity(params.trials);
            let mut epoch_seq = 1u64;

            for trial in 1..=params.trials {
                // Column 1: Native Linux (real hop)
                let s_native = run_subprocess_guest(
                    &tmp.0,
                    &guest_bin_path,
                    &native_ext_args,
                    "external",
                    "native remote TCP echo",
                );
                print_w2_trial_line(trial, "native Linux (remote TCP echo)", &s_native, "");
                native_samples.push(s_native);

                // Column 2: gVisor runsc (real hop, strictly labelled)
                match &runsc_mode {
                    RunscMode::HostInet => {
                        let mut runsc_args = vec![
                            "--platform=systrap".to_owned(),
                            "--rootless".to_owned(),
                            "--ignore-cgroups".to_owned(),
                            "--network=host".to_owned(),
                            "do".to_owned(),
                            "-quiet".to_owned(),
                            guest_bin_path.to_string_lossy().into_owned(),
                        ];
                        runsc_args.extend(native_ext_args.iter().cloned());
                        match try_run_subprocess_guest(
                            &tmp.0,
                            Path::new("runsc"),
                            &runsc_args,
                            "external",
                            "runsc --network=host remote",
                        ) {
                            Ok(s_runsc) => {
                                print_w2_trial_line(
                                    trial,
                                    "runsc (systrap, --network=host, hostinet)",
                                    &s_runsc,
                                    "",
                                );
                                runsc_samples.push(s_runsc);
                            }
                            Err(reason) => {
                                println!("  trial {trial} | runsc unavailable: {reason}");
                                runsc_mode = RunscMode::Unavailable(reason);
                            }
                        }
                    }
                    RunscMode::Sandbox => {
                        match try_run_runsc_sandbox_remote(
                            &tmp.0,
                            &guest_bin_path,
                            peer_ip,
                            native_tcp_port,
                            params,
                            trial,
                        ) {
                            Ok(s_runsc) => {
                                print_w2_trial_line(
                                    trial,
                                    "runsc (systrap, --network=sandbox)",
                                    &s_runsc,
                                    "",
                                );
                                runsc_samples.push(s_runsc);
                            }
                            Err(reason) => {
                                println!(
                                    "  trial {trial} | runsc --network=sandbox unavailable: {reason}"
                                );
                                runsc_mode = RunscMode::Unavailable(reason);
                            }
                        }
                    }
                    RunscMode::Unavailable(_) => {}
                }

                // Column 3a: rvisor Layer 4 (SeccompTrapPlatform, RVTN v2 HMAC)
                epoch_seq += 1;
                let s_l4_sys = run_rvisor_multihost_l4_trial(
                    &mut ctl,
                    Arc::clone(&state.systrap),
                    "SeccompTrapPlatform",
                    &guest_elf,
                    &rvisor_ext_argv_refs,
                    local_ip,
                    edge_tunnel_addr,
                    epoch_seq,
                )?;
                let extra_l4 = format!(
                    " shm_drops={} udp_drops={}",
                    s_l4_sys.shm_rx_drops,
                    s_l4_sys
                        .udp_rcvbuf_drops
                        .map_or_else(|| "-".to_owned(), |d| d.to_string())
                );
                print_w2_trial_line(
                    trial,
                    "rvisor L4 (SeccompTrap, RVTN v2 HMAC remote)",
                    &s_l4_sys,
                    &extra_l4,
                );
                l4_systrap_samples.push(s_l4_sys);

                // Column 3b: rvisor Layer 4 (KvmPlatform, RVTN v2 HMAC) when /dev/kvm is available
                if let Some(kvm) = &state.kvm {
                    epoch_seq += 1;
                    let s_l4_kvm = run_rvisor_multihost_l4_trial(
                        &mut ctl,
                        Arc::clone(kvm),
                        "KvmPlatform",
                        &guest_elf,
                        &rvisor_ext_argv_refs,
                        local_ip,
                        edge_tunnel_addr,
                        epoch_seq,
                    )?;
                    let extra_kvm = format!(
                        " shm_drops={} udp_drops={}",
                        s_l4_kvm.shm_rx_drops,
                        s_l4_kvm
                            .udp_rcvbuf_drops
                            .map_or_else(|| "-".to_owned(), |d| d.to_string())
                    );
                    print_w2_trial_line(
                        trial,
                        "rvisor L4 (KvmPlatform, RVTN v2 HMAC remote)",
                        &s_l4_kvm,
                        &extra_kvm,
                    );
                    l4_kvm_samples.push(s_l4_kvm);
                }
            }

            let bye = ctl.call("DONE", "BYE", 2)?;
            let (edge_tunnel_rx, edge_tunnel_tx) = (bye[0], bye[1]);

            let bulk_kib = params.bulk_total_bytes() / 1024;
            println!(
                "\n=== Summary Table — Two-Host 3-Column ({mode_label}, {}-Trial Median [min–max]) ===",
                params.trials
            );
            println!(
                "| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | {bulk_kib} KiB Echo Goodput (Mbps) | {bulk_kib} KiB Echo Goodput (MiB/s) | Total Retrans (`guest/peer`) |"
            );
            println!("|---|---:|---:|---:|---:|---:|");
            print_summary_row_w2("native Linux (remote TCP echo)", Some(&native_samples), "");
            let (runsc_label, runsc_reason) = match &runsc_mode {
                RunscMode::HostInet => (
                    "runsc (`--platform=systrap --network=host`, hostinet — NOT gVisor netstack)",
                    "",
                ),
                RunscMode::Sandbox => ("runsc (`--platform=systrap --network=sandbox`)", ""),
                RunscMode::Unavailable(reason) => (
                    "runsc (`--platform=systrap --network=sandbox`)",
                    reason.as_str(),
                ),
            };
            print_summary_row_w2(
                runsc_label,
                if runsc_samples.is_empty() {
                    None
                } else {
                    Some(&runsc_samples)
                },
                runsc_reason,
            );
            print_summary_row_w2(
                "rvisor Layer 4 (`SeccompTrapPlatform`, RVTN v2 HMAC-SHA256)",
                Some(&l4_systrap_samples),
                "",
            );
            print_summary_row_w2(
                "rvisor Layer 4 (`KvmPlatform`, RVTN v2 HMAC-SHA256)",
                if l4_kvm_samples.is_empty() {
                    None
                } else {
                    Some(&l4_kvm_samples)
                },
                "/dev/kvm unavailable",
            );
            println!("edge_tunnel_packets: rx={edge_tunnel_rx} tx={edge_tunnel_tx}");
            println!("role=guest done");
            Ok(())
        }

        // --------------------------------------------------------------------
        // Self-Contained Loopback Smoke Role (`RVISOR_NET_ROLE=multihost_smoke`)
        // --------------------------------------------------------------------

        fn run_smoke() -> Res<()> {
            let listener = TcpListener::bind("127.0.0.1:0").ctx("bind smoke control")?;
            let ctrl_addr = listener.local_addr().ctx("smoke control local_addr")?;
            let peer_handle = thread::Builder::new()
                .name("rvisor-mh-smoke-peer".to_owned())
                .spawn(move || serve_peer(listener))
                .ctx("spawn smoke peer thread")?;

            let smoke_params = MultihostParams::smoke();
            let guest_res = run_guest(ctrl_addr, "multihost_smoke (loopback)", &smoke_params);
            if guest_res.is_err() {
                // Unblock peer accept_with_deadline if guest failed before connecting.
                let _ = TcpStream::connect_timeout(&ctrl_addr, Duration::from_millis(200));
            }
            let peer_res = peer_handle
                .join()
                .map_err(|_| "smoke peer thread panicked".to_owned())?;
            guest_res.and(peer_res)
        }
    }
}
