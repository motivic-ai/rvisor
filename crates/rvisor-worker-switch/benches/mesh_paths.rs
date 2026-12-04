#![forbid(unsafe_code)]

//! Sandbox-to-sandbox mesh packet paths benchmark: `same-worker`, `cross-worker`, and `native`
//! measured in the same run, interleaved by round.
//!
//! Single host (default; both switches in one process over loopback):
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench mesh_paths
//! ```
//!
//! Two hosts (start in either order; see `BENCHMARKS.md`):
//! ```sh
//! RVISOR_NET_ROLE=a RVISOR_LISTEN=<ip>:<port> cargo bench -p rvisor-worker-switch --bench mesh_paths
//! RVISOR_NET_ROLE=b RVISOR_NET_PEER_ADDR=<ip>:<port> cargo bench -p rvisor-worker-switch --bench mesh_paths
//! ```
//!
//! Environment knobs (read by single-host mode and role `a`; ignored on role `b`, which takes the
//! loop mode from role `a`'s `HELLO`):
//! - `RVISOR_BENCH_ROUNDS`: rounds per invocation (default `5`).
//! - `RVISOR_BENCH_SECS`: seconds per one-way throughput window (default `3`, max `60`).
//! - `RVISOR_BENCH_RTT_ITERS`: closed-loop RTT samples per round after warm-up (default `20000`).
//! - `RVISOR_BENCH_BUSY_POLL`: `0` (default) uses production `Switch::run` (epoll); `1` busy-polls
//!   `Switch::poll_once` and spins the sandbox and native endpoints.

use std::env;
use std::fmt::Display;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_net::wire::NicFrameMeta;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    DEFAULT_UDP_SOCKET_BUF_BYTES, EgressPolicy, HMAC_TRAILER_LEN, InMemoryAliasDirectory,
    InMemoryLocationDirectory, LocationEntry, LocationLookup, MESH_ID_BIT, MeshSet,
    MockUpstreamResolver, NicPort, RateLimits, SandboxRegistration, SharedMemNicPort, Switch,
    SwitchConfig, SwitchStats, SystemMonotonicClock, TunnelHeader, TunnelTransport,
    UdpTunnelTransport, WardenShmNicHandle, build_ipv6_udp_packet, configure_udp_socket_buffers,
};

const INTRA_KEY: [u8; 32] = [0x7A; 32];
const INTER_KEY: [u8; 32] = [0x5A; 32];
const POLICY_KEY: [u8; 32] = [0xC3; 32];

const REGION: u16 = 1;
const WORKER_A: u64 = 1;
const WORKER_B: u64 = 2;
const TENANT_ID: u64 = 1;
const MESH_ID: u64 = MESH_ID_BIT | 1;

// Three distinct home networks so every sandbox-to-sandbox frame is forwarded solely by the shared
// mesh rule (`mesh_forwarded_frames`), never by same-network direct forwarding.
const NET_A: u64 = 10;
const NET_B_LOCAL: u64 = 20;
const NET_B_REMOTE: u64 = 30;

const JOB_A: JobId = JobId::new(1, 101);
const JOB_B_LOCAL: JobId = JobId::new(1, 102);
const JOB_B_REMOTE: JobId = JobId::new(1, 202);

const SRC_PORT: u16 = 40_000;
const DST_PORT: u16 = 50_000;

// Wire framing arithmetic (derived as in `multihost_tunnel.rs`):
// - Inner sandbox-to-sandbox packet: IPv6 (40 B) + UDP (8 B) = 48 B + UDP payload.
// - Tunnel encapsulation: 48 B RVTN v2 header + 32 B intra-region HMAC-SHA256 = 80 B.
// - Outer transport: IPv4/UDP = 28 B (or IPv6/UDP = 48 B).
// Target outer IPv4 datagram on the wire = 1400 B (fits under standard 1500 B Ethernet and
// 1400+ B private links without IP fragmentation; 1420 B over IPv6 outer):
//   inner IPv6/UDP = 1400 - 28 (outer IPv4/UDP) - 48 (RVTN) - 32 (HMAC) = 1292 B
//   UDP payload    = 1292 - 48 (inner IPv6/UDP) = 1244 B
const INNER_IPV6_UDP_HDR: usize = 40 + 8;
const OUTER_IPV4_UDP_HDR: usize = 20 + 8;
const OUTER_IPV6_UDP_HDR: usize = 40 + 8;
const TUNNEL_OVERHEAD: usize = TunnelHeader::WIRE_LEN + HMAC_TRAILER_LEN;
const TARGET_WIRE_MTU: usize = 1400;

const RTT_PAYLOAD: usize = 64;
const INNER_RTT_LEN: usize = INNER_IPV6_UDP_HDR + RTT_PAYLOAD;
const TUNNEL_RTT_UDP_LEN: usize = INNER_RTT_LEN + TUNNEL_OVERHEAD;
const TUNNEL_RTT_WIRE_V4: usize = TUNNEL_RTT_UDP_LEN + OUTER_IPV4_UDP_HDR;
const TUNNEL_RTT_WIRE_V6: usize = TUNNEL_RTT_UDP_LEN + OUTER_IPV6_UDP_HDR;
const NATIVE_RTT_WIRE_V4: usize = RTT_PAYLOAD + OUTER_IPV4_UDP_HDR;
const NATIVE_RTT_WIRE_V6: usize = RTT_PAYLOAD + OUTER_IPV6_UDP_HDR;
const BULK_PAYLOAD: usize =
    TARGET_WIRE_MTU - OUTER_IPV4_UDP_HDR - TUNNEL_OVERHEAD - INNER_IPV6_UDP_HDR;
const INNER_BULK_LEN: usize = INNER_IPV6_UDP_HDR + BULK_PAYLOAD;
const TUNNEL_BULK_UDP_LEN: usize = INNER_BULK_LEN + TUNNEL_OVERHEAD;
const TUNNEL_BULK_WIRE_V4: usize = TUNNEL_BULK_UDP_LEN + OUTER_IPV4_UDP_HDR;
const TUNNEL_BULK_WIRE_V6: usize = TUNNEL_BULK_UDP_LEN + OUTER_IPV6_UDP_HDR;
const NATIVE_BULK_WIRE_V4: usize = BULK_PAYLOAD + OUTER_IPV4_UDP_HDR;
const NATIVE_BULK_WIRE_V6: usize = BULK_PAYLOAD + OUTER_IPV6_UDP_HDR;

const CONNECT_DEADLINE: Duration = Duration::from_secs(600);
const LOCAL_CONNECT_DEADLINE: Duration = Duration::from_secs(10);
const ACCEPT_DEADLINE: Duration = Duration::from_secs(900);
const IDLE_DEADLINE: Duration = Duration::from_secs(300);
const PHASE_DEADLINE: Duration = Duration::from_secs(180);
const RTT_TIMEOUT: Duration = Duration::from_millis(200);
const RTT_MAX_ATTEMPTS: u64 = 3;
const DRAIN_DEADLINE: Duration = Duration::from_secs(10);
const QUIET_WINDOW: Duration = Duration::from_millis(100);
const POLL_STEP: Duration = Duration::from_millis(20);
const SPIN_IDLE: Duration = Duration::from_millis(10);

const COLS: [&str; 3] = ["same-worker", "cross-worker", "native"];
const BENCH_ENV_KNOBS: [&str; 4] = [
    "RVISOR_BENCH_BUSY_POLL",
    "RVISOR_BENCH_ROUNDS",
    "RVISOR_BENCH_SECS",
    "RVISOR_BENCH_RTT_ITERS",
];

type Res<T> = Result<T, String>;

trait Ctx<T> {
    fn ctx(self, what: &str) -> Res<T>;
}

impl<T, E: Display> Ctx<T> for Result<T, E> {
    fn ctx(self, what: &str) -> Res<T> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

fn warn_ignored_role_b_knobs() {
    let set: Vec<&str> = BENCH_ENV_KNOBS
        .into_iter()
        .filter(|k| env::var_os(k).is_some())
        .collect();
    if !set.is_empty() {
        println!(
            "role=b: ignoring {} (role=a decides measurement knobs)",
            set.join(", ")
        );
    }
}

fn main() -> ExitCode {
    let role = env::var("RVISOR_NET_ROLE").unwrap_or_default();
    let result = match role.as_str() {
        "" => Params::from_env().and_then(|p| single_host(&p)),
        "a" => Params::from_env().and_then(|p| {
            env_addr("RVISOR_LISTEN")
                .and_then(|a| TcpListener::bind(a).ctx("bind RVISOR_LISTEN"))
                .and_then(|l| run_role_a(l, ACCEPT_DEADLINE, "two-host", true, &p))
        }),
        "b" => {
            warn_ignored_role_b_knobs();
            env_addr("RVISOR_NET_PEER_ADDR").and_then(|a| run_role_b(a, CONNECT_DEADLINE, true))
        }
        other => Err(format!("unknown RVISOR_NET_ROLE `{other}` (expected a|b)")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mesh_paths: error: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Params {
    rounds: usize,
    rtt_iters: usize,
    rtt_warmup: usize,
    bulk_secs: u64,
    busy_poll: bool,
}

impl Params {
    fn from_env() -> Res<Self> {
        let rounds = env_num("RVISOR_BENCH_ROUNDS", 5)? as usize;
        let bulk_secs = env_num("RVISOR_BENCH_SECS", 3)?;
        if bulk_secs > 60 {
            return Err("RVISOR_BENCH_SECS must be at most 60".to_owned());
        }
        let rtt_iters = env_num("RVISOR_BENCH_RTT_ITERS", 20_000)? as usize;
        let rtt_warmup = (rtt_iters / 10).max(100);
        let busy_poll = env_flag("RVISOR_BENCH_BUSY_POLL", false)?;
        Ok(Self {
            rounds,
            rtt_iters,
            rtt_warmup,
            bulk_secs,
            busy_poll,
        })
    }
}

fn env_addr(name: &str) -> Res<SocketAddr> {
    let v = env::var(name).map_err(|_| format!("{name} must be set to <ip>:<port>"))?;
    v.parse()
        .map_err(|_| format!("{name} is not a valid <ip>:<port>"))
}

fn env_num(name: &str, default: u64) -> Res<u64> {
    let n = match env::var(name) {
        Ok(v) => v
            .parse()
            .map_err(|_| format!("{name} is not a valid positive integer"))?,
        Err(_) => default,
    };
    if n == 0 {
        return Err(format!("{name} must be at least 1"));
    }
    Ok(n)
}

fn env_flag(name: &str, default: bool) -> Res<bool> {
    match env::var(name).as_deref() {
        Err(_) => Ok(default),
        Ok("0") => Ok(false),
        Ok("1") => Ok(true),
        Ok(_) => Err(format!("{name} must be 0 or 1")),
    }
}

fn single_host(p: &Params) -> Res<()> {
    let listener = TcpListener::bind("127.0.0.1:0").ctx("bind loopback control")?;
    let addr = listener.local_addr().ctx("loopback control local_addr")?;
    let role_b = thread::Builder::new()
        .name("mesh-bench-b".into())
        .spawn(move || run_role_b(addr, LOCAL_CONNECT_DEADLINE, false))
        .ctx("spawn role b thread")?;
    let res_a = run_role_a(
        listener,
        LOCAL_CONNECT_DEADLINE,
        "single-host loopback",
        false,
        p,
    );
    let res_b = role_b
        .join()
        .map_err(|_| "role b thread panicked".to_owned())?;
    res_a.and(res_b)
}

// Isolated helper so any signature change to `Switch::set_mesh_memberships` touches one line.
fn set_sandbox_meshes(sw: &Switch, job_id: JobId, meshes: MeshSet) -> Res<()> {
    sw.set_mesh_memberships(job_id, 0, meshes)
        .ctx("set_mesh_memberships")
}

fn shared_mesh_set() -> Res<MeshSet> {
    MeshSet::new(&[MESH_ID]).ctx("create shared MeshSet")
}

fn make_switch_config(worker_id: u64) -> SwitchConfig {
    let mut cfg = SwitchConfig::new(worker_id, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
    cfg
}

fn register_mesh_sandbox(
    sw: &Switch,
    job_id: JobId,
    network_id: u64,
    meshes: MeshSet,
    busy_poll: bool,
) -> Res<(Ipv6Addr, WardenShmNicHandle)> {
    let (port, mut warden) = SharedMemNicPort::pair().ctx("SharedMemNicPort::pair")?;
    if !busy_poll {
        warden.set_spin_iters(0);
    }
    let ipv6 = sw
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id: TENANT_ID,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .ctx("register_sandbox")?;
    set_sandbox_meshes(sw, job_id, meshes)?;
    Ok((ipv6, warden))
}

// ---------------------------------------------------------------------------
// Host metadata & socket helpers (never prints addresses, hostnames, or iface names)
// ---------------------------------------------------------------------------

fn kernel_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release/bench (optimized)"
    }
}

fn loop_mode_label(busy_poll: bool) -> &'static str {
    if busy_poll {
        "busy-poll (Switch::poll_once)"
    } else {
        "event-driven (Switch::run)"
    }
}

fn udp_socket(ip: IpAddr) -> Res<(UdpSocket, usize, usize)> {
    let s = UdpSocket::bind((ip, 0)).ctx("bind udp")?;
    let (rcv, snd) = configure_udp_socket_buffers(
        &s,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
    );
    Ok((s, rcv, snd))
}

fn set_udp_recv_mode(sock: &UdpSocket, busy_poll: bool, timeout: Duration, label: &str) -> Res<()> {
    sock.set_nonblocking(busy_poll).ctx(label)?;
    if !busy_poll {
        sock.set_read_timeout(Some(timeout)).ctx(label)?;
    }
    Ok(())
}

// Waits until `counter()` reaches `target` (if any) or stays unchanged for `QUIET_WINDOW`,
// returning `false` if `DRAIN_DEADLINE` elapses first.
fn wait_counter_quiet(
    mut counter: impl FnMut() -> u64,
    target: Option<u64>,
    step: Duration,
) -> bool {
    let mut prev = counter();
    let end = Instant::now() + DRAIN_DEADLINE;
    let mut quiet_since = Instant::now();
    while Instant::now() < end {
        if target.is_some_and(|t| prev >= t) {
            return true;
        }
        thread::sleep(step);
        let now = counter();
        if now != prev {
            prev = now;
            quiet_since = Instant::now();
        } else if quiet_since.elapsed() >= QUIET_WINDOW {
            return true;
        }
    }
    false
}

// MTU of the link the kernel routes `peer` over (longest-prefix match in `/proc/net/route`), so
// an unrelated interface with a smaller MTU does not raise a false fragmentation warning.
// 0 when unknown: an IPv6 peer, or no matching route.
fn link_mtu(peer: IpAddr) -> usize {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let mtu_of = |iface: &str| {
        read(&format!("/sys/class/net/{iface}/mtu"))
            .trim()
            .parse()
            .unwrap_or(0)
    };
    if peer.is_loopback() {
        return mtu_of("lo");
    }
    let IpAddr::V4(peer) = peer else {
        return 0;
    };
    let peer = u32::from(peer);
    read("/proc/net/route")
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let dst = u32::from_be(u32::from_str_radix(f.get(1)?, 16).ok()?);
            let mask = u32::from_be(u32::from_str_radix(f.get(7)?, 16).ok()?);
            (peer & mask == dst).then(|| (mask.count_ones(), f[0].to_owned()))
        })
        .max_by_key(|(bits, _)| *bits)
        .map_or(0, |(_, iface)| mtu_of(&iface))
}

// Cumulative kernel receive-buffer drop counter for the UDP socket bound to exact local `addr`
// from `/proc/net/udp` (IPv4) or `/proc/net/udp6` (IPv6).
fn udp_kernel_drops(addr: SocketAddr) -> Option<u64> {
    let (path, want) = match addr {
        SocketAddr::V4(v4) => (
            "/proc/net/udp",
            format!(
                "{:08X}:{:04X}",
                u32::from_ne_bytes(v4.ip().octets()),
                v4.port()
            ),
        ),
        SocketAddr::V6(v6) => {
            let o = v6.ip().octets();
            let w = |i: usize| u32::from_ne_bytes([o[i], o[i + 1], o[i + 2], o[i + 3]]);
            (
                "/proc/net/udp6",
                format!(
                    "{:08X}{:08X}{:08X}{:08X}:{:04X}",
                    w(0),
                    w(4),
                    w(8),
                    w(12),
                    v6.port()
                ),
            )
        }
    };
    let text = std::fs::read_to_string(path).ok()?;
    let (mut found, mut sum) = (false, 0u64);
    for l in text.lines().skip(1) {
        let mut f = l.split_whitespace();
        if f.nth(1) == Some(want.as_str()) {
            sum += f.last()?.parse::<u64>().ok()?;
            found = true;
        }
    }
    found.then_some(sum)
}

// ---------------------------------------------------------------------------
// Control channel & stats wire helpers
// ---------------------------------------------------------------------------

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
            .ctx("control write")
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
        parse_fields(&self.recv()?, expect, n)
    }

    fn call_within(
        &mut self,
        line: &str,
        expect: &str,
        n: usize,
        limit: Duration,
    ) -> Res<Vec<u64>> {
        self.writer
            .set_read_timeout(Some(limit))
            .ctx("control read timeout")?;
        let r = self.call(line, expect, n);
        let _ = self.writer.set_read_timeout(Some(IDLE_DEADLINE));
        r
    }
}

fn parse_fields(line: &str, expect: &str, n: usize) -> Res<Vec<u64>> {
    let mut it = line.split_whitespace();
    if it.next() != Some(expect) {
        return Err(format!("control expected `{expect}`, got `{line}`"));
    }
    let v: Vec<u64> = it.filter_map(|f| f.parse().ok()).collect();
    if v.len() != n {
        return Err(format!(
            "control expected {n} integers after `{expect}`, got `{line}`"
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
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > end {
                    return Err(format!(
                        "role a: no peer connected within {}s",
                        deadline.as_secs()
                    ));
                }
                thread::sleep(POLL_STEP);
            }
            Err(e) => return Err(format!("accept: {e}")),
        }
    }
}

fn connect_with_deadline(addr: SocketAddr, deadline: Duration) -> Res<TcpStream> {
    let end = Instant::now() + deadline;
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() > end => {
                return Err(format!(
                    "role b: peer unreachable after {}s ({})",
                    deadline.as_secs(),
                    e.kind()
                ));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

const ROUTE_COUNTER_FIELDS: usize = 12;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct RouteCounters {
    local_forwarded_frames: u64,
    mesh_forwarded_frames: u64,
    tunnel_tx_datagrams: u64,
    tunnel_rx_datagrams: u64,
    gro_frames_delivered: u64,
    cross_tenant_drops: u64,
    crypto_auth_drops: u64,
    stale_epoch_drops: u64,
    rate_limited_drops: u64,
    lease_fenced_drops: u64,
    tunnel_recv_errors: u64,
    tunnel_tx_failed_datagrams: u64,
}

impl RouteCounters {
    fn from_stats(s: &SwitchStats) -> Self {
        Self::from_array([
            s.local_forwarded_frames,
            s.mesh_forwarded_frames,
            s.tunnel_tx_datagrams,
            s.tunnel_rx_datagrams,
            s.gro_frames_delivered,
            s.cross_tenant_drops,
            s.crypto_auth_drops,
            s.stale_epoch_drops,
            s.rate_limited_drops,
            s.lease_fenced_drops,
            s.tunnel_recv_errors,
            s.tunnel_tx_failed_datagrams,
        ])
    }

    fn as_array(&self) -> [u64; ROUTE_COUNTER_FIELDS] {
        [
            self.local_forwarded_frames,
            self.mesh_forwarded_frames,
            self.tunnel_tx_datagrams,
            self.tunnel_rx_datagrams,
            self.gro_frames_delivered,
            self.cross_tenant_drops,
            self.crypto_auth_drops,
            self.stale_epoch_drops,
            self.rate_limited_drops,
            self.lease_fenced_drops,
            self.tunnel_recv_errors,
            self.tunnel_tx_failed_datagrams,
        ]
    }

    fn from_array(f: [u64; ROUTE_COUNTER_FIELDS]) -> Self {
        Self {
            local_forwarded_frames: f[0],
            mesh_forwarded_frames: f[1],
            tunnel_tx_datagrams: f[2],
            tunnel_rx_datagrams: f[3],
            gro_frames_delivered: f[4],
            cross_tenant_drops: f[5],
            crypto_auth_drops: f[6],
            stale_epoch_drops: f[7],
            rate_limited_drops: f[8],
            lease_fenced_drops: f[9],
            tunnel_recv_errors: f[10],
            tunnel_tx_failed_datagrams: f[11],
        }
    }

    fn delta(before: Self, after: Self) -> Self {
        let (b, a) = (before.as_array(), after.as_array());
        Self::from_array(std::array::from_fn(|i| a[i].saturating_sub(b[i])))
    }

    fn add_assign(&mut self, other: Self) {
        let (a, b) = (self.as_array(), other.as_array());
        *self = Self::from_array(std::array::from_fn(|i| a[i] + b[i]));
    }

    fn check_zero_drops(&self, label: &str) -> Res<()> {
        let drops = self.cross_tenant_drops
            + self.crypto_auth_drops
            + self.stale_epoch_drops
            + self.rate_limited_drops
            + self.lease_fenced_drops
            + self.tunnel_recv_errors;
        if drops != 0 {
            return Err(format!(
                "{label}: non-zero drop counters: cross_tenant={} crypto_auth={} stale_epoch={} rate_limited={} lease_fenced={} tunnel_recv_errors={}",
                self.cross_tenant_drops,
                self.crypto_auth_drops,
                self.stale_epoch_drops,
                self.rate_limited_drops,
                self.lease_fenced_drops,
                self.tunnel_recv_errors,
            ));
        }
        Ok(())
    }

    fn format_fields(&self) -> String {
        self.as_array()
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn from_fields(f: &[u64]) -> Res<Self> {
        let arr: [u64; ROUTE_COUNTER_FIELDS] = f.try_into().map_err(|_| {
            format!(
                "expected {ROUTE_COUNTER_FIELDS} route counter fields, got {}",
                f.len()
            )
        })?;
        Ok(Self::from_array(arr))
    }

    fn summary_str(&self) -> String {
        format!(
            "local={} mesh={} tun_tx={} tx_failed={} tun_rx={} drops(tenant={} auth={} epoch={} rate={} lease={} rx_err={})",
            self.local_forwarded_frames,
            self.mesh_forwarded_frames,
            self.tunnel_tx_datagrams,
            self.tunnel_tx_failed_datagrams,
            self.tunnel_rx_datagrams,
            self.cross_tenant_drops,
            self.crypto_auth_drops,
            self.stale_epoch_drops,
            self.rate_limited_drops,
            self.lease_fenced_drops,
            self.tunnel_recv_errors,
        )
    }
}

// ---------------------------------------------------------------------------
// RAII thread wrappers (guarantee clean thread join on every exit path)
// ---------------------------------------------------------------------------

struct SwitchThread {
    sw: Arc<Switch>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SwitchThread {
    fn spawn(sw: &Arc<Switch>, busy_poll: bool, name: &str) -> Res<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (bg, stop_bg) = (Arc::clone(sw), Arc::clone(&stop));
        let handle = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                if busy_poll {
                    while !stop_bg.load(Ordering::Relaxed) {
                        bg.poll_once();
                    }
                } else {
                    bg.run();
                }
            })
            .ctx("spawn switch thread")?;
        Ok(Self {
            sw: Arc::clone(sw),
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for SwitchThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.sw.stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

enum ResponderCmd {
    StartBulk(Sender<()>),
    FinishBulk(Sender<(u64, u64)>),
}

struct SandboxResponder {
    stop: Arc<AtomicBool>,
    bulk_finish: Arc<AtomicBool>,
    echoed: Arc<AtomicU64>,
    cmd_tx: Option<Sender<ResponderCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl SandboxResponder {
    fn spawn(nic: WardenShmNicHandle, busy_poll: bool, name: &str) -> Res<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let bulk_finish = Arc::new(AtomicBool::new(false));
        let echoed = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop_bg = Arc::clone(&stop);
        let bulk_finish_bg = Arc::clone(&bulk_finish);
        let echoed_bg = Arc::clone(&echoed);
        let handle = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                responder_loop(
                    nic,
                    busy_poll,
                    cmd_rx,
                    &stop_bg,
                    &bulk_finish_bg,
                    &echoed_bg,
                )
            })
            .ctx("spawn sandbox responder")?;
        Ok(Self {
            stop,
            bulk_finish,
            echoed,
            cmd_tx: Some(cmd_tx),
            handle: Some(handle),
        })
    }

    fn echoed_count(&self) -> u64 {
        self.echoed.load(Ordering::Acquire)
    }

    fn start_bulk(&self) -> Res<()> {
        self.bulk_finish.store(false, Ordering::Release);
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .as_ref()
            .ok_or_else(|| "responder closed".to_owned())?
            .send(ResponderCmd::StartBulk(tx))
            .ctx("responder StartBulk send")?;
        rx.recv_timeout(DRAIN_DEADLINE)
            .ctx("responder StartBulk ack")
    }

    fn finish_bulk(&self) -> Res<(u64, u64)> {
        self.bulk_finish.store(true, Ordering::Release);
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .as_ref()
            .ok_or_else(|| "responder closed".to_owned())?
            .send(ResponderCmd::FinishBulk(tx))
            .ctx("responder FinishBulk send")?;
        rx.recv_timeout(DRAIN_DEADLINE + Duration::from_secs(2))
            .ctx("responder FinishBulk result")
    }
}

impl Drop for SandboxResponder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.bulk_finish.store(true, Ordering::Release);
        self.cmd_tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// Swapping IPv6 source/destination (16 B each) and UDP source/destination ports (2 B each)
// preserves the IPv6 UDP checksum.
fn swap_ipv6_udp(pkt: &mut [u8]) {
    pkt[8..40].rotate_left(16);
    pkt[40..44].rotate_left(2);
}

#[derive(Default)]
struct BulkSinkState {
    received: u64,
    first: Option<Instant>,
    last: Option<Instant>,
    quiet_since: Option<Instant>,
    finish_started: Option<Instant>,
}

impl BulkSinkState {
    fn on_packet(&mut self, matched: bool) {
        if matched {
            let now = Instant::now();
            self.first.get_or_insert(now);
            self.last = Some(now);
            self.received += 1;
        }
        self.quiet_since = None;
    }

    fn on_idle(&mut self, finishing: bool, busy_poll: bool) -> bool {
        if finishing {
            let now = Instant::now();
            let f0 = *self.finish_started.get_or_insert(now);
            let q0 = *self.quiet_since.get_or_insert(now);
            if now.duration_since(q0) >= QUIET_WINDOW || now.duration_since(f0) >= DRAIN_DEADLINE {
                return true;
            }
            if busy_poll {
                thread::sleep(Duration::from_millis(1));
            }
        } else if busy_poll {
            std::hint::spin_loop();
        }
        false
    }

    fn finish(self) -> (u64, u64) {
        let span_ns = match (self.first, self.last) {
            (Some(f), Some(l)) => l.saturating_duration_since(f).as_nanos() as u64,
            _ => 0,
        };
        (self.received, span_ns)
    }
}

enum NicRecv {
    Frame,
    Empty,
    Closed,
}

fn nic_recv_step(nic: &mut WardenShmNicHandle, buf: &mut Vec<u8>, busy_poll: bool) -> NicRecv {
    let r = if busy_poll {
        nic.try_recv_into(buf)
    } else {
        nic.recv_blocking_into(buf, Some(POLL_STEP))
    };
    match r {
        Ok(_) => NicRecv::Frame,
        Err(e) if e.is_would_block() || e.is_timed_out() => NicRecv::Empty,
        Err(_) => NicRecv::Closed,
    }
}

fn responder_loop(
    mut nic: WardenShmNicHandle,
    busy_poll: bool,
    cmds: Receiver<ResponderCmd>,
    stop: &AtomicBool,
    bulk_finish: &AtomicBool,
    echoed: &AtomicU64,
) {
    let mut buf = Vec::with_capacity(2048);
    let mut last_activity = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if let Ok(cmd) = cmds.try_recv() {
            match cmd {
                ResponderCmd::StartBulk(ack) => {
                    while nic.try_recv_into(&mut buf).is_ok() {}
                    let _ = ack.send(());
                    let (n, span_ns) =
                        responder_bulk_sink(&mut nic, busy_poll, stop, bulk_finish, &mut buf);
                    loop {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        match cmds.recv_timeout(POLL_STEP) {
                            Ok(ResponderCmd::FinishBulk(reply)) => {
                                let _ = reply.send((n, span_ns));
                                break;
                            }
                            Ok(ResponderCmd::StartBulk(_)) => return,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    last_activity = Instant::now();
                    continue;
                }
                ResponderCmd::FinishBulk(reply) => {
                    let _ = reply.send((0, 0));
                    continue;
                }
            }
        }

        match nic_recv_step(&mut nic, &mut buf, busy_poll) {
            NicRecv::Frame if buf.len() >= INNER_IPV6_UDP_HDR => {
                last_activity = Instant::now();
                swap_ipv6_udp(&mut buf);
                let meta = NicFrameMeta::new(0, 0, buf.len() as u32);
                loop {
                    let r = if busy_poll {
                        nic.tx_send_meta(meta, &buf)
                    } else {
                        nic.send_meta_blocking(meta, &buf, Some(POLL_STEP))
                    };
                    match r {
                        Ok(()) => break,
                        Err(e) if e.is_would_block() || e.is_timed_out() => {
                            if stop.load(Ordering::Acquire) {
                                return;
                            }
                            if busy_poll {
                                std::hint::spin_loop();
                            }
                        }
                        Err(_) => return,
                    }
                }
                echoed.fetch_add(1, Ordering::Release);
            }
            NicRecv::Frame => {}
            NicRecv::Empty => {
                if busy_poll {
                    idle_spin(last_activity);
                }
            }
            NicRecv::Closed => return,
        }
    }
}

fn responder_bulk_sink(
    nic: &mut WardenShmNicHandle,
    busy_poll: bool,
    stop: &AtomicBool,
    bulk_finish: &AtomicBool,
    buf: &mut Vec<u8>,
) -> (u64, u64) {
    let mut state = BulkSinkState::default();
    while !stop.load(Ordering::Acquire) {
        match nic_recv_step(nic, buf, busy_poll) {
            NicRecv::Frame => state.on_packet(buf.len() == INNER_BULK_LEN),
            NicRecv::Empty => {
                if state.on_idle(bulk_finish.load(Ordering::Acquire), busy_poll) {
                    break;
                }
            }
            NicRecv::Closed => break,
        }
    }
    state.finish()
}

fn idle_spin(last: Instant) {
    if last.elapsed() < SPIN_IDLE {
        std::hint::spin_loop();
    } else {
        thread::sleep(Duration::from_millis(1));
    }
}

struct NativeEchoThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl NativeEchoThread {
    fn spawn(sock: UdpSocket, busy_poll: bool) -> Res<Self> {
        set_udp_recv_mode(&sock, busy_poll, POLL_STEP, "native echo mode")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("mesh-native-echo".into())
            .spawn(move || {
                let mut buf = [0u8; 2048];
                let mut last = Instant::now();
                while !stop_bg.load(Ordering::Acquire) {
                    match sock.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            let _ = sock.send_to(&buf[..n], src);
                            last = Instant::now();
                        }
                        Err(_) if busy_poll => idle_spin(last),
                        Err(_) => {}
                    }
                }
            })
            .ctx("spawn native echo thread")?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for NativeEchoThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct NativeBulkSink {
    addr: SocketAddr,
    drops_before: Option<u64>,
    stop: Arc<AtomicBool>,
    finish: Arc<AtomicBool>,
    handle: Option<JoinHandle<(u64, u64, Option<u64>)>>,
}

impl NativeBulkSink {
    fn spawn(local_ip: IpAddr, busy_poll: bool) -> Res<Self> {
        let (sock, _, _) = udp_socket(local_ip)?;
        let addr = sock.local_addr().ctx("native bulk sink local_addr")?;
        set_udp_recv_mode(&sock, busy_poll, POLL_STEP, "native bulk sink mode")?;
        let drops_before = udp_kernel_drops(addr);
        let stop = Arc::new(AtomicBool::new(false));
        let finish = Arc::new(AtomicBool::new(false));
        let (stop_bg, finish_bg) = (Arc::clone(&stop), Arc::clone(&finish));
        let handle = thread::Builder::new()
            .name("mesh-native-sink".into())
            .spawn(move || {
                let mut buf = [0u8; 2048];
                let mut state = BulkSinkState::default();
                while !stop_bg.load(Ordering::Acquire) {
                    match sock.recv(&mut buf) {
                        Ok(n) => state.on_packet(n == BULK_PAYLOAD),
                        Err(_) => {
                            if state.on_idle(finish_bg.load(Ordering::Acquire), busy_poll) {
                                break;
                            }
                        }
                    }
                }
                let (received, span_ns) = state.finish();
                let drops_after = udp_kernel_drops(addr);
                drop(sock);
                (received, span_ns, drops_after)
            })
            .ctx("spawn native bulk sink")?;
        Ok(Self {
            addr,
            drops_before,
            stop,
            finish,
            handle: Some(handle),
        })
    }

    fn finish(mut self) -> Res<(u64, u64, Option<u64>)> {
        self.finish.store(true, Ordering::Release);
        let (received, span_ns, drops_after) = self
            .handle
            .take()
            .ok_or_else(|| "native bulk sink missing".to_owned())?
            .join()
            .map_err(|_| "native bulk sink panicked".to_owned())?;
        let drops_delta = self
            .drops_before
            .zip(drops_after)
            .map(|(a, b)| b.saturating_sub(a));
        Ok((received, span_ns, drops_delta))
    }
}

impl Drop for NativeBulkSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.finish.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Role B (host b: Switch 2 + Sandbox B_remote + native UDP responder)
// ---------------------------------------------------------------------------

fn run_role_b(peer_ctl: SocketAddr, connect_deadline: Duration, announce: bool) -> Res<()> {
    if announce {
        println!(
            "role=b connecting to role=a (deadline {}s)",
            connect_deadline.as_secs()
        );
    }
    let conn = connect_with_deadline(peer_ctl, connect_deadline)?;
    let local_ip = conn.local_addr().ctx("role b local_addr")?.ip();
    let host_a_ip = peer_ctl.ip();
    let mut ctl = Ctl::new(conn)?;

    let hello = parse_fields(&ctl.recv()?, "HELLO", 2)?;
    let sw1_tunnel_addr = SocketAddr::new(host_a_ip, hello[0] as u16);
    let busy_poll = hello[1] == 1;

    let mesh = shared_mesh_set()?;
    let locations = Arc::new(InMemoryLocationDirectory::new());
    locations.upsert(LocationEntry {
        job_id: JOB_A,
        worker_id: WORKER_A,
        worker_addr: sw1_tunnel_addr,
        region_id: REGION,
        epoch: PlacementEpoch(1),
        tenant_id: TENANT_ID,
        environment_id: 0,
        network_id: NET_A,
        mesh_ids: mesh,
    });

    let transport =
        UdpTunnelTransport::bind(SocketAddr::new(local_ip, 0)).ctx("bind switch 2 tunnel")?;
    let sw2_tunnel_addr = transport.local_addr();
    let sw2_tunnel_port = sw2_tunnel_addr.port();
    let sw2_gso = u8::from(transport.gso_enabled());
    let (sw2_rcv, sw2_snd) = transport.effective_socket_buffer_sizes();

    let sw2 = Arc::new(
        Switch::new(
            make_switch_config(WORKER_B),
            Arc::new(transport),
            locations as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(SystemMonotonicClock::new()),
            None,
        )
        .ctx("Switch 2")?,
    );

    let (_ip_b_remote, b_remote_nic) =
        register_mesh_sandbox(&sw2, JOB_B_REMOTE, NET_B_REMOTE, mesh, busy_poll)?;

    let (native_echo_sock, nat_b_rcv, nat_b_snd) = udp_socket(local_ip)?;
    let native_echo_port = native_echo_sock
        .local_addr()
        .ctx("native echo local_addr")?
        .port();

    let _sw2_thread = SwitchThread::spawn(&sw2, busy_poll, "mesh-sw2")?;
    let b_responder = SandboxResponder::spawn(b_remote_nic, busy_poll, "mesh-b-remote")?;
    let _native_echo = NativeEchoThread::spawn(native_echo_sock, busy_poll)?;

    ctl.send(&format!(
        "READY {sw2_tunnel_port} {native_echo_port} {sw2_rcv} {sw2_snd} {} {sw2_gso} {nat_b_rcv} {nat_b_snd}",
        link_mtu(peer_ctl.ip())
    ))?;

    let mut mesh_bulk_before: Option<(RouteCounters, Option<u64>)> = None;
    let mut native_sink: Option<NativeBulkSink> = None;

    loop {
        let line = ctl.recv()?;
        let cmd = line.split_whitespace().next().unwrap_or("");
        match cmd {
            "STATS" => {
                let c = RouteCounters::from_stats(&sw2.stats());
                ctl.send(&format!(
                    "STATS {} {}",
                    b_responder.echoed_count(),
                    c.format_fields()
                ))?;
            }
            "MESH_BULK_START" => {
                b_responder.start_bulk()?;
                let before = RouteCounters::from_stats(&sw2.stats());
                let kdrops = udp_kernel_drops(sw2_tunnel_addr);
                mesh_bulk_before = Some((before, kdrops));
                ctl.send("OK")?;
            }
            "MESH_BULK_STOP" => {
                let (before, kdrops_before) = mesh_bulk_before
                    .take()
                    .ok_or_else(|| "MESH_BULK_STOP without MESH_BULK_START".to_owned())?;
                // Wait for Switch 2 tunnel RX to settle, then drain B_remote's ring.
                wait_counter_quiet(|| sw2.stats().tunnel_rx_datagrams, None, POLL_STEP);
                let (received, span_ns) = b_responder.finish_bulk()?;
                let after = RouteCounters::from_stats(&sw2.stats());
                let delta = RouteCounters::delta(before, after);
                let (k_present, k_delta) = kdrops_before
                    .zip(udp_kernel_drops(sw2_tunnel_addr))
                    .map_or((0u64, 0u64), |(a, b)| (1, b.saturating_sub(a)));
                ctl.send(&format!(
                    "MESH_BULK_DONE {received} {span_ns} {k_present} {k_delta} {}",
                    delta.format_fields()
                ))?;
            }
            "NATIVE_BULK_START" => {
                let sink = NativeBulkSink::spawn(local_ip, busy_poll)?;
                let port = sink.addr.port();
                native_sink = Some(sink);
                ctl.send(&format!("NATIVE_BULK_READY {port}"))?;
            }
            "NATIVE_BULK_STOP" => {
                let sink = native_sink
                    .take()
                    .ok_or_else(|| "NATIVE_BULK_STOP without NATIVE_BULK_START".to_owned())?;
                let (received, span_ns, kdrops) = sink.finish()?;
                let (k_present, k_delta) = kdrops.map_or((0u64, 0u64), |d| (1, d));
                ctl.send(&format!(
                    "NATIVE_BULK_DONE {received} {span_ns} {k_present} {k_delta}"
                ))?;
            }
            "BYE" => {
                ctl.send("BYE")?;
                break;
            }
            _ => return Err(format!("role b: unknown control command `{line}`")),
        }
    }
    if announce {
        println!("role=b done");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Role A (host a: Switch 1 + Sandbox A + Sandbox B_local + benchmark driver)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone)]
struct RttMetrics {
    p50_us: f64,
    p90_us: f64,
    p99_us: f64,
    p999_us: f64,
    max_us: f64,
    sent: u64,
    received: u64,
    timeouts: u64,
}

#[derive(Copy, Clone)]
struct BulkMetrics {
    sent: u64,
    received: u64,
    pps: f64,
    mbps: f64,
    loss_pct: f64,
    kernel_drops: Option<u64>,
}

#[derive(Default)]
struct Collected {
    rtt: [Vec<RttMetrics>; 3],
    bulk: [Vec<BulkMetrics>; 3],
    same_worker_sw1: RouteCounters,
    cross_worker_sw1: RouteCounters,
    cross_worker_sw2: RouteCounters,
}

fn run_role_a(
    listener: TcpListener,
    accept_deadline: Duration,
    mode: &str,
    announce: bool,
    p: &Params,
) -> Res<()> {
    if announce {
        println!(
            "role=a waiting up to {}s for role=b",
            accept_deadline.as_secs()
        );
    }
    let conn = accept_with_deadline(&listener, accept_deadline)?;
    let local_ip = conn.local_addr().ctx("role a local_addr")?.ip();
    let host_b_ip = conn.peer_addr().ctx("role a peer_addr")?.ip();
    let mut ctl = Ctl::new(conn)?;

    let mesh = shared_mesh_set()?;
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let transport =
        UdpTunnelTransport::bind(SocketAddr::new(local_ip, 0)).ctx("bind switch 1 tunnel")?;
    let sw1_tunnel_port = transport.local_addr().port();
    let sw1_gso = transport.gso_enabled();
    let (sw1_rcv, sw1_snd) = transport.effective_socket_buffer_sizes();

    let ready = ctl.call(
        &format!("HELLO {sw1_tunnel_port} {}", u8::from(p.busy_poll)),
        "READY",
        8,
    )?;
    let sw2_tunnel_addr = SocketAddr::new(host_b_ip, ready[0] as u16);
    let native_echo_addr = SocketAddr::new(host_b_ip, ready[1] as u16);
    let (sw2_rcv, sw2_snd) = (ready[2] as usize, ready[3] as usize);
    let host_b_mtu = ready[4] as usize;
    let sw2_gso = ready[5] == 1;
    let (nat_b_rcv, nat_b_snd) = (ready[6] as usize, ready[7] as usize);

    locations.upsert(LocationEntry {
        job_id: JOB_B_REMOTE,
        worker_id: WORKER_B,
        worker_addr: sw2_tunnel_addr,
        region_id: REGION,
        epoch: PlacementEpoch(1),
        tenant_id: TENANT_ID,
        environment_id: 0,
        network_id: NET_B_REMOTE,
        mesh_ids: mesh,
    });

    let sw1 = Arc::new(
        Switch::new(
            make_switch_config(WORKER_A),
            Arc::new(transport),
            locations as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(SystemMonotonicClock::new()),
            None,
        )
        .ctx("Switch 1")?,
    );

    let (ip_a, mut nic_a) = register_mesh_sandbox(&sw1, JOB_A, NET_A, mesh, p.busy_poll)?;
    let (ip_b_local, nic_b_local) =
        register_mesh_sandbox(&sw1, JOB_B_LOCAL, NET_B_LOCAL, mesh, p.busy_poll)?;
    let ip_b_remote = sw1.address_config().sandbox_ipv6(JOB_B_REMOTE);

    let _sw1_thread = SwitchThread::spawn(&sw1, p.busy_poll, "mesh-sw1")?;
    let b_local_responder = SandboxResponder::spawn(nic_b_local, p.busy_poll, "mesh-b-local")?;

    let (native_rtt_sock, nat_a_rtt_rcv, nat_a_rtt_snd) = udp_socket(local_ip)?;
    let (native_bulk_tx, nat_a_bulk_rcv, nat_a_bulk_snd) = udp_socket(local_ip)?;

    let outer_hdr = if local_ip.is_ipv6() {
        OUTER_IPV6_UDP_HDR
    } else {
        OUTER_IPV4_UDP_HDR
    };
    let tunnel_rtt_wire = TUNNEL_RTT_UDP_LEN + outer_hdr;
    let native_rtt_wire = RTT_PAYLOAD + outer_hdr;
    let tunnel_bulk_wire = TUNNEL_BULK_UDP_LEN + outer_hdr;
    let native_bulk_wire = BULK_PAYLOAD + outer_hdr;
    let host_a_mtu = link_mtu(host_b_ip);
    let cpus = thread::available_parallelism().map_or(0, |n| n.get());

    println!(
        "=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ==="
    );
    println!(
        "mode={mode} rounds={} rtt_iters={} rtt_warmup={} bulk_secs={} switch_loop={}",
        p.rounds,
        p.rtt_iters,
        p.rtt_warmup,
        p.bulk_secs,
        loop_mode_label(p.busy_poll),
    );
    println!(
        "env: arch={} os={} kernel={} cpus={} profile={}",
        env::consts::ARCH,
        env::consts::OS,
        kernel_release(),
        cpus,
        build_profile(),
    );
    println!(
        "payloads: rtt={RTT_PAYLOAD} B UDP (same-worker ring={INNER_RTT_LEN} B, cross-worker on-wire={tunnel_rtt_wire} B [IPv4={TUNNEL_RTT_WIRE_V4} B, IPv6={TUNNEL_RTT_WIRE_V6} B], native on-wire={native_rtt_wire} B [IPv4={NATIVE_RTT_WIRE_V4} B, IPv6={NATIVE_RTT_WIRE_V6} B])"
    );
    println!(
        "          bulk={BULK_PAYLOAD} B UDP (same-worker ring={INNER_BULK_LEN} B, cross-worker on-wire={tunnel_bulk_wire} B [IPv4={TUNNEL_BULK_WIRE_V4} B, IPv6={TUNNEL_BULK_WIRE_V6} B, tunnel UDP={TUNNEL_BULK_UDP_LEN} B: +{RVTN}B RVTN +{HMAC}B HMAC], native on-wire={native_bulk_wire} B [IPv4={NATIVE_BULK_WIRE_V4} B, IPv6={NATIVE_BULK_WIRE_V6} B])",
        RVTN = TunnelHeader::WIRE_LEN,
        HMAC = HMAC_TRAILER_LEN,
    );
    println!(
        "bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram"
    );
    println!(
        "tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT={}, switch2 UDP_SEGMENT={}",
        if sw1_gso { "available" } else { "unavailable" },
        if sw2_gso { "available" } else { "unavailable" },
    );
    println!(
        "socket buffers rcv/snd bytes (kernel-reported): switch1 {sw1_rcv}/{sw1_snd}, switch2 {sw2_rcv}/{sw2_snd}, native_a(rtt {nat_a_rtt_rcv}/{nat_a_rtt_snd}, bulk {nat_a_bulk_rcv}/{nat_a_bulk_snd}), native_b {nat_b_rcv}/{nat_b_snd}"
    );
    let bufs = [
        sw1_rcv,
        sw1_snd,
        sw2_rcv,
        sw2_snd,
        nat_a_rtt_rcv,
        nat_a_rtt_snd,
        nat_a_bulk_rcv,
        nat_a_bulk_snd,
        nat_b_rcv,
        nat_b_snd,
    ];
    if bufs.iter().any(|&b| b < 2 * DEFAULT_UDP_SOCKET_BUF_BYTES) {
        println!(
            "WARNING: a UDP socket buffer was clamped below the {DEFAULT_UDP_SOCKET_BUF_BYTES} B request; raise net.core.rmem_max and net.core.wmem_max"
        );
    }
    println!(
        "mtu: host_a={host_a_mtu}, host_b={host_b_mtu} (the link each host routes the other over; 0 = unknown); tunnel bulk datagram={tunnel_bulk_wire} B"
    );
    if host_a_mtu > 0 && host_b_mtu > 0 && host_a_mtu.min(host_b_mtu) < tunnel_bulk_wire {
        println!(
            "WARNING: link MTU is below the {tunnel_bulk_wire} B tunnel bulk datagram; cross-worker bulk will fragment"
        );
    }

    let mut all = Collected::default();

    for round in 1..=p.rounds {
        println!("--- round {round}/{} ---", p.rounds);

        // =====================================================================
        // Column 1: same-worker (A -> Switch 1 -> B_local, shared mesh, no tunnel)
        // =====================================================================
        let sw1_before = RouteCounters::from_stats(&sw1.stats());
        let echoed_before = b_local_responder.echoed_count();
        let sw_rtt = sandbox_rtt(&mut nic_a, ip_a, ip_b_local, p)?;
        if sw_rtt.timeouts > 0 {
            quiet_drain_nic(&mut nic_a);
        }
        let sw1_after = RouteCounters::from_stats(&sw1.stats());
        let echoed_delta = b_local_responder
            .echoed_count()
            .saturating_sub(echoed_before);
        let d_sw_rtt = RouteCounters::delta(sw1_before, sw1_after);
        verify_same_worker_rtt(&d_sw_rtt, sw_rtt.sent, echoed_delta, sw_rtt.timeouts)?;

        b_local_responder.start_bulk()?;
        let sw1_before = RouteCounters::from_stats(&sw1.stats());
        let bulk_pkt_local =
            build_ipv6_udp_packet(ip_a, ip_b_local, SRC_PORT, DST_PORT, &[0xA5; BULK_PAYLOAD]);
        let sent_local = sandbox_blast(&mut nic_a, &bulk_pkt_local, p.bulk_secs, p.busy_poll)?;
        wait_switch_mesh_forwarded(&sw1, sw1_before.mesh_forwarded_frames, sent_local)?;
        let (recv_local, span_local_ns) = b_local_responder.finish_bulk()?;
        let sw1_after = RouteCounters::from_stats(&sw1.stats());
        let d_sw_bulk = RouteCounters::delta(sw1_before, sw1_after);
        verify_same_worker_bulk(&d_sw_bulk, sent_local, recv_local)?;
        let sw_bulk = bulk_metrics(sent_local, recv_local, span_local_ns, None);

        all.same_worker_sw1.add_assign(d_sw_rtt);
        all.same_worker_sw1.add_assign(d_sw_bulk);
        all.rtt[0].push(sw_rtt);
        all.bulk[0].push(sw_bulk);

        print_rtt_line(COLS[0], &sw_rtt);
        println!(
            "    route[same-worker rtt]:  sw1({})",
            d_sw_rtt.summary_str()
        );
        print_bulk_line(COLS[0], &sw_bulk);
        println!(
            "    route[same-worker bulk]: sw1({})",
            d_sw_bulk.summary_str()
        );

        // =====================================================================
        // Column 2: cross-worker (A -> Switch 1 -> RVTN HMAC UDP -> Switch 2 -> B_remote)
        // =====================================================================
        let (b_echo_before, sw2_before) = fetch_remote_stats(&mut ctl)?;
        let sw1_before = RouteCounters::from_stats(&sw1.stats());
        let cw_rtt = sandbox_rtt(&mut nic_a, ip_a, ip_b_remote, p)?;
        if cw_rtt.timeouts > 0 {
            quiet_drain_nic(&mut nic_a);
        }
        let sw1_after = RouteCounters::from_stats(&sw1.stats());
        let (b_echo_after, sw2_after) = fetch_remote_stats(&mut ctl)?;
        let d_cw1_rtt = RouteCounters::delta(sw1_before, sw1_after);
        let d_cw2_rtt = RouteCounters::delta(sw2_before, sw2_after);
        let b_echo_delta = b_echo_after.saturating_sub(b_echo_before);
        verify_cross_worker_rtt(
            &d_cw1_rtt,
            &d_cw2_rtt,
            cw_rtt.sent,
            cw_rtt.received,
            b_echo_delta,
            cw_rtt.timeouts,
        )?;

        ctl.call("MESH_BULK_START", "OK", 0)?;
        let sw1_before = RouteCounters::from_stats(&sw1.stats());
        let bulk_pkt_remote =
            build_ipv6_udp_packet(ip_a, ip_b_remote, SRC_PORT, DST_PORT, &[0xA5; BULK_PAYLOAD]);
        let sent_remote = sandbox_blast(&mut nic_a, &bulk_pkt_remote, p.bulk_secs, p.busy_poll)?;
        wait_switch_mesh_forwarded(&sw1, sw1_before.mesh_forwarded_frames, sent_remote)?;
        wait_switch_tunnel_handed(&sw1, &sw1_before, sent_remote)?;
        let sw1_after = RouteCounters::from_stats(&sw1.stats());
        let d_cw1_bulk = RouteCounters::delta(sw1_before, sw1_after);

        let reply = ctl.call_within(
            "MESH_BULK_STOP",
            "MESH_BULK_DONE",
            4 + ROUTE_COUNTER_FIELDS,
            Duration::from_secs(p.bulk_secs) + PHASE_DEADLINE,
        )?;
        let recv_remote = reply[0];
        let span_remote_ns = reply[1];
        let kdrops_remote = (reply[2] == 1).then_some(reply[3]);
        let d_cw2_bulk = RouteCounters::from_fields(&reply[4..])?;
        verify_cross_worker_bulk(&d_cw1_bulk, &d_cw2_bulk, sent_remote, recv_remote)?;
        let cw_bulk = bulk_metrics(sent_remote, recv_remote, span_remote_ns, kdrops_remote);

        all.cross_worker_sw1.add_assign(d_cw1_rtt);
        all.cross_worker_sw1.add_assign(d_cw1_bulk);
        all.cross_worker_sw2.add_assign(d_cw2_rtt);
        all.cross_worker_sw2.add_assign(d_cw2_bulk);
        all.rtt[1].push(cw_rtt);
        all.bulk[1].push(cw_bulk);

        print_rtt_line(COLS[1], &cw_rtt);
        println!(
            "    route[cross-worker rtt]:  sw1({}) | sw2({})",
            d_cw1_rtt.summary_str(),
            d_cw2_rtt.summary_str()
        );
        print_bulk_line(COLS[1], &cw_bulk);
        println!(
            "    route[cross-worker bulk]: sw1({}) | sw2({}, gro_deliv={})",
            d_cw1_bulk.summary_str(),
            d_cw2_bulk.summary_str(),
            d_cw2_bulk.gro_frames_delivered
        );

        // =====================================================================
        // Column 3: native (plain UDP between the same two endpoints)
        // =====================================================================
        let nat_rtt = native_udp_rtt(&native_rtt_sock, native_echo_addr, p)?;
        if nat_rtt.timeouts > 0 {
            thread::sleep(QUIET_WINDOW);
            let _ = native_rtt_sock.set_nonblocking(true);
            let mut scratch = [0u8; 2048];
            while native_rtt_sock.recv(&mut scratch).is_ok() {}
        }
        let sink_port = ctl.call("NATIVE_BULK_START", "NATIVE_BULK_READY", 1)?[0] as u16;
        let sent_native = native_udp_blast(
            &native_bulk_tx,
            SocketAddr::new(host_b_ip, sink_port),
            p.bulk_secs,
        )?;
        let nat_reply = ctl.call_within(
            "NATIVE_BULK_STOP",
            "NATIVE_BULK_DONE",
            4,
            Duration::from_secs(p.bulk_secs) + PHASE_DEADLINE,
        )?;
        let recv_native = nat_reply[0];
        let span_native_ns = nat_reply[1];
        let kdrops_native = (nat_reply[2] == 1).then_some(nat_reply[3]);
        if recv_native == 0 {
            return Err(format!(
                "native bulk: received 0 packets ({sent_native} sent)"
            ));
        }
        let nat_bulk = bulk_metrics(sent_native, recv_native, span_native_ns, kdrops_native);

        all.rtt[2].push(nat_rtt);
        all.bulk[2].push(nat_bulk);

        print_rtt_line(COLS[2], &nat_rtt);
        print_bulk_line(COLS[2], &nat_bulk);
        println!("    route[native]: plain UDP socket (no switch, no tunnel)");
    }

    ctl.call("BYE", "BYE", 0)?;

    print_summary(p, &all);
    Ok(())
}

fn fetch_remote_stats(ctl: &mut Ctl) -> Res<(u64, RouteCounters)> {
    let f = ctl.call("STATS", "STATS", 1 + ROUTE_COUNTER_FIELDS)?;
    let echoed = f[0];
    let counters = RouteCounters::from_fields(&f[1..])?;
    Ok((echoed, counters))
}

fn wait_switch_mesh_forwarded(sw: &Switch, before: u64, expected: u64) -> Res<()> {
    let end = Instant::now() + DRAIN_DEADLINE;
    while Instant::now() < end {
        if sw.stats().mesh_forwarded_frames.saturating_sub(before) >= expected {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(1));
    }
    let got = sw.stats().mesh_forwarded_frames.saturating_sub(before);
    Err(format!(
        "switch 1 drain timeout: mesh_forwarded_frames grew by {got}, expected {expected}"
    ))
}

// A forwarded frame is counted before its datagram leaves the batch; wait for every one to be
// counted as sent or failed.
fn wait_switch_tunnel_handed(sw: &Switch, before: &RouteCounters, expected: u64) -> Res<()> {
    let handed = || {
        let s = sw.stats();
        (s.tunnel_tx_datagrams + s.tunnel_tx_failed_datagrams)
            .saturating_sub(before.tunnel_tx_datagrams + before.tunnel_tx_failed_datagrams)
    };
    let end = Instant::now() + DRAIN_DEADLINE;
    while Instant::now() < end {
        if handed() >= expected {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(1));
    }
    Err(format!(
        "switch 1 drain timeout: tun_tx + tx_failed grew by {}, expected {expected}",
        handed()
    ))
}

fn quiet_drain_nic(nic: &mut WardenShmNicHandle) {
    thread::sleep(QUIET_WINDOW);
    let mut scratch = Vec::new();
    while nic.try_recv_into(&mut scratch).is_ok() {}
}

// ---------------------------------------------------------------------------
// Route-counter verification (fails before printing if counters disagree)
// ---------------------------------------------------------------------------

fn verify_same_worker_rtt(
    d1: &RouteCounters,
    a_sent: u64,
    b_echoed: u64,
    timeouts: u64,
) -> Res<()> {
    d1.check_zero_drops("same-worker rtt sw1")?;
    if d1.tunnel_tx_datagrams != 0
        || d1.tunnel_tx_failed_datagrams != 0
        || d1.tunnel_rx_datagrams != 0
    {
        return Err(format!(
            "same-worker rtt used tunnel: tun_tx={} tx_failed={} tun_rx={}",
            d1.tunnel_tx_datagrams, d1.tunnel_tx_failed_datagrams, d1.tunnel_rx_datagrams
        ));
    }
    let expected = a_sent + b_echoed;
    if d1.mesh_forwarded_frames != expected || d1.local_forwarded_frames != expected {
        return Err(format!(
            "same-worker rtt counter mismatch: expected {expected} mesh+local frames (sent={a_sent}, echoed={b_echoed}, timeouts={timeouts}), got mesh={} local={}",
            d1.mesh_forwarded_frames, d1.local_forwarded_frames
        ));
    }
    Ok(())
}

fn verify_same_worker_bulk(d1: &RouteCounters, sent: u64, received: u64) -> Res<()> {
    d1.check_zero_drops("same-worker bulk sw1")?;
    if d1.tunnel_tx_datagrams != 0
        || d1.tunnel_tx_failed_datagrams != 0
        || d1.tunnel_rx_datagrams != 0
    {
        return Err(format!(
            "same-worker bulk used tunnel: tun_tx={} tx_failed={} tun_rx={}",
            d1.tunnel_tx_datagrams, d1.tunnel_tx_failed_datagrams, d1.tunnel_rx_datagrams
        ));
    }
    if d1.mesh_forwarded_frames != sent || d1.local_forwarded_frames != sent {
        return Err(format!(
            "same-worker bulk counter mismatch: expected {sent} mesh+local frames, got mesh={} local={}",
            d1.mesh_forwarded_frames, d1.local_forwarded_frames
        ));
    }
    if received == 0 || received > sent {
        return Err(format!(
            "same-worker bulk received={received} out of range (sent={sent})"
        ));
    }
    Ok(())
}

fn verify_cross_worker_rtt(
    d1: &RouteCounters,
    d2: &RouteCounters,
    a_sent: u64,
    a_recv: u64,
    b_echoed: u64,
    timeouts: u64,
) -> Res<()> {
    d1.check_zero_drops("cross-worker rtt sw1")?;
    d2.check_zero_drops("cross-worker rtt sw2")?;
    if d1.local_forwarded_frames != 0 || d2.local_forwarded_frames != 0 {
        return Err(format!(
            "cross-worker rtt forwarded locally: sw1_local={} sw2_local={}",
            d1.local_forwarded_frames, d2.local_forwarded_frames
        ));
    }
    if d1.mesh_forwarded_frames != a_sent
        || d1.tunnel_tx_datagrams != a_sent
        || d1.tunnel_tx_failed_datagrams != 0
    {
        return Err(format!(
            "cross-worker rtt sw1 tx mismatch: expected mesh=tun_tx={a_sent} tx_failed=0, got mesh={} tun_tx={} tx_failed={}",
            d1.mesh_forwarded_frames, d1.tunnel_tx_datagrams, d1.tunnel_tx_failed_datagrams
        ));
    }
    if d2.tunnel_rx_datagrams != b_echoed
        || d2.mesh_forwarded_frames != b_echoed
        || d2.tunnel_tx_datagrams != b_echoed
        || d2.tunnel_tx_failed_datagrams != 0
    {
        return Err(format!(
            "cross-worker rtt sw2 mismatch: expected tun_rx=mesh=tun_tx={b_echoed} tx_failed=0, got tun_rx={} mesh={} tun_tx={} tx_failed={}",
            d2.tunnel_rx_datagrams,
            d2.mesh_forwarded_frames,
            d2.tunnel_tx_datagrams,
            d2.tunnel_tx_failed_datagrams
        ));
    }
    if d1.tunnel_rx_datagrams < a_recv || d1.tunnel_rx_datagrams > d2.tunnel_tx_datagrams {
        return Err(format!(
            "cross-worker rtt sw1 rx mismatch: tun_rx={} (a_recv={a_recv}, sw2_tun_tx={})",
            d1.tunnel_rx_datagrams, d2.tunnel_tx_datagrams
        ));
    }
    if timeouts == 0 && (b_echoed != a_sent || d1.tunnel_rx_datagrams != a_sent) {
        return Err(format!(
            "cross-worker rtt zero-timeout mismatch: a_sent={a_sent} b_echoed={b_echoed} sw1_tun_rx={}",
            d1.tunnel_rx_datagrams
        ));
    }
    Ok(())
}

fn verify_cross_worker_bulk(
    d1: &RouteCounters,
    d2: &RouteCounters,
    sent: u64,
    received: u64,
) -> Res<()> {
    d1.check_zero_drops("cross-worker bulk sw1")?;
    d2.check_zero_drops("cross-worker bulk sw2")?;
    if d1.local_forwarded_frames != 0 || d2.local_forwarded_frames != 0 {
        return Err(format!(
            "cross-worker bulk forwarded locally: sw1_local={} sw2_local={}",
            d1.local_forwarded_frames, d2.local_forwarded_frames
        ));
    }
    if d1.mesh_forwarded_frames != sent {
        return Err(format!(
            "cross-worker bulk sw1 mesh_forwarded_frames={}, expected {sent}",
            d1.mesh_forwarded_frames
        ));
    }
    if d1.tunnel_tx_datagrams + d1.tunnel_tx_failed_datagrams != sent {
        return Err(format!(
            "cross-worker bulk sw1 tun_tx={} + tx_failed={} != sent={sent}",
            d1.tunnel_tx_datagrams, d1.tunnel_tx_failed_datagrams
        ));
    }
    if d1.tunnel_tx_datagrams == 0 {
        return Err(format!(
            "cross-worker bulk sw1 sent nothing on the tunnel (tx_failed={})",
            d1.tunnel_tx_failed_datagrams
        ));
    }
    if d1.tunnel_rx_datagrams != 0
        || d2.tunnel_tx_datagrams != 0
        || d2.tunnel_tx_failed_datagrams != 0
        || d2.mesh_forwarded_frames != 0
    {
        return Err(format!(
            "cross-worker bulk unexpected reverse traffic: sw1_tun_rx={} sw2_tun_tx={} sw2_tx_failed={} sw2_mesh={}",
            d1.tunnel_rx_datagrams,
            d2.tunnel_tx_datagrams,
            d2.tunnel_tx_failed_datagrams,
            d2.mesh_forwarded_frames
        ));
    }
    if received == 0 || received > sent {
        return Err(format!(
            "cross-worker bulk received={received} out of range (sent={sent})"
        ));
    }
    if d2.tunnel_rx_datagrams < received || d2.tunnel_rx_datagrams > d1.tunnel_tx_datagrams {
        return Err(format!(
            "cross-worker bulk sw2 tunnel_rx_datagrams={} inconsistent with received={received}, sw1_tun_tx={}",
            d2.tunnel_rx_datagrams, d1.tunnel_tx_datagrams
        ));
    }
    if d2.gro_frames_delivered < received {
        return Err(format!(
            "cross-worker bulk sw2 gro_frames_delivered={} < received={received}",
            d2.gro_frames_delivered
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Workloads: RTT and one-way bulk UDP
// ---------------------------------------------------------------------------

fn run_rtt_probes<S>(
    label: &str,
    p: &Params,
    mut prepare: impl FnMut(u64) -> Res<S>,
    mut attempt_once: impl FnMut(&mut S, u64) -> Res<bool>,
) -> Res<RttMetrics> {
    let total = p.rtt_warmup + p.rtt_iters;
    let mut samples = Vec::with_capacity(p.rtt_iters);
    let (mut sent, mut received, mut timeouts) = (0u64, 0u64, 0u64);
    let phase_end = Instant::now() + PHASE_DEADLINE;
    let deadline_err = |n: usize, t: u64| {
        Err(format!(
            "{label}: phase deadline after {n} samples, {t} timeouts"
        ))
    };

    for i in 0..total as u64 {
        if Instant::now() > phase_end {
            return deadline_err(samples.len(), timeouts);
        }
        let mut state = prepare(i)?;
        let t0 = Instant::now();
        let mut got = false;
        for attempt in 0..RTT_MAX_ATTEMPTS {
            if attempt > 0 && Instant::now() > phase_end {
                return deadline_err(samples.len(), timeouts);
            }
            sent += 1;
            if attempt_once(&mut state, attempt)? {
                received += 1;
                got = true;
                break;
            }
            timeouts += 1;
        }
        if !got && Instant::now() > phase_end {
            return deadline_err(samples.len(), timeouts);
        }
        if i >= p.rtt_warmup as u64 {
            samples.push(t0.elapsed().as_nanos() as u64);
        }
    }

    rtt_metrics(samples, sent, received, timeouts)
}

fn sandbox_rtt(
    nic: &mut WardenShmNicHandle,
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    p: &Params,
) -> Res<RttMetrics> {
    let mut recv_buf = Vec::with_capacity(2048);
    run_rtt_probes(
        "sandbox rtt",
        p,
        |i| {
            let mut payload = [0x5Au8; RTT_PAYLOAD];
            payload[..8].copy_from_slice(&i.to_le_bytes());
            payload[8..16].copy_from_slice(&0u64.to_le_bytes());
            let pkt = build_ipv6_udp_packet(src_ip, dst_ip, SRC_PORT, DST_PORT, &payload);
            Ok((payload, pkt))
        },
        |(payload, pkt), attempt| {
            if attempt > 0 {
                payload[8..16].copy_from_slice(&attempt.to_le_bytes());
                *pkt = build_ipv6_udp_packet(src_ip, dst_ip, SRC_PORT, DST_PORT, payload);
            }
            let meta = NicFrameMeta::new(0, 0, pkt.len() as u32);
            if p.busy_poll {
                while let Err(e) = nic.tx_send_meta(meta, pkt) {
                    if !e.is_would_block() {
                        return Err(format!("sandbox rtt tx: {e}"));
                    }
                    std::hint::spin_loop();
                }
            } else {
                nic.send_meta_blocking(meta, pkt, Some(RTT_TIMEOUT))
                    .ctx("sandbox rtt tx")?;
            }
            let try_end = Instant::now() + RTT_TIMEOUT;
            loop {
                let r = if p.busy_poll {
                    nic.try_recv_into(&mut recv_buf)
                } else {
                    let rem = try_end.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(false);
                    }
                    nic.recv_blocking_into(&mut recv_buf, Some(rem))
                };
                match r {
                    Ok(_)
                        if recv_buf.len() == INNER_RTT_LEN
                            && recv_buf[INNER_IPV6_UDP_HDR..INNER_IPV6_UDP_HDR + 16]
                                == payload[..16] =>
                    {
                        return Ok(true);
                    }
                    Ok(_) if Instant::now() >= try_end => return Ok(false),
                    Ok(_) => {}
                    Err(e) if p.busy_poll && e.is_would_block() => {
                        if Instant::now() >= try_end {
                            return Ok(false);
                        }
                        std::hint::spin_loop();
                    }
                    Err(e) if !p.busy_poll && (e.is_would_block() || e.is_timed_out()) => {
                        return Ok(false);
                    }
                    Err(e) => return Err(format!("sandbox rtt rx: {e}")),
                }
            }
        },
    )
}

fn sandbox_blast(nic: &mut WardenShmNicHandle, pkt: &[u8], secs: u64, busy_poll: bool) -> Res<u64> {
    let meta = NicFrameMeta::new(0, 0, pkt.len() as u32);
    let end = Instant::now() + Duration::from_secs(secs);
    let mut sent = 0u64;
    loop {
        for _ in 0..64 {
            if busy_poll {
                match nic.tx_send_meta(meta, pkt) {
                    Ok(()) => sent += 1,
                    Err(e) if e.is_would_block() => std::hint::spin_loop(),
                    Err(e) => return Err(format!("sandbox blast tx: {e}")),
                }
            } else {
                match nic.send_meta_blocking(meta, pkt, Some(POLL_STEP)) {
                    Ok(()) => sent += 1,
                    Err(e) if e.is_would_block() || e.is_timed_out() => break,
                    Err(e) => return Err(format!("sandbox blast tx: {e}")),
                }
            }
        }
        if Instant::now() >= end {
            return Ok(sent);
        }
    }
}

fn native_udp_rtt(sock: &UdpSocket, dst: SocketAddr, p: &Params) -> Res<RttMetrics> {
    set_udp_recv_mode(sock, p.busy_poll, RTT_TIMEOUT, "native rtt mode")?;
    let mut recv_buf = [0u8; 2048];
    let timeout_dirty = std::cell::Cell::new(false);
    let restore_timeout = || -> Res<()> {
        if timeout_dirty.replace(false) {
            sock.set_read_timeout(Some(RTT_TIMEOUT))
                .ctx("native rtt restore timeout")?;
        }
        Ok(())
    };
    run_rtt_probes(
        "native rtt",
        p,
        |i| {
            restore_timeout()?;
            let mut pkt = [0x5Au8; RTT_PAYLOAD];
            pkt[..8].copy_from_slice(&i.to_le_bytes());
            pkt[8..16].copy_from_slice(&0u64.to_le_bytes());
            Ok(pkt)
        },
        |pkt, attempt| {
            if attempt > 0 {
                restore_timeout()?;
                pkt[8..16].copy_from_slice(&attempt.to_le_bytes());
            }
            sock.send_to(pkt, dst).ctx("native rtt send")?;
            let try_end = Instant::now() + RTT_TIMEOUT;
            loop {
                match sock.recv(&mut recv_buf) {
                    Ok(n) if n == RTT_PAYLOAD && recv_buf[..16] == pkt[..16] => return Ok(true),
                    Err(e) if p.busy_poll && e.kind() == ErrorKind::WouldBlock => {
                        if Instant::now() >= try_end {
                            return Ok(false);
                        }
                        std::hint::spin_loop();
                        continue;
                    }
                    Err(e)
                        if !p.busy_poll
                            && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                    {
                        return Ok(false);
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(format!("native rtt rx: {e}")),
                }
                let rem = try_end.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Ok(false);
                }
                if !p.busy_poll {
                    sock.set_read_timeout(Some(rem.max(Duration::from_micros(1))))
                        .ctx("native rtt remaining timeout")?;
                    timeout_dirty.set(true);
                }
            }
        },
    )
}

fn native_udp_blast(sock: &UdpSocket, dst: SocketAddr, secs: u64) -> Res<u64> {
    let payload = [0xA5u8; BULK_PAYLOAD];
    let end = Instant::now() + Duration::from_secs(secs);
    let mut sent = 0u64;
    loop {
        for _ in 0..64 {
            if sock.send_to(&payload, dst).is_ok() {
                sent += 1;
            }
        }
        if Instant::now() >= end {
            return Ok(sent);
        }
    }
}

// ---------------------------------------------------------------------------
// Statistics & formatting
// ---------------------------------------------------------------------------

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx] as f64 / 1_000.0
}

fn rtt_metrics(mut samples: Vec<u64>, sent: u64, received: u64, timeouts: u64) -> Res<RttMetrics> {
    if samples.is_empty() {
        return Err("no RTT samples collected".to_owned());
    }
    if received == 0 {
        return Err(format!(
            "no RTT replies received ({sent} sent, {timeouts} timeouts)"
        ));
    }
    samples.sort_unstable();
    Ok(RttMetrics {
        p50_us: percentile_us(&samples, 0.50),
        p90_us: percentile_us(&samples, 0.90),
        p99_us: percentile_us(&samples, 0.99),
        p999_us: percentile_us(&samples, 0.999),
        max_us: *samples.last().unwrap() as f64 / 1_000.0,
        sent,
        received,
        timeouts,
    })
}

fn bulk_metrics(sent: u64, received: u64, span_ns: u64, kernel_drops: Option<u64>) -> BulkMetrics {
    let span_secs = span_ns as f64 / 1e9;
    let (pps, mbps) = if span_secs > 0.0 {
        let pps = received as f64 / span_secs;
        let mbps = (received as f64 * BULK_PAYLOAD as f64 * 8.0) / span_secs / 1e6;
        (pps, mbps)
    } else {
        (0.0, 0.0)
    };
    let loss_pct = if sent > 0 {
        100.0 * sent.saturating_sub(received) as f64 / sent as f64
    } else {
        0.0
    };
    BulkMetrics {
        sent,
        received,
        pps,
        mbps,
        loss_pct,
        kernel_drops,
    }
}

fn print_rtt_line(col: &str, r: &RttMetrics) {
    println!(
        "  rtt  {RTT_PAYLOAD} B  {col:<12}  p50={:8.2} us  p90={:8.2} us  p99={:8.2} us  p99.9={:8.2} us  max={:8.2} us  timeouts={}",
        r.p50_us, r.p90_us, r.p99_us, r.p999_us, r.max_us, r.timeouts
    );
}

fn print_bulk_line(col: &str, b: &BulkMetrics) {
    let kd = match b.kernel_drops {
        Some(d) => format!("  k_rcvbuf_drops={d}"),
        None => String::new(),
    };
    println!(
        "  bulk {BULK_PAYLOAD} B  {col:<12}  recv={:10.0} pps  {:9.2} Mbit/s  sent={}  received={}  loss={:.2}%{kd}",
        b.pps, b.mbps, b.sent, b.received, b.loss_pct
    );
}

fn spread(v: &[f64], prec: usize) -> String {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    if s.is_empty() {
        return "-".to_owned();
    }
    let mid = s.len() / 2;
    let med = if s.len() % 2 == 1 {
        s[mid]
    } else {
        0.5 * (s[mid - 1] + s[mid])
    };
    format!("{med:.prec$} [{:.prec$}-{:.prec$}]", s[0], s[s.len() - 1])
}

fn print_summary(p: &Params, all: &Collected) {
    println!(
        "\n=== summary over {} rounds: median [min-max] ===",
        p.rounds
    );
    println!("| Metric | same-worker | cross-worker | native |");
    println!("|---|---:|---:|---:|");

    fn print_row<T>(label: &str, prec: usize, cols: &[Vec<T>; 3], f: fn(&T) -> f64) {
        let c: [String; 3] = std::array::from_fn(|i| {
            let v: Vec<f64> = cols[i].iter().map(f).collect();
            spread(&v, prec)
        });
        println!("| {label} | {} | {} | {} |", c[0], c[1], c[2]);
    }
    print_row("RTT p50 (us)", 2, &all.rtt, |r| r.p50_us);
    print_row("RTT p90 (us)", 2, &all.rtt, |r| r.p90_us);
    print_row("RTT p99 (us)", 2, &all.rtt, |r| r.p99_us);
    print_row("RTT p99.9 (us)", 2, &all.rtt, |r| r.p999_us);
    print_row("RTT max (us)", 2, &all.rtt, |r| r.max_us);
    print_row("Bulk recv (pps)", 0, &all.bulk, |b| b.pps);
    print_row("Bulk recv (Mbit/s)", 2, &all.bulk, |b| b.mbps);
    print_row("Bulk loss (%)", 2, &all.bulk, |b| b.loss_pct);

    let to: [u64; 3] = std::array::from_fn(|c| all.rtt[c].iter().map(|r| r.timeouts).sum());
    println!(
        "RTT cumulative timeouts across {} rounds: {}={}, {}={}, {}={}",
        p.rounds, COLS[0], to[0], COLS[1], to[1], COLS[2], to[2]
    );

    println!(
        "\n=== cumulative route counters verified across {} rounds ===",
        p.rounds
    );
    println!("  same-worker:  sw1({})", all.same_worker_sw1.summary_str());
    println!(
        "  cross-worker: sw1({}) | sw2({})",
        all.cross_worker_sw1.summary_str(),
        all.cross_worker_sw2.summary_str()
    );
    println!("  native:       plain UDP socket (no switch, no tunnel)");
}
