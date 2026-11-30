#![forbid(unsafe_code)]

//! Internet egress, three columns from one run: TCP connection set-up time and bulk goodput in
//! both directions from a client to a host-kernel TCP server on this machine.
//!
//! - native Linux, loopback: this binary's client against the server on `127.0.0.1`.
//! - native Linux, veth: the same client in a peer network namespace, to the server on
//!   `10.200.0.1` over a veth pair (mtu 1500), inside `unshare -Urn`.
//! - `runsc --platform=systrap --network=sandbox`: the same client binary inside gVisor in that
//!   peer namespace, reaching the server over the same veth.
//! - rvisor: a guest-side `NetStack` behind its shared-memory NIC, the `Switch` (driven by
//!   `Switch::run`, one epoll set), and the
//!   host-socket uplink, which connects to the server on `127.0.0.1`. The guest is driven
//!   in-process (no warden, no syscall platform) and polls instead of blocking.
//!
//! `-- rvisor-only` runs the last column alone; `uplink-send-buffer=<bytes>` sets the uplink's
//! `HostUplinkConfig::stack_send_buffer` (default 256 KiB). Trials are interleaved. The uplink's CPU time is its gateway thread's, per GB moved.
//!
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench egress_uplink_3col
//! ```

#[path = "../tests/support/mod.rs"]
mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr as StdSocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::AF_INET;
use rvisor_kernel_net::tcp::{SocketAddr, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_worker_switch::{
    EgressPolicy, HostUplinkConfig, HostUplinkStats, IpCidr, MockUpstreamResolver, SwitchStats,
};
use support::{Sandbox, World};

const TRIALS: usize = 5;
const CONNECTS: usize = 200;
const BULK: usize = 64 << 20;
const CHUNK: usize = 256 << 10;
const DIALLED: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);
const STEP_TIMEOUT: Duration = Duration::from_secs(120);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("server") => {
            let listener = TcpListener::bind((args[1].parse::<IpAddr>().unwrap(), 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            std::fs::write(&args[2], port.to_string()).unwrap();
            serve(listener);
        }
        Some("client") => {
            let addr = StdSocketAddr::new(args[1].parse().unwrap(), args[2].parse().unwrap());
            println!("{}", native_client(addr).line());
        }
        _ => run(),
    }
}

// ============================================================================
// The host-kernel server and the native client
// ============================================================================

/// Per connection: end of stream at once is a set-up probe; `u` + length is an upload answered
/// with one byte; `d` + length is a download ended by the server's FIN.
fn serve(listener: TcpListener) {
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let _ = thread::Builder::new()
            .name("bench-server".to_owned())
            .spawn(move || {
                let mut op = [0u8; 9];
                if conn.read_exact(&mut op).is_err() {
                    return;
                }
                let len = u64::from_le_bytes(op[1..].try_into().unwrap()) as usize;
                let mut buf = vec![0u8; CHUNK];
                match op[0] {
                    b'u' => {
                        let mut got = 0;
                        while got < len {
                            match conn.read(&mut buf) {
                                Ok(0) | Err(_) => return,
                                Ok(n) => got += n,
                            }
                        }
                        let _ = conn.write_all(b"k");
                    }
                    b'd' => {
                        let mut sent = 0;
                        while sent < len {
                            let n = (len - sent).min(CHUNK);
                            if conn.write_all(&buf[..n]).is_err() {
                                return;
                            }
                            sent += n;
                        }
                        let _ = conn.shutdown(Shutdown::Write);
                        let _ = conn.read(&mut buf);
                    }
                    _ => {}
                }
            });
    }
}

fn op(kind: u8, len: usize) -> [u8; 9] {
    let mut op = [kind; 9];
    op[1..].copy_from_slice(&(len as u64).to_le_bytes());
    op
}

#[derive(Clone, Debug, Default)]
struct Sample {
    connect_p50_us: f64,
    connect_p90_us: f64,
    up_mbps: f64,
    down_mbps: f64,
    /// Gateway-thread CPU per GB moved, rvisor only.
    up_cpu_ms_per_gb: Option<f64>,
    down_cpu_ms_per_gb: Option<f64>,
    /// Gateway-thread CPU over wall time of the transfer, rvisor only.
    up_busy_pct: Option<f64>,
    down_busy_pct: Option<f64>,
}

type Row = (&'static str, fn(&Sample) -> Option<f64>);

impl Sample {
    fn new(mut connect_us: Vec<f64>, up: Duration, down: Duration) -> Self {
        connect_us.sort_by(f64::total_cmp);
        let pct = |p: usize| connect_us[(connect_us.len() * p / 100).min(connect_us.len() - 1)];
        let mbps = |d: Duration| BULK as f64 * 8.0 / d.as_secs_f64() / 1e6;
        Self {
            connect_p50_us: pct(50),
            connect_p90_us: pct(90),
            up_mbps: mbps(up),
            down_mbps: mbps(down),
            ..Self::default()
        }
    }

    fn line(&self) -> String {
        format!(
            "RESULT {:.1} {:.1} {:.1} {:.1}",
            self.connect_p50_us, self.connect_p90_us, self.up_mbps, self.down_mbps
        )
    }

    fn parse(out: &str) -> Option<Self> {
        let line = out.lines().find_map(|l| l.strip_prefix("RESULT "))?;
        let v: Vec<f64> = line
            .split_whitespace()
            .filter_map(|x| x.parse().ok())
            .collect();
        (v.len() == 4).then(|| Self {
            connect_p50_us: v[0],
            connect_p90_us: v[1],
            up_mbps: v[2],
            down_mbps: v[3],
            ..Self::default()
        })
    }
}

fn native_client(addr: StdSocketAddr) -> Sample {
    let mut connect_us = Vec::with_capacity(CONNECTS);
    for _ in 0..CONNECTS {
        let t = Instant::now();
        let conn = TcpStream::connect(addr).unwrap();
        connect_us.push(t.elapsed().as_secs_f64() * 1e6);
        drop(conn);
    }
    let data = vec![0x5au8; CHUNK];
    let mut conn = TcpStream::connect(addr).unwrap();
    let t = Instant::now();
    conn.write_all(&op(b'u', BULK)).unwrap();
    for _ in 0..BULK / CHUNK {
        conn.write_all(&data).unwrap();
    }
    let mut ack = [0u8; 1];
    conn.read_exact(&mut ack).unwrap();
    let up = t.elapsed();

    let mut conn = TcpStream::connect(addr).unwrap();
    let mut buf = vec![0u8; CHUNK];
    let t = Instant::now();
    conn.write_all(&op(b'd', BULK)).unwrap();
    let mut got = 0;
    loop {
        match conn.read(&mut buf).unwrap() {
            0 => break,
            n => got += n,
        }
    }
    let down = t.elapsed();
    assert_eq!(got, BULK);
    Sample::new(connect_us, up, down)
}

// ============================================================================
// The rvisor client: a guest stack behind the switch and the uplink
// ============================================================================

fn guest_connect(sb: &Sandbox, remote: SocketAddr) -> TcpSocketId {
    let sock = sb.stack.tcp_socket(AF_INET).unwrap();
    let _ = sb.stack.tcp_connect(sock, remote, sb.now_us());
    sb.pump.wake_tx();
    let deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        match sb.stack.tcp_state(sock) {
            Some(TcpState::Established) => return sock,
            Some(TcpState::Closed) | None => panic!("guest connect failed"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "guest connect timed out");
        thread::yield_now();
    }
}

fn guest_send_all(sb: &Sandbox, sock: TcpSocketId, data: &[u8]) {
    let mut sent = 0;
    let deadline = Instant::now() + STEP_TIMEOUT;
    while sent < data.len() {
        let n = sb.send_some(sock, &data[sent..]);
        if n == 0 {
            assert!(Instant::now() < deadline, "guest send timed out");
            thread::yield_now();
        }
        sent += n;
    }
}

/// The guest connection's `TCP_INFO` (Linux layout): its RTT estimates, window and losses.
fn guest_tcp_info(sb: &Sandbox, sock: TcpSocketId) -> String {
    let mut b = [0u8; 104];
    if sb
        .stack
        .tcp_getsockopt(sock, 6, 11, &mut b, sb.now_us())
        .is_err()
    {
        return "TCP_INFO unavailable".to_owned();
    }
    let w = |off: usize| u32::from_le_bytes(b[off..off + 4].try_into().unwrap());
    format!(
        "TCP_INFO: srtt {} us, rttvar {} us, cwnd {} segs, unacked {}, rcv_rtt {} us, rcv_space {} B, retrans total {}, rto {} us",
        w(68),
        w(72),
        w(80),
        w(24),
        w(92),
        w(96),
        w(100),
        w(8)
    )
}

static GUEST_READS: AtomicU64 = AtomicU64::new(0);
static GUEST_EMPTY_READS: AtomicU64 = AtomicU64::new(0);

/// Bytes read until `want` or end of stream.
fn guest_recv(sb: &Sandbox, sock: TcpSocketId, buf: &mut [u8], want: usize) -> usize {
    let mut got = 0;
    let deadline = Instant::now() + STEP_TIMEOUT;
    while got < want {
        match sb.recv_some(sock, buf) {
            Some(0) => break,
            Some(n) => {
                got += n;
                GUEST_READS.fetch_add(1, Relaxed);
            }
            None => {
                GUEST_EMPTY_READS.fetch_add(1, Relaxed);
                assert!(Instant::now() < deadline, "guest recv timed out");
                thread::yield_now();
            }
        }
    }
    got
}

fn rvisor_client(world: &World, sb: &Sandbox, port: u16) -> Sample {
    let remote = SocketAddr::new(IpAddrBytes::from_v4(DIALLED), port);
    let mut connect_us = Vec::with_capacity(CONNECTS);
    for _ in 0..CONNECTS {
        let t = Instant::now();
        let sock = guest_connect(sb, remote);
        connect_us.push(t.elapsed().as_secs_f64() * 1e6);
        sb.close(sock);
    }

    let data = vec![0x5au8; CHUNK];
    let mut buf = vec![0u8; CHUNK];
    let sock = guest_connect(sb, remote);
    let p0 = Probe::take(world, sb);
    let cpu0 = world.stats().cpu_ns;
    let t = Instant::now();
    guest_send_all(sb, sock, &op(b'u', BULK));
    for _ in 0..BULK / CHUNK {
        guest_send_all(sb, sock, &data);
    }
    assert_eq!(guest_recv(sb, sock, &mut buf, 1), 1);
    let up = t.elapsed();
    let cpu1 = world.stats().cpu_ns;
    Probe::take(world, sb).report("upload", &p0);
    println!("probe upload guest {}", guest_tcp_info(sb, sock));
    sb.close(sock);

    let sock = guest_connect(sb, remote);
    let p2 = Probe::take(world, sb);
    let cpu2 = world.stats().cpu_ns;
    let t = Instant::now();
    guest_send_all(sb, sock, &op(b'd', BULK));
    assert_eq!(guest_recv(sb, sock, &mut buf, usize::MAX), BULK);
    let down = t.elapsed();
    let cpu3 = world.stats().cpu_ns;
    Probe::take(world, sb).report("download", &p2);
    println!("probe download guest {}", guest_tcp_info(sb, sock));
    sb.close(sock);

    let per_gb =
        |a: Option<u64>, b: Option<u64>| Some((b? - a?) as f64 / 1e6 / (BULK as f64 / 1e9));
    let busy = |a: Option<u64>, b: Option<u64>, d: Duration| {
        Some((b? - a?) as f64 * 100.0 / d.as_nanos() as f64)
    };
    Sample {
        up_cpu_ms_per_gb: per_gb(cpu0, cpu1),
        down_cpu_ms_per_gb: per_gb(cpu2, cpu3),
        up_busy_pct: busy(cpu0, cpu1, up),
        down_busy_pct: busy(cpu2, cpu3, down),
        ..Sample::new(connect_us, up, down)
    }
}

/// Where an rvisor transfer's time went: on-CPU and run-queue wait per thread name (Linux
/// `schedstat`), frames each way through the switch, and the sandbox pump's stack calls.
struct Probe {
    at: Instant,
    threads: Vec<(String, u64, u64)>,
    switch: SwitchStats,
    uplink: HostUplinkStats,
    pump: [u64; 7],
    guest_reads: [u64; 2],
}

impl Probe {
    fn take(world: &World, sb: &Sandbox) -> Self {
        let mut threads: Vec<(String, u64, u64)> = Vec::new();
        for task in std::fs::read_dir("/proc/self/task")
            .into_iter()
            .flatten()
            .flatten()
        {
            let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
            let stat = std::fs::read_to_string(task.path().join("schedstat")).unwrap_or_default();
            let v: Vec<u64> = stat
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            let (run, wait) = (
                v.first().copied().unwrap_or(0),
                v.get(1).copied().unwrap_or(0),
            );
            match threads.iter_mut().find(|t| t.0 == comm.trim()) {
                Some(t) => (t.1, t.2) = (t.1 + run, t.2 + wait),
                None => threads.push((comm.trim().to_owned(), run, wait)),
            }
        }
        let c = &sb.driver.counters;
        let get = |a: &AtomicU64| a.load(Relaxed);
        Self {
            at: Instant::now(),
            threads,
            switch: world.switch.stats(),
            uplink: world.stats(),
            guest_reads: [get(&GUEST_READS), get(&GUEST_EMPTY_READS)],
            pump: [
                get(&c.rx_batches),
                get(&c.rx_frames),
                get(&c.rx_bytes),
                get(&c.rx_ns),
                get(&c.tx_drains),
                get(&c.tx_frames),
                get(&c.tx_ns),
            ],
        }
    }

    fn report(&self, what: &str, before: &Self) {
        let wall = (self.at - before.at).as_nanos().max(1) as f64;
        let pct = |ns: u64| ns as f64 * 100.0 / wall;
        let mut line = format!("probe {what}: wall {:.1} ms;", wall / 1e6);
        for (name, run, wait) in &self.threads {
            let (r0, w0) = before
                .threads
                .iter()
                .find(|t| t.0 == *name)
                .map_or((0, 0), |t| (t.1, t.2));
            if run - r0 > 1_000_000 {
                line += &format!(
                    " {name} cpu {:.0}% runq {:.0}%;",
                    pct(run - r0),
                    pct(wait - w0)
                );
            }
        }
        let up = self.switch.egress_uplink_frames - before.switch.egress_uplink_frames;
        let back = self.switch.egress_return_frames - before.switch.egress_return_frames;
        let d: Vec<u64> = self
            .pump
            .iter()
            .zip(before.pump)
            .map(|(a, b)| a - b)
            .collect();
        line += &format!(
            " frames guest->uplink {up}, uplink->guest {back}; pump rx {} batches {} frames {} B avg, stack rx {:.0}%; pump tx {} drains {} frames, stack tx {:.0}%",
            d[0],
            d[1],
            d[2] / d[1].max(1),
            pct(d[3]),
            d[4],
            d[5],
            pct(d[6])
        );
        let (u, b) = (&self.uplink, &before.uplink);
        line += &format!(
            "; uplink relay turns {}, ended on a full send buffer to the guest {}, on a full host socket {}; guest app reads {} (empty polls {}); gateway flow at its last full send buffer: cwnd {} segs, unacked {} segs, srtt {} us, mss {}",
            u.relay_turns - b.relay_turns,
            u.sandbox_send_full - b.sandbox_send_full,
            u.host_write_full - b.host_write_full,
            self.guest_reads[0] - before.guest_reads[0],
            self.guest_reads[1] - before.guest_reads[1],
            u.send_full_cwnd,
            u.send_full_unacked,
            u.send_full_srtt_us,
            u.send_full_mss,
        );
        println!("{line}");
    }
}

// ============================================================================
// The veth pair and runsc, inside an unprivileged user and network namespace
// ============================================================================

const VETH_SCRIPT: &str = r#"
set -euo pipefail
DIR="$1"; BIN="$2"
CHILD=""; SERVER=""
cleanup() {
  [ -n "$SERVER" ] && kill "$SERVER" 2>/dev/null || true
  [ -n "$CHILD" ] && kill "$CHILD" 2>/dev/null || true
  wait 2>/dev/null || true
}
trap cleanup EXIT INT TERM HUP
ip link set lo up
ip link add veth0 type veth peer name veth1
ip link set veth0 mtu 1500
ip link set veth1 mtu 1500
ip addr add 10.200.0.1/24 dev veth0
ip link set veth0 up
"$BIN" server 10.200.0.1 "$DIR/server.port" </dev/null &
SERVER=$!
for _ in $(seq 1 250); do [ -s "$DIR/server.port" ] && break; sleep 0.02; done
PORT=$(cat "$DIR/server.port")
SELF=$(readlink /proc/self/ns/net)
unshare -n sleep 3600 </dev/null &
CHILD=$!
for _ in $(seq 1 250); do
  NS=$(readlink "/proc/$CHILD/ns/net" 2>/dev/null || true)
  [ -n "$NS" ] && [ "$NS" != "$SELF" ] && break
  sleep 0.02
done
ip link set veth1 netns "$CHILD"
nsenter -t "$CHILD" -n ip link set lo up
nsenter -t "$CHILD" -n ip addr add 10.200.0.2/24 dev veth1
nsenter -t "$CHILD" -n ip link set veth1 up
ensure_veth1() {
  nsenter -t "$CHILD" -n ip link set veth1 mtu 1500 up
  nsenter -t "$CHILD" -n ip addr replace 10.200.0.2/24 dev veth1
}
echo "READY $PORT"
while read -r cmd a1 a2 a3; do
  rc=0
  # runsc --network=sandbox takes the interface's address with it.
  ensure_veth1
  case "$cmd" in
    NATIVE) timeout 300 nsenter -t "$CHILD" -n "$BIN" client 10.200.0.1 "$PORT" </dev/null >"$a1" 2>&1 || rc=$? ;;
    RUNSC) timeout 300 nsenter -t "$CHILD" -n runsc --root="$a3" --platform=systrap --ignore-cgroups --network=sandbox run --bundle="$a2" "rvisor-uplink-3col-$$-$RANDOM" </dev/null >"$a1" 2>&1 || rc=$? ;;
    *) break ;;
  esac
  echo "DONE $rc"
done
"#;

struct Veth {
    dir: PathBuf,
    bin: PathBuf,
    port: u16,
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Veth {
    fn spawn(dir: &Path, bin: &Path) -> Result<Self, String> {
        let mut child = Command::new("unshare")
            .args([
                "-Urn",
                "--pid",
                "--fork",
                "--mount-proc",
                "--kill-child",
                "bash",
                "-c",
                VETH_SCRIPT,
                "_",
            ])
            .arg(dir)
            .arg(bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("unshare: {e}"))?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut veth = Self {
            dir: dir.to_path_buf(),
            bin: bin.to_path_buf(),
            port: 0,
            child,
            stdin,
            lines,
        };
        let ready = veth
            .lines
            .recv_timeout(Duration::from_secs(20))
            .map_err(|_| "the veth namespace did not come up".to_owned())?;
        veth.port = ready
            .strip_prefix("READY ")
            .and_then(|p| p.trim().parse().ok())
            .ok_or_else(|| format!("unexpected: {ready}"))?;
        Ok(veth)
    }

    fn command(&mut self, line: &str, out: &Path) -> Result<Sample, String> {
        writeln!(self.stdin, "{line}").map_err(|e| e.to_string())?;
        let done = self
            .lines
            .recv_timeout(Duration::from_secs(330))
            .map_err(|_| "timed out".to_owned())?;
        let text = std::fs::read_to_string(out).unwrap_or_default();
        let _ = std::fs::remove_file(out);
        if done != "DONE 0" {
            return Err(format!("{done}: {}", text.trim()));
        }
        Sample::parse(&text).ok_or_else(|| format!("no result: {}", text.trim()))
    }

    fn native(&mut self, trial: usize) -> Result<Sample, String> {
        let out = self.dir.join(format!("native-{trial}.out"));
        self.command(&format!("NATIVE {}", out.display()), &out)
    }

    fn runsc(&mut self, trial: usize) -> Result<Sample, String> {
        let bundle = self.dir.join(format!("bundle-{trial}"));
        let state = self.dir.join(format!("state-{trial}"));
        std::fs::create_dir_all(&bundle).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        let config = format!(
            r#"{{"ociVersion":"1.0.0",
 "process":{{"terminal":false,"user":{{"uid":0,"gid":0}},
  "args":["{}","client","10.200.0.1","{}"],
  "env":["PATH=/usr/sbin:/usr/bin:/sbin:/bin"],"cwd":"/"}},
 "root":{{"path":"/","readonly":true}},
 "linux":{{"namespaces":[{{"type":"pid"}},{{"type":"ipc"}},{{"type":"uts"}},{{"type":"mount"}},
  {{"type":"network","path":"/proc/self/ns/net"}}]}}}}"#,
            self.bin.display(),
            self.port
        );
        std::fs::write(bundle.join("config.json"), config).map_err(|e| e.to_string())?;
        let out = self.dir.join(format!("runsc-{trial}.out"));
        let line = format!(
            "RUNSC {} {} {}",
            out.display(),
            bundle.display(),
            state.display()
        );
        self.command(&line, &out)
    }
}

impl Drop for Veth {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "QUIT");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runsc_version() -> Option<String> {
    let out = Command::new("timeout")
        .args(["10", "runsc", "--version"])
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
    })
}

// ============================================================================
// The run
// ============================================================================

fn run() {
    let tmp =
        TempDir(std::env::temp_dir().join(format!("rvisor-uplink-3col-{}", std::process::id())));
    std::fs::create_dir_all(&tmp.0).unwrap();
    let bin = std::env::current_exe().unwrap();
    println!(
        "egress_uplink_3col: {TRIALS} interleaved trials; {CONNECTS} connects, {} MiB each way",
        BULK >> 20
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || serve(listener));
    let loopback = StdSocketAddr::from((Ipv4Addr::LOCALHOST, port));

    let world = World::new(
        HostUplinkConfig {
            redirects: vec![(IpAddr::V4(DIALLED), IpAddr::V4(Ipv4Addr::LOCALHOST))],
            stack_send_buffer: arg_value("uplink-send-buffer=").unwrap_or(256 << 10),
            ..HostUplinkConfig::default()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox =
        world.sandbox_with_ports(EgressPolicy::allow_cidrs([IpCidr::v4(DIALLED, 32)]), 16_384);

    let runsc = runsc_version();
    let mut veth = Veth::spawn(&tmp.0, &bin);
    if let Err(e) = &veth {
        println!("veth namespace unavailable: {e}");
    }

    let mut cols: [Vec<Sample>; 4] = Default::default();
    let mut notes: [Option<String>; 4] = Default::default();
    if runsc.is_none() {
        notes[2] = Some("runsc not found".to_owned());
    }
    let rvisor_only = std::env::args().any(|a| a == "rvisor-only");
    for trial in 0..TRIALS {
        if rvisor_only {
            let s = rvisor_client(&world, &sandbox, port);
            println!("trial {trial} rvisor uplink: {s:?}");
            cols[3].push(s);
            continue;
        }
        let native = native_client(loopback);
        println!("trial {trial} native loopback: {native:?}");
        cols[0].push(native);
        if let Ok(v) = veth.as_mut() {
            match v.native(trial) {
                Ok(s) => {
                    println!("trial {trial} native veth: {s:?}");
                    cols[1].push(s);
                }
                Err(e) => notes[1] = Some(e),
            }
            if runsc.is_some() {
                match v.runsc(trial) {
                    Ok(s) => {
                        println!("trial {trial} runsc sandbox veth: {s:?}");
                        cols[2].push(s);
                    }
                    Err(e) => notes[2] = Some(e),
                }
            }
        }
        let s = rvisor_client(&world, &sandbox, port);
        println!("trial {trial} rvisor uplink: {s:?}");
        cols[3].push(s);
    }
    drop(veth);
    println!("uplink stats: {:?}", world.stats());
    println!("switch stats: {:?}", world.switch.stats());
    println!("pump stats: {:?}", sandbox.pump.stats());
    println!("runsc: {}", runsc.as_deref().unwrap_or("not found"));

    let heads = [
        "native Linux (loopback)",
        "native Linux (veth mtu 1500)",
        "runsc systrap --network=sandbox (veth mtu 1500)",
        "rvisor guest stack -> switch -> uplink (host leg loopback)",
    ];
    println!("\nmedian [min-max] over {TRIALS} trials\n");
    println!("| metric | {} |", heads.join(" | "));
    println!("|---|{}", "---:|".repeat(4));
    let rows: [Row; 8] = [
        ("connect p50 (us)", |s| Some(s.connect_p50_us)),
        ("connect p90 (us)", |s| Some(s.connect_p90_us)),
        ("upload goodput (Mbit/s)", |s| Some(s.up_mbps)),
        ("download goodput (Mbit/s)", |s| Some(s.down_mbps)),
        ("uplink CPU, upload (ms/GB)", |s| s.up_cpu_ms_per_gb),
        ("uplink CPU, download (ms/GB)", |s| s.down_cpu_ms_per_gb),
        ("uplink thread busy, upload (%)", |s| s.up_busy_pct),
        ("uplink thread busy, download (%)", |s| s.down_busy_pct),
    ];
    for (name, f) in rows {
        let cells: Vec<String> = cols
            .iter()
            .zip(&notes)
            .map(|(col, note)| {
                if col.is_empty() {
                    let note = note.as_deref().unwrap_or("no samples");
                    return format!("not measured: {}", note.lines().next().unwrap_or_default());
                }
                cell(col.iter().filter_map(f).collect())
            })
            .collect();
        println!("| {name} | {} |", cells.join(" | "));
    }
}

/// The value of a `name=<n>` argument.
fn arg_value(name: &str) -> Option<usize> {
    std::env::args().find_map(|a| a.strip_prefix(name)?.parse().ok())
}

fn cell(mut v: Vec<f64>) -> String {
    if v.is_empty() {
        return "n/a".to_owned();
    }
    v.sort_by(f64::total_cmp);
    format!("{:.1} [{:.1}-{:.1}]", v[v.len() / 2], v[0], v[v.len() - 1])
}
