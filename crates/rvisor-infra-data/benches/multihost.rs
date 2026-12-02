#![forbid(unsafe_code)]

//! `rvisor-infra-data` in Raft mode against NATS JetStream R3, same run, same machines.
//!
//! Each node machine runs a node agent (`multihost_node`). The agent starts a fresh
//! `rvisor-infra-data --node-id` or a fresh `nats-server` for every cell, kills them when the
//! driver asks, and exits on its own when the driver finishes or goes away. A fourth machine runs
//! the driver (`multihost_driver`). `MULTIHOST.md` has the rented-machine commands.
//! `multihost_local` runs the same driver against three agents on loopback:
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench multihost -- multihost_local
//! ```
//!
//! `multihost_driver` and `multihost_local` take `RVISOR_BENCH_RUN_MS` (measured time per cell),
//! `RVISOR_BENCH_TRIALS` and `RVISOR_BENCH_FAILOVER_TRIALS`; the header line prints the values used.
//! A cell or failover trial that fails is printed as `FAILED ...` and the run goes on; any failure
//! makes the driver exit non-zero at the end. `RVISOR_BENCH_COMMIT` names the commit the binary was
//! built from: the driver requires it and fails the run unless every node reports the same.
//!
//! Control channel: one line per request (`HELLO`, `PING`, `RV_START`, `RV_PEERS`, `RV_CLIENTS`,
//! `NATS_START`, `KILL`, `STOP`, `DONE`), one line per reply (`OK ...` or `ERR ...`).

#[path = "../tests/support/nats.rs"]
#[allow(dead_code)]
mod nats;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nats::{NatsClient, NatsFrame};
use rvisor_infra_data::{CreateOrOpenReq, DataClient, DataError, ObjectKind};

const RENDEZVOUS: Duration = Duration::from_secs(30 * 60);
const CONNECT_WAIT: Duration = Duration::from_secs(20 * 60);
const NODE_IDLE: Duration = Duration::from_secs(5 * 60);
const CTL_TIMEOUT: Duration = Duration::from_secs(60);
const STARTUP: Duration = Duration::from_secs(30);
const OP_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_FOR: Duration = Duration::from_secs(30);
const NODES: u64 = 3;
const BATCH: usize = 64;
const FAILOVER_WRITERS: usize = 4;
/// Ring payload one member holds at most in a cell, split evenly over the cell's rings, at most
/// one item per 256 B of it. A ring that evicts logs on stderr and adds 1 to `errors` (which does
/// not fail a high-throughput cell under the 1% rule). The NATS stream has no limit.
const RING_BUDGET: u64 = 1 << 30;
/// A cell with more errors than this share of its calls fails the run.
const MAX_ERROR_PERCENT: u64 = 1;
const KEY: &[u8] = b"k";
const VALUE: [u8; 64] = [0x5A; 64];
const DIRECT_GET: &str = "$JS.API.DIRECT.GET.KV_bench";
const NATS_FALLBACKS: [&str; 3] = [
    "/usr/sbin/nats-server",
    "/usr/bin/nats-server",
    "/usr/local/bin/nats-server",
];

struct Config {
    ops: &'static [Op],
    clients: &'static [usize],
    trials: usize,
    warmup: Duration,
    run_for: Duration,
    failover_trials: usize,
    /// Writes run this long before the kill, and this long after the first write that follows it.
    failover_run: Duration,
    /// Whether a node without `nats-server`, or with another version of it, fails the run.
    require_nats: bool,
}

/// The defaults of [`full`].
const FULL: Config = Config {
    ops: &OPS,
    clients: &[1, 16],
    trials: 4,
    warmup: Duration::from_millis(200),
    run_for: Duration::from_secs(5),
    failover_trials: 5,
    failover_run: Duration::from_secs(1),
    require_nats: true,
};

/// A positive number from the environment, or `default` when the variable is unset or empty.
fn env_count(name: &str, default: u64) -> u64 {
    let Some(v) = env_var(name) else {
        return default;
    };
    match v.parse() {
        Ok(n) if n > 0 => n,
        _ => panic!("{name}=`{v}` is not a positive number"),
    }
}

fn full() -> Config {
    Config {
        trials: env_count("RVISOR_BENCH_TRIALS", FULL.trials as u64) as usize,
        run_for: Duration::from_millis(env_count(
            "RVISOR_BENCH_RUN_MS",
            FULL.run_for.as_millis() as u64,
        )),
        failover_trials: env_count("RVISOR_BENCH_FAILOVER_TRIALS", FULL.failover_trials as u64)
            as usize,
        ..FULL
    }
}

/// One op of each kind, both systems, every control command, one failover.
#[allow(dead_code)]
const SMOKE: Config = Config {
    ops: &[
        Op::CounterAdd,
        Op::RingAppend {
            size: 64,
            batch: BATCH,
        },
        Op::DictGet,
        Op::DictGetStale,
        Op::DictGetReplica,
    ],
    clients: &[2],
    trials: 1,
    warmup: Duration::from_millis(20),
    run_for: Duration::from_millis(100),
    failover_trials: 1,
    failover_run: Duration::from_millis(200),
    require_nats: false,
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Op {
    CounterAdd,
    RingAppend {
        size: usize,
        batch: usize,
    },
    DictGet,
    DictGetStale,
    /// A stale read served by whichever member the client is connected to, spread over all three.
    DictGetReplica,
}

const OPS: [Op; 8] = [
    Op::CounterAdd,
    Op::RingAppend { size: 64, batch: 1 },
    Op::RingAppend {
        size: 64,
        batch: BATCH,
    },
    Op::RingAppend {
        size: 1024,
        batch: 1,
    },
    Op::RingAppend {
        size: 1024,
        batch: BATCH,
    },
    Op::DictGet,
    Op::DictGetStale,
    Op::DictGetReplica,
];

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::CounterAdd => "CounterAdd",
            Op::RingAppend { .. } => "RingAppend",
            Op::DictGet => "DictGet",
            Op::DictGetStale => "DictGetStale",
            Op::DictGetReplica => "DictGetReplica",
        }
    }

    fn size(self) -> usize {
        match self {
            Op::CounterAdd => 8,
            Op::RingAppend { size, .. } => size,
            Op::DictGet | Op::DictGetStale | Op::DictGetReplica => VALUE.len(),
        }
    }

    fn batch(self) -> usize {
        match self {
            Op::RingAppend { batch, .. } => batch,
            _ => 1,
        }
    }

    /// Why the NATS cell stays empty, if it does.
    fn nats_gap(self) -> Option<&'static str> {
        match self {
            Op::CounterAdd => Some(
                "no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked \
                 write, retried under contention (stream counters arrived in 2.12 and are not \
                 driven here)",
            ),
            Op::DictGet => Some(
                "NATS has no linearizable read: DIRECT.GET is answered by one replica from its \
                 own store without a quorum round (DictGetStale asks through the stream \
                 leader's server, DictGetReplica through all three)",
            ),
            _ => None,
        }
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "op={} size={} batch={}",
            self.name(),
            self.size(),
            self.batch()
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum System {
    Rvisor,
    Nats,
}

impl System {
    fn name(self) -> &'static str {
        match self {
            System::Rvisor => "rvisor",
            System::Nats => "nats-js-r3",
        }
    }
}

struct Cell {
    /// The node that led the group when the cell began.
    leader: u64,
    /// Successful calls in the measured window, all clients together.
    samples: usize,
    calls_per_s: f64,
    msgs_per_s: f64,
    p50_us: u64,
    p99_us: u64,
    redirects: u64,
    unknown: u64,
    errors: u64,
    /// The largest peak resident set of a server in the cell, in KiB.
    peak_rss_kib: u64,
}

impl fmt::Display for Cell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "leader={} samples={} calls/s={:.0} msgs/s={:.0} p50_us={} p99_us={} redirects={} \
             unknown={} errors={} peak_rss_mib={}",
            self.leader,
            self.samples,
            self.calls_per_s,
            self.msgs_per_s,
            self.p50_us,
            self.p99_us,
            self.redirects,
            self.unknown,
            self.errors,
            self.peak_rss_kib / 1024
        )
    }
}

/// One client thread's measured window.
#[derive(Default)]
struct Tally {
    lat_us: Vec<u64>,
    elapsed: Duration,
    redirects: u64,
    unknown: u64,
    errors: u64,
}

/// Percentiles are nearest-rank over the successful calls: below 100 samples `p99_us` is the
/// largest one.
fn summarize(leader: u64, tallies: Vec<Tally>, batch: usize) -> Cell {
    let mut lat = Vec::new();
    let (mut calls_per_s, mut redirects, mut unknown, mut errors) = (0.0, 0, 0, 0);
    for t in tallies {
        calls_per_s += t.lat_us.len() as f64 / t.elapsed.as_secs_f64();
        redirects += t.redirects;
        unknown += t.unknown;
        errors += t.errors;
        lat.extend(t.lat_us);
    }
    lat.sort_unstable();
    let pct = |p: usize| {
        lat.get((lat.len() * p).div_ceil(100).saturating_sub(1))
            .copied()
            .unwrap_or(0)
    };
    Cell {
        leader,
        samples: lat.len(),
        calls_per_s,
        msgs_per_s: calls_per_s * batch as f64,
        p50_us: pct(50),
        p99_us: pct(99),
        redirects,
        unknown,
        errors,
        peak_rss_kib: 0,
    }
}

/// Runs `one` back to back for `run_for`, keeping the latency of every call that succeeded.
fn timed(run_for: Duration, mut one: impl FnMut() -> bool) -> (Vec<u64>, Duration) {
    let mut lat = Vec::with_capacity(16_384);
    let began = Instant::now();
    let end = began + run_for;
    loop {
        let t0 = Instant::now();
        if t0 >= end {
            break;
        }
        if one() {
            lat.push(t0.elapsed().as_micros() as u64);
        }
    }
    (lat, began.elapsed())
}

/// Joins every thread before passing on a panic from one, so that none outlives its cell.
fn join_all<T>(threads: Vec<JoinHandle<T>>) -> Vec<T> {
    let joined: Vec<_> = threads.into_iter().map(JoinHandle::join).collect();
    joined
        .into_iter()
        .map(|r| r.unwrap_or_else(|p| panic::resume_unwind(p)))
        .collect()
}

fn env_var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

/// The commit this binary was built from, as `MULTIHOST.md`'s script passes it.
fn build_commit() -> String {
    env_var("RVISOR_BENCH_COMMIT").unwrap_or_else(|| "unknown".into())
}

/// A live process's peak resident set (`VmHWM`) in KiB; 0 where `/proc` does not have it.
fn peak_rss_kib(pid: u32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0)
}

fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, contents)?;
    fs::rename(&tmp, path)
}

fn nats_server_bin() -> Option<PathBuf> {
    if let Some(p) = env_var("RVISOR_NATS_SERVER") {
        return Some(PathBuf::from(p));
    }
    let on_path = env::var_os("PATH").and_then(|paths| {
        env::split_paths(&paths)
            .map(|d| d.join("nats-server"))
            .find(|p| p.is_file())
    });
    on_path.or_else(|| {
        NATS_FALLBACKS
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    })
}

/// A child process with its output in `log`; killed and reaped on drop.
struct ChildGuard {
    child: Child,
    log: PathBuf,
}

impl ChildGuard {
    fn spawn(mut cmd: Command, log: PathBuf) -> io::Result<Self> {
        let out = fs::File::create(&log)?;
        let err = out.try_clone()?;
        let child = cmd.stdin(Stdio::null()).stdout(out).stderr(err).spawn()?;
        Ok(Self { child, log })
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(st) = self.exited() {
                return Some(st);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn log_tail(&self) -> String {
        let s = fs::read_to_string(&self.log).unwrap_or_default();
        let start = s.len().saturating_sub(4000);
        let start = (start..s.len())
            .find(|&i| s.is_char_boundary(i))
            .unwrap_or(s.len());
        s[start..].to_owned()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Polls `probe` every 10 ms until it yields, `child` exits, or `STARTUP` runs out.
fn wait_for<T>(
    child: &mut ChildGuard,
    what: &str,
    mut probe: impl FnMut() -> Option<T>,
) -> Result<T, String> {
    let deadline = Instant::now() + STARTUP;
    loop {
        if let Some(v) = probe() {
            return Ok(v);
        }
        if let Some(st) = child.exited() {
            return Err(format!(
                "exited ({st}) before {what}:\n{}",
                child.log_tail()
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "no {what} within {STARTUP:?}:\n{}",
                child.log_tail()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    let s = fs::read_to_string(path).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// `host:port` of the first `nats://` URL listed under `key` in a nats-server ports file.
fn ports_file_url(json: &str, key: &str) -> Option<String> {
    let marker = format!("\"{key}\":[\"nats://");
    let rest = &json[json.find(&marker)? + marker.len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

// ============================================================================
// Node agent
// ============================================================================

struct Agent {
    id: u64,
    ip: IpAddr,
    dir: PathBuf,
    nats_bin: Option<PathBuf>,
    nats_version: String,
    cell: u64,
    /// Servers that exited without being told to, over the whole run.
    died: u64,
    rv: Option<ChildGuard>,
    nats: Option<ChildGuard>,
}

impl Agent {
    fn cell_dir(&self) -> PathBuf {
        self.dir.join(format!("cell-{}", self.cell))
    }

    /// The cell's directory, emptied: an aborted run may have left one under the same name.
    fn fresh_cell_dir(&self) -> Result<PathBuf, String> {
        let dir = self.cell_dir();
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        Ok(dir)
    }

    fn peers(&self) -> impl Iterator<Item = u64> + use<> {
        let id = self.id;
        (1..=NODES).filter(move |&p| p != id)
    }

    fn handle(&mut self, line: &str) -> Result<String, String> {
        let mut words = line.split_ascii_whitespace();
        let cmd = words.next().unwrap_or_default();
        let args: Vec<&str> = words.collect();
        match cmd {
            "HELLO" => Ok(format!(
                "{} {} {}",
                self.id,
                self.nats_version,
                build_commit()
            )),
            "PING" => Ok(String::new()),
            "RV_START" => self.rv_start(),
            "RV_PEERS" => {
                self.write_peer_files(&args, "raft")?;
                let path = self.cell_dir().join("rv.addr");
                let rv = self.rv.as_mut().ok_or("RV_PEERS before RV_START")?;
                wait_for(rv, "client addr file", || read_trimmed(&path))
            }
            "RV_CLIENTS" => {
                self.write_peer_files(&args, "addr")?;
                Ok(String::new())
            }
            "NATS_START" => self.nats_start(args.first().copied()),
            "KILL" => {
                let rv = self
                    .rv
                    .take()
                    .ok_or("KILL without a running rvisor-infra-data")?;
                drop(rv);
                Ok(String::new())
            }
            "STOP" => self.stop(),
            other => Err(format!("unknown command `{other}`")),
        }
    }

    fn write_peer_files(&self, args: &[&str], ext: &str) -> Result<(), String> {
        let dir = self.cell_dir();
        for arg in args {
            let (id, addr) = arg
                .split_once('=')
                .ok_or_else(|| format!("bad peer `{arg}`"))?;
            write_atomic(&dir.join(format!("peer-{id}.{ext}")), addr)
                .map_err(|e| format!("write peer file: {e}"))?;
        }
        Ok(())
    }

    fn rv_start(&mut self) -> Result<String, String> {
        if self.rv.is_some() || self.nats.is_some() {
            return Err("RV_START while a server is running".into());
        }
        let dir = self.fresh_cell_dir()?;
        let any_port = SocketAddr::new(self.ip, 0).to_string();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-data"));
        cmd.arg("--node-id")
            .arg(self.id.to_string())
            .arg("--listen")
            .arg(&any_port)
            .arg("--raft-listen")
            .arg(&any_port)
            .arg("--state-dir")
            .arg(dir.join("rv"))
            .arg("--durability")
            .arg("fdatasync")
            .arg("--addr-file")
            .arg(dir.join("rv.addr"))
            .arg("--raft-addr-file")
            .arg(dir.join("rv.raft"));
        for p in self.peers() {
            cmd.arg("--raft-peer").arg(format!(
                "{p}=@{},@{}",
                dir.join(format!("peer-{p}.raft")).display(),
                dir.join(format!("peer-{p}.addr")).display()
            ));
        }
        let rv = ChildGuard::spawn(cmd, dir.join("rv.log"))
            .map_err(|e| format!("spawn rvisor-infra-data: {e}"))?;
        let raft_file = dir.join("rv.raft");
        let rv = self.rv.insert(rv);
        wait_for(rv, "raft addr file", || read_trimmed(&raft_file))
    }

    /// The first server of a cluster gets no route; JetStream refuses to start clustered without
    /// one, so it is given a placeholder that is never reachable.
    fn nats_start(&mut self, route: Option<&str>) -> Result<String, String> {
        if self.rv.is_some() || self.nats.is_some() {
            return Err("NATS_START while a server is running".into());
        }
        let bin = self.nats_bin.clone().ok_or("nats-server not found")?;
        let dir = self.fresh_cell_dir()?;
        let route = route.unwrap_or("nats-route://127.0.0.1:1");
        let conf = format!(
            "server_name: n{id}\n\
             host: \"{ip}\"\n\
             port: -1\n\
             ports_file_dir: \"{d}\"\n\
             jetstream {{\n  store_dir: \"{d}/js\"\n  sync_interval: always\n}}\n\
             cluster {{\n  name: rvbench\n  host: \"{ip}\"\n  port: -1\n  routes: [\"{route}\"]\n}}\n",
            id = self.id,
            ip = self.ip,
            d = dir.display(),
        );
        let conf_path = dir.join("nats.conf");
        fs::write(&conf_path, conf).map_err(|e| format!("write nats.conf: {e}"))?;
        let mut cmd = Command::new(bin);
        cmd.arg("-c").arg(&conf_path);
        let nats = ChildGuard::spawn(cmd, dir.join("nats.log"))
            .map_err(|e| format!("spawn nats-server: {e}"))?;
        let ports = dir.join(format!("nats-server_{}.ports", nats.child.id()));
        let nats = self.nats.insert(nats);
        wait_for(nats, "ports file", || {
            let json = fs::read_to_string(&ports).ok()?;
            Some(format!(
                "{} {}",
                ports_file_url(&json, "nats")?,
                ports_file_url(&json, "cluster")?
            ))
        })
    }

    /// Stops whatever runs and removes the cell's files; replies with the server's peak RSS in
    /// KiB. A server that died on its own is an error.
    fn stop(&mut self) -> Result<String, String> {
        let (mut err, mut rss) = (None, 0);
        for (name, slot) in [
            ("rvisor-infra-data", self.rv.take()),
            ("nats-server", self.nats.take()),
        ] {
            let Some(mut c) = slot else { continue };
            rss = rss.max(peak_rss_kib(c.child.id()));
            if let Some(st) = c.exited() {
                self.died += 1;
                err = Some(format!(
                    "{name} exited on its own ({st}):\n{}",
                    c.log_tail()
                ));
            }
        }
        let _ = fs::remove_dir_all(self.cell_dir());
        self.cell += 1;
        err.map_or(Ok(rss.to_string()), Err)
    }

    /// The last `stop`; an error if any server of the run died on its own.
    fn finish(&mut self) -> Result<String, String> {
        let last = self.stop()?;
        match self.died {
            0 => Ok(last),
            n => Err(format!("{n} of this node's servers exited on their own")),
        }
    }
}

fn run_node() -> Result<(), String> {
    let id: u64 = env_var("RVISOR_NODE_ID")
        .ok_or("RVISOR_NODE_ID is required")?
        .parse()
        .map_err(|_| "RVISOR_NODE_ID must be 1, 2 or 3")?;
    let listen = env_var("RVISOR_LISTEN").ok_or("RVISOR_LISTEN=<ip:port> is required")?;
    let dir = PathBuf::from(env_var("RVISOR_DATA_DIR").ok_or("RVISOR_DATA_DIR is required")?);
    let addr_file = env_var("RVISOR_ADDR_FILE").map(PathBuf::from);
    run_node_with(id, &listen, dir, addr_file.as_deref())
}

fn run_node_with(
    id: u64,
    listen: &str,
    dir: PathBuf,
    addr_file: Option<&Path>,
) -> Result<(), String> {
    if !(1..=NODES).contains(&id) {
        return Err("RVISOR_NODE_ID must be 1, 2 or 3".into());
    }
    fs::create_dir_all(&dir).map_err(|e| format!("create RVISOR_DATA_DIR: {e}"))?;
    let listener = TcpListener::bind(listen).map_err(|e| format!("bind {listen}: {e}"))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    if let Some(f) = addr_file {
        write_atomic(f, &local.to_string()).map_err(|e| format!("addr file: {e}"))?;
    }
    let nats_bin = nats_server_bin();
    let nats_version = nats_bin
        .as_ref()
        .and_then(|b| Command::new(b).arg("--version").output().ok())
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).into_owned();
            s.split_ascii_whitespace().last().map(str::to_owned)
        })
        .unwrap_or_else(|| "none".into());
    eprintln!("bench node {id} ready, nats-server {nats_version}");

    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + RENDEZVOUS;
    let stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(format!("no driver within {RENDEZVOUS:?}"));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("accept: {e}")),
        }
    };
    let io_err = |e: io::Error| format!("control channel: {e}");
    stream.set_nonblocking(false).map_err(io_err)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(RENDEZVOUS)).map_err(io_err)?;
    let mut writer = stream.try_clone().map_err(io_err)?;
    let mut reader = BufReader::new(stream);
    let mut agent = Agent {
        id,
        ip: local.ip(),
        dir,
        nats_bin,
        nats_version,
        cell: 0,
        died: 0,
        rv: None,
        nats: None,
    };
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Err("driver disconnected before DONE".into()),
            Ok(_) => {}
            Err(e) => return Err(format!("control channel (idle limit {NODE_IDLE:?}): {e}")),
        }
        reader
            .get_ref()
            .set_read_timeout(Some(NODE_IDLE))
            .map_err(io_err)?;
        let cmd = line.trim();
        let done = cmd == "DONE";
        let result = if done {
            agent.finish()
        } else {
            agent.handle(cmd)
        };
        let reply = match &result {
            Ok(s) => format!("OK {s}"),
            Err(e) => {
                eprintln!("bench node {id}: {cmd}: {e}");
                format!("ERR {}", e.replace('\n', " | "))
            }
        };
        writeln!(writer, "{reply}").map_err(io_err)?;
        if done {
            eprintln!("bench node {id} done");
            return result.map(drop);
        }
    }
}

// ============================================================================
// Driver
// ============================================================================

struct Ctl {
    id: u64,
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Ctl {
    /// `Err` is the node's `ERR` reply. A channel that fails is closed before the panic, so that
    /// no later command reads a reply out of step and the node sees the driver go.
    fn try_cmd(&mut self, line: &str) -> Result<String, String> {
        let id = self.id;
        let mut reply = String::new();
        let sent = writeln!(self.writer, "{line}");
        match sent.and_then(|()| self.reader.read_line(&mut reply)) {
            Ok(n) if n > 0 => {}
            other => {
                let _ = self.writer.shutdown(Shutdown::Both);
                panic!("node {id}: control channel failed during {line}: {other:?}");
            }
        }
        let reply = reply.trim_end();
        match reply.strip_prefix("OK") {
            Some(rest) => Ok(rest.trim_start().to_owned()),
            None => Err(format!("node {id}: {line}: {reply}")),
        }
    }

    fn cmd(&mut self, line: &str) -> String {
        self.try_cmd(line).unwrap_or_else(|e| panic!("{e}"))
    }
}

struct Nodes {
    ctl: Vec<Ctl>,
    /// The one `nats-server` version on every node, or what the nodes have instead.
    nats: Result<String, String>,
    /// `Err` names the commits when a node was built from another commit than the driver.
    commits: Result<(), String>,
}

impl Nodes {
    /// Reaches every node before greeting any, so the start order does not matter.
    fn connect(specs: &[(u64, String)]) -> Self {
        let deadline = Instant::now() + CONNECT_WAIT;
        let mut streams = Vec::new();
        for (id, addr) in specs {
            let sa: SocketAddr = addr
                .parse()
                .unwrap_or_else(|e| panic!("node {id} address `{addr}`: {e}"));
            let mut waiting = false;
            let s = loop {
                match TcpStream::connect_timeout(&sa, Duration::from_secs(5)) {
                    Ok(s) => break s,
                    Err(e) => {
                        assert!(
                            Instant::now() < deadline,
                            "node {id} at {addr} unreachable for {CONNECT_WAIT:?}: {e}"
                        );
                        if !waiting {
                            eprintln!("waiting for bench node {id}");
                            waiting = true;
                        }
                        thread::sleep(Duration::from_millis(500));
                    }
                }
            };
            streams.push((*id, s));
        }
        let mut ctl = Vec::new();
        let (mut versions, mut commits) = (Vec::new(), Vec::new());
        for (id, s) in streams {
            let _ = s.set_nodelay(true);
            s.set_read_timeout(Some(CTL_TIMEOUT)).expect("set timeout");
            s.set_write_timeout(Some(CTL_TIMEOUT)).expect("set timeout");
            let writer = s.try_clone().expect("clone control stream");
            let mut c = Ctl {
                id,
                reader: BufReader::new(s),
                writer,
            };
            let hello = c.cmd("HELLO");
            let mut words = hello.split_ascii_whitespace();
            let got = words.next().unwrap_or_default();
            assert_eq!(got, id.to_string(), "node at slot {id} says it is {got}");
            versions.push(words.next().unwrap_or("none").to_owned());
            commits.push(words.next().unwrap_or("unknown").to_owned());
            ctl.push(c);
        }
        let nats = if versions[0] != "none" && versions.iter().all(|v| *v == versions[0]) {
            Ok(versions.swap_remove(0))
        } else {
            Err(format!(
                "nats-server on nodes 1, 2, 3: {}",
                versions.join(", ")
            ))
        };
        let own = build_commit();
        let commits = if commits.iter().all(|c| *c == own) {
            Ok(())
        } else {
            Err(format!(
                "commits: driver {own}, nodes 1, 2, 3: {}",
                commits.join(", ")
            ))
        };
        Self { ctl, nats, commits }
    }

    /// Stops every node's servers and returns the largest peak RSS among them in KiB; `Err` if
    /// one had exited on its own. Every node is asked.
    fn stop_all(&mut self) -> Result<u64, String> {
        let (mut rss, mut died) = (0, Vec::new());
        for c in &mut self.ctl {
            match c.try_cmd("STOP") {
                Ok(kib) => rss = rss.max(kib.parse().unwrap_or(0)),
                Err(e) => died.push(e),
            }
        }
        if died.is_empty() {
            Ok(rss)
        } else {
            Err(died.join("; "))
        }
    }

    fn rtt(&mut self) {
        for c in &mut self.ctl {
            let mut lat: Vec<f64> = (0..1000)
                .map(|_| {
                    let t0 = Instant::now();
                    c.cmd("PING");
                    t0.elapsed().as_secs_f64() * 1e6
                })
                .collect();
            lat.sort_by(f64::total_cmp);
            println!(
                "[node={}] RTT pings=1000 p50_us={:.1} p99_us={:.1} max_us={:.1}",
                c.id, lat[500], lat[990], lat[999]
            );
        }
    }
}

fn peer_list(id: u64, addrs: &[String]) -> String {
    (1..=NODES)
        .filter(|&p| p != id)
        .map(|p| format!("{p}={}", addrs[p as usize - 1]))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A running Raft group; `addrs[i]` is node `i + 1`'s client address.
struct RvGroup {
    addrs: Vec<String>,
    leader: String,
}

impl RvGroup {
    fn start(nodes: &mut Nodes) -> Self {
        let raft: Vec<String> = nodes.ctl.iter_mut().map(|c| c.cmd("RV_START")).collect();
        let addrs: Vec<String> = nodes
            .ctl
            .iter_mut()
            .map(|c| c.cmd(&format!("RV_PEERS {}", peer_list(c.id, &raft))))
            .collect();
        for c in &mut nodes.ctl {
            c.cmd(&format!("RV_CLIENTS {}", peer_list(c.id, &addrs)));
        }
        let mut cli = RvClient::new(addrs.clone(), addrs[0].clone());
        cli.call_retry("elect a leader", |c| {
            c.create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "bench",
                "probe",
            ))
        });
        Self {
            leader: cli.target,
            addrs,
        }
    }

    fn node_of(&self, client_addr: &str) -> u64 {
        self.addrs
            .iter()
            .position(|a| a == client_addr)
            .expect("a group member") as u64
            + 1
    }
}

/// Follows `NotLeader` and walks the members when one is gone. Only `NotLeader` and connect
/// failures are retried: a timeout or a lost connection after a request was sent may have
/// applied it, so it is counted in `unknown` and never resent.
struct RvClient {
    addrs: Vec<String>,
    target: String,
    conn: Option<DataClient>,
    redirects: u64,
    unknown: u64,
    errors: u64,
}

impl RvClient {
    fn new(addrs: Vec<String>, target: String) -> Self {
        Self {
            addrs,
            target,
            conn: None,
            redirects: 0,
            unknown: 0,
            errors: 0,
        }
    }

    fn rotate(&mut self) {
        let i = self.addrs.iter().position(|a| *a == self.target);
        self.target = self.addrs[i.map_or(0, |i| (i + 1) % self.addrs.len())].clone();
        self.conn = None;
    }

    fn reset(&mut self) {
        self.redirects = 0;
        self.unknown = 0;
        self.errors = 0;
    }

    fn call<T>(&mut self, mut f: impl FnMut(&mut DataClient) -> Result<T, DataError>) -> Option<T> {
        let deadline = Instant::now() + RETRY_FOR;
        loop {
            if Instant::now() >= deadline {
                self.errors += 1;
                return None;
            }
            if self.conn.is_none() {
                match DataClient::connect_str(&self.target) {
                    Ok(c) => {
                        let _ = c.set_timeouts(Some(OP_TIMEOUT), Some(OP_TIMEOUT));
                        self.conn = Some(c);
                    }
                    Err(_) => {
                        self.rotate();
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                }
            }
            match f(self.conn.as_mut().expect("connected")) {
                Ok(v) => return Some(v),
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    self.redirects += 1;
                    if leader_addr.is_empty() || leader_addr == self.target {
                        self.rotate();
                        thread::sleep(Duration::from_millis(10));
                    } else {
                        self.target = leader_addr;
                        self.conn = None;
                    }
                }
                Err(DataError::Timeout(_)) => {
                    self.unknown += 1;
                    return None;
                }
                Err(DataError::Io(_)) => {
                    self.unknown += 1;
                    self.rotate();
                    return None;
                }
                Err(e) => {
                    if self.errors == 0 {
                        eprintln!("rvisor op failed: {e}");
                    }
                    self.errors += 1;
                    return None;
                }
            }
        }
    }

    /// For idempotent requests only.
    fn call_retry<T>(
        &mut self,
        what: &str,
        mut f: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> T {
        let deadline = Instant::now() + RETRY_FOR;
        loop {
            if let Some(v) = self.call(&mut f) {
                return v;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: no success in {RETRY_FOR:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Every client owns one object and issues one durable request at a time.
fn rv_cell(g: &RvGroup, op: Op, clients: usize, cfg: &Config) -> Cell {
    let kind = match op {
        Op::CounterAdd => ObjectKind::Counter,
        Op::RingAppend { .. } => ObjectKind::Ring,
        Op::DictGet | Op::DictGetStale | Op::DictGetReplica => ObjectKind::Dict,
    };
    // Every client is set up before any thread starts, so a failed setup leaves none behind.
    let ready: Vec<_> = (0..clients)
        .map(|t| {
            let mut cli = RvClient::new(g.addrs.clone(), g.leader.clone());
            let mut req = CreateOrOpenReq::named(kind, "bench", format!("c{t}"));
            if kind == ObjectKind::Ring {
                req.max_bytes = RING_BUDGET / clients as u64;
                req.capacity = req.max_bytes / 256;
            }
            let obj = cli
                .call_retry("create object", |c| c.create_or_open(&req))
                .object_id;
            if kind == ObjectKind::Dict {
                cli.call_retry("preload dict", |c| c.dict_put(obj, &[(KEY, VALUE)], true));
            }
            let home = g.addrs[t % g.addrs.len()].clone();
            if op == Op::DictGetReplica {
                cli.target = home.clone();
                cli.conn = None;
                let deadline = Instant::now() + RETRY_FOR;
                while !cli
                    .call(|c| c.dict_get(obj, &[KEY], true))
                    .is_some_and(|v| v.first().is_some_and(Option::is_some))
                {
                    assert!(
                        Instant::now() < deadline,
                        "replica never applied the preload"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
            (cli, obj, home)
        })
        .collect();
    let start = Arc::new(Barrier::new(clients + 1));
    let workers: Vec<_> = ready
        .into_iter()
        .map(|(mut cli, obj, home)| {
            let start = Arc::clone(&start);
            let (warmup, run_for) = (cfg.warmup, cfg.run_for);
            thread::spawn(move || {
                let items = vec![vec![0xA5u8; op.size()]; op.batch()];
                let one = |cli: &mut RvClient| match op {
                    Op::CounterAdd => cli.call(|c| c.counter_add(obj, 1, true)).is_some(),
                    Op::RingAppend { .. } => cli
                        .call(|c| c.ring_append_batch(obj, &items, true))
                        .is_some(),
                    Op::DictGet | Op::DictGetStale | Op::DictGetReplica => {
                        let stale = op != Op::DictGet;
                        match cli.call(|c| c.dict_get(obj, &[KEY], stale)) {
                            Some(v) if v.first().is_some_and(Option::is_some) => true,
                            Some(_) => {
                                cli.errors += 1;
                                false
                            }
                            None => false,
                        }
                    }
                };
                start.wait();
                let warm_until = Instant::now() + warmup;
                while Instant::now() < warm_until {
                    one(&mut cli);
                }
                cli.reset();
                let (lat_us, elapsed) = timed(run_for, || one(&mut cli));
                if op == Op::DictGetReplica {
                    assert_eq!(cli.target, home, "a DictGetReplica client left its member");
                }
                if kind == ObjectKind::Ring
                    && let Some(s) = cli.call(|c| c.ring_stats(obj))
                    && s.earliest_seq > 0
                {
                    eprintln!("a ring evicted {} items within its cell", s.earliest_seq);
                    cli.errors += 1;
                }
                Tally {
                    lat_us,
                    elapsed,
                    redirects: cli.redirects,
                    unknown: cli.unknown,
                    errors: cli.errors,
                }
            })
        })
        .collect();
    start.wait();
    summarize(g.node_of(&g.leader), join_all(workers), op.batch())
}

/// A running 3-server JetStream cluster; `clients[i]` is server `n{i + 1}`'s client address.
struct NatsGroup {
    clients: Vec<SocketAddr>,
}

impl NatsGroup {
    fn start(nodes: &mut Nodes) -> Self {
        let mut urls = Vec::new();
        let mut seed = None;
        for c in &mut nodes.ctl {
            let line = match &seed {
                None => "NATS_START".to_owned(),
                Some(s) => format!("NATS_START nats-route://{s}"),
            };
            let reply = c.cmd(&line);
            let (client, cluster) = reply.split_once(' ').expect("client and cluster url");
            seed.get_or_insert_with(|| cluster.to_owned());
            urls.push(client.parse().expect("nats client addr"));
        }
        Self { clients: urls }
    }

    /// Creates the R3 file stream the op writes to (retrying while JetStream elects its meta
    /// leader) and returns the node of the stream leader's server.
    fn stream(&self, op: Op) -> u64 {
        let (name, config) = match op {
            Op::RingAppend { .. } => (
                "RING",
                r#"{"name":"RING","subjects":["ring.>"],"storage":"file","num_replicas":3,"retention":"limits","discard":"old"}"#,
            ),
            _ => (
                "KV_bench",
                r#"{"name":"KV_bench","subjects":["$KV.bench.>"],"storage":"file","num_replicas":3,"max_msgs_per_subject":1,"discard":"new","allow_rollup_hdrs":true,"deny_delete":true,"allow_direct":true}"#,
            ),
        };
        let deadline = Instant::now() + RETRY_FOR;
        let mut last_err = String::new();
        loop {
            assert!(
                Instant::now() < deadline,
                "nats stream {name} not ready in {RETRY_FOR:?}: {last_err}"
            );
            // Without a meta leader the API does not answer; creating again with the same
            // config is a no-op once the stream exists.
            let attempt = NatsClient::connect_with_timeout(self.clients[0], Duration::from_secs(2))
                .and_then(|mut c| {
                    c.js_request(&format!("$JS.API.STREAM.CREATE.{name}"), config.as_bytes())?;
                    c.js_request(&format!("$JS.API.STREAM.INFO.{name}"), b"")
                });
            match attempt {
                Ok(info) => {
                    let leader = info
                        .find("\"leader\":\"n")
                        .and_then(|i| info[i + 11..].chars().next())
                        .and_then(|d| d.to_digit(10));
                    if let Some(n) = leader.filter(|n| (1..=NODES as u32).contains(n)) {
                        return n.into();
                    }
                    last_err = "no stream leader yet".into();
                }
                Err(e) => last_err = e,
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

struct NatsConn {
    c: NatsClient,
    inbox: String,
}

impl NatsConn {
    fn open(addr: SocketAddr, t: usize) -> Result<Self, String> {
        let mut c = NatsClient::connect(addr)?;
        let inbox = format!("_INBOX.bench.{t}");
        c.sub(&inbox)?;
        c.ping_pong()?;
        Ok(Self { c, inbox })
    }

    /// `DIRECT.GET`: headers plus the raw value, from one replica. The replicas subscribe as a
    /// queue group, and NATS hands a request to a member on the client's own server first.
    fn direct_get(&mut self, body: &[u8]) -> Result<(), String> {
        self.c.write_pub_raw(DIRECT_GET, Some(&self.inbox), body)?;
        self.c.flush()?;
        match self.c.read_frame()? {
            NatsFrame::HMsg {
                header_len,
                total_len,
            } => {
                let hdr = self.c.payload(header_len);
                if hdr.starts_with(b"NATS/1.0\r\n") && total_len - header_len == VALUE.len() {
                    Ok(())
                } else {
                    Err(format!("DIRECT.GET: {}", String::from_utf8_lossy(hdr)))
                }
            }
            _ => Err("DIRECT.GET: unexpected frame".into()),
        }
    }
}

/// The NATS counterpart of [`rv_cell`]: one stream (one Raft group) for all clients, a subject
/// per client, every client on the stream leader's server except for `DictGetReplica`, whose
/// clients are spread over the three servers. A batch is `batch` publishes in flight, then their
/// acks. Both reads are `DIRECT.GET`, what a KV client sends when the stream allows it. A failed
/// call reconnects; its error lands in `errors`.
fn nats_cell(g: &NatsGroup, op: Op, clients: usize, cfg: &Config) -> Cell {
    let leader = g.stream(op);
    let ready: Vec<_> = (0..clients)
        .map(|t| {
            let addr = match op {
                Op::DictGetReplica => g.clients[t % g.clients.len()],
                _ => g.clients[leader as usize - 1],
            };
            let mut conn = NatsConn::open(addr, t).expect("connect nats");
            let subject = match op {
                Op::RingAppend { .. } => format!("ring.{t}"),
                _ => format!("$KV.bench.k{t}"),
            };
            let get_body = format!(r#"{{"last_by_subj":"{subject}"}}"#);
            if !matches!(op, Op::RingAppend { .. }) {
                conn.c
                    .js_publish_batch(&subject, &conn.inbox, &VALUE, 1)
                    .expect("preload kv");
                let deadline = Instant::now() + RETRY_FOR;
                while let Err(e) = conn.direct_get(get_body.as_bytes()) {
                    assert!(
                        Instant::now() < deadline,
                        "replica never applied the preload: {e}"
                    );
                    conn = NatsConn::open(addr, t).expect("connect nats");
                    thread::sleep(Duration::from_millis(10));
                }
            }
            (t, addr, conn, subject, get_body)
        })
        .collect();
    let start = Arc::new(Barrier::new(clients + 1));
    let workers: Vec<_> = ready
        .into_iter()
        .map(|(t, addr, mut conn, subject, get_body)| {
            let start = Arc::clone(&start);
            let (warmup, run_for) = (cfg.warmup, cfg.run_for);
            thread::spawn(move || {
                let payload = vec![0xA5u8; op.size()];
                let mut errors = 0u64;
                let one = |conn: &mut NatsConn, errors: &mut u64| {
                    let r = match op {
                        Op::RingAppend { batch, .. } => {
                            conn.c
                                .js_publish_batch(&subject, &conn.inbox, &payload, batch)
                        }
                        _ => conn.direct_get(get_body.as_bytes()),
                    };
                    if let Err(e) = r {
                        if *errors == 0 {
                            eprintln!("nats op failed: {e}");
                        }
                        *errors += 1;
                        thread::sleep(Duration::from_millis(10));
                        if let Ok(c) = NatsConn::open(addr, t) {
                            *conn = c;
                        }
                        return false;
                    }
                    true
                };
                start.wait();
                let warm_until = Instant::now() + warmup;
                while Instant::now() < warm_until {
                    one(&mut conn, &mut errors);
                }
                errors = 0;
                let (lat_us, elapsed) = timed(run_for, || one(&mut conn, &mut errors));
                Tally {
                    lat_us,
                    elapsed,
                    errors,
                    ..Tally::default()
                }
            })
        })
        .collect();
    start.wait();
    summarize(leader, join_all(workers), op.batch())
}

#[derive(Default)]
struct WriterLog {
    acks: Vec<(Instant, Instant)>,
    counter_acked: i64,
    counter_failed: i64,
    ring_acked: Vec<(u64, Vec<u8>)>,
    ring_failed: Vec<Vec<u8>>,
    redirects: u64,
    unknown: u64,
    errors: u64,
}

/// The failover writers, stopped and joined on every path so that none outlives its trial.
struct Writers {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<WriterLog>>,
}

impl Writers {
    fn finish(&mut self) -> Vec<WriterLog> {
        self.stop.store(true, Ordering::Relaxed);
        join_all(std::mem::take(&mut self.threads))
    }
}

impl Drop for Writers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Durable writers on one counter and one ring; the leader's process is killed mid-run.
/// Panics unless a write succeeded after the kill with nothing lost or duplicated.
fn failover_trial(nodes: &mut Nodes, trial: usize, cfg: &Config) {
    let g = RvGroup::start(nodes);
    let mut setup = RvClient::new(g.addrs.clone(), g.leader.clone());
    let ctr = setup
        .call_retry("create counter", |c| {
            c.create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "bench",
                "fo-ctr",
            ))
        })
        .object_id;
    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "bench", "fo-ring");
    ring_req.max_bytes = RING_BUDGET;
    ring_req.capacity = RING_BUDGET / 256;
    let ring = setup
        .call_retry("create ring", |c| c.create_or_open(&ring_req))
        .object_id;

    let stop = Arc::new(AtomicBool::new(false));
    let acked = Arc::new(AtomicU64::new(0));
    let threads = (0..FAILOVER_WRITERS)
        .map(|w| {
            let (stop, acked) = (Arc::clone(&stop), Arc::clone(&acked));
            let mut cli = RvClient::new(g.addrs.clone(), setup.target.clone());
            thread::spawn(move || {
                let mut log = WriterLog::default();
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let sent = Instant::now();
                    if cli.call(|c| c.counter_add(ctr, 1, true)).is_some() {
                        log.counter_acked += 1;
                        log.acks.push((sent, Instant::now()));
                        acked.fetch_add(1, Ordering::Relaxed);
                    } else {
                        log.counter_failed += 1;
                    }
                    let payload = format!("w{w}-{n}").into_bytes();
                    n += 1;
                    let sent = Instant::now();
                    match cli.call(|c| c.ring_append_batch(ring, &[&payload], true)) {
                        Some(r) => {
                            log.ring_acked.push((r.first_seq, payload));
                            log.acks.push((sent, Instant::now()));
                            acked.fetch_add(1, Ordering::Relaxed);
                        }
                        None => log.ring_failed.push(payload),
                    }
                }
                log.redirects = cli.redirects;
                log.unknown = cli.unknown;
                log.errors = cli.errors;
                log
            })
        })
        .collect();
    let mut writers = Writers { stop, threads };

    let wait_acks = |above: u64| {
        let deadline = Instant::now() + RETRY_FOR;
        while acked.load(Ordering::Relaxed) <= above && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
    };
    wait_acks(0);
    thread::sleep(cfg.failover_run);
    // Leadership may have moved since setup: confirm it with a ReadIndex read just before the kill.
    setup.call_retry("find the leader", |c| c.counter_get(ctr, false));
    let leader = g.node_of(&setup.target);
    nodes.ctl[leader as usize - 1].cmd("KILL");
    let killed = Instant::now();
    wait_acks(acked.load(Ordering::Relaxed) + FAILOVER_WRITERS as u64);
    thread::sleep(cfg.failover_run);
    let logs = writers.finish();

    let next = g.addrs[leader as usize % g.addrs.len()].clone();
    let mut audit = RvClient::new(g.addrs.clone(), next);
    let value = audit.call_retry("read counter", |c| c.counter_get(ctr, false));
    let mut items: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut from = 0;
    let deadline = Instant::now() + RETRY_FOR;
    loop {
        assert!(
            Instant::now() < deadline,
            "ring audit did not finish in {RETRY_FOR:?}"
        );
        let resp = audit.call_retry("read ring", |c| c.ring_fetch(ring, "audit", from, 0, 0, 0));
        items.extend(resp.items.into_iter().map(|it| (it.seq, it.payload)));
        if resp.next_seq >= resp.tail_seq {
            break;
        }
        from = resp.next_seq;
    }
    let new_leader = g.node_of(&audit.target);

    let mut acks: Vec<(Instant, Instant)> = logs.iter().flat_map(|l| l.acks.clone()).collect();
    acks.sort_by_key(|&(_, at)| at);
    let failover = acks
        .iter()
        .filter(|&&(sent, _)| sent >= killed)
        .map(|&(_, at)| at - killed)
        .min();
    let max_gap = acks
        .windows(2)
        .map(|w| w[1].1 - w[0].1)
        .max()
        .unwrap_or_default();
    let sum = |f: &dyn Fn(&WriterLog) -> i64| logs.iter().map(f).sum::<i64>();
    let counter_acked = sum(&|l| l.counter_acked);
    let counter_failed = sum(&|l| l.counter_failed);
    let ring_acked: Vec<&(u64, Vec<u8>)> = logs.iter().flat_map(|l| &l.ring_acked).collect();
    let ring_failed: HashSet<&Vec<u8>> = logs.iter().flat_map(|l| &l.ring_failed).collect();
    let acked_payloads: HashSet<&Vec<u8>> = ring_acked.iter().map(|(_, p)| p).collect();

    let ring_lost = ring_acked
        .iter()
        .filter(|(seq, p)| items.get(seq) != Some(p))
        .count() as i64;
    let mut seen = HashSet::new();
    let ring_dup = items
        .values()
        .filter(|p| !seen.insert(*p) || !(acked_payloads.contains(p) || ring_failed.contains(p)))
        .count() as i64;
    let losses = (counter_acked - value).max(0) + ring_lost;
    let duplicates = (value - counter_acked - counter_failed).max(0) + ring_dup;
    let unknown = sum(&|l| l.unknown as i64);
    let redirects = sum(&|l| l.redirects as i64);
    // Killing the leader must cost the writers something; if nothing noticed, it was not the leader.
    let disrupted = unknown + redirects > 0;
    let failover_ms = failover.map_or("none".into(), |d| format!("{:.2}", d.as_secs_f64() * 1e3));
    println!(
        "[trial={trial}] FAILOVER writers={FAILOVER_WRITERS} killed={leader} new_leader={new_leader} \
         failover_ms={failover_ms} max_ack_gap_ms={:.2} acked={} unknown={unknown} redirects={redirects} \
         errors={} counter_acked={counter_acked} counter_failed={counter_failed} counter={value} \
         ring_items={} losses={losses} duplicates={duplicates} disrupted={disrupted}",
        max_gap.as_secs_f64() * 1e3,
        acks.len(),
        sum(&|l| l.errors as i64),
        items.len(),
    );
    assert!(
        disrupted && failover.is_some() && losses == 0 && duplicates == 0,
        "lost or duplicated a write, never wrote after the kill, or killed a non-leader"
    );
}

/// Runs one cell or failover trial and stops the servers it started, returning its result and
/// the largest server peak RSS in KiB. A panic in it, or a server
/// that died under it, is printed as `FAILED` and kept in `failures`, and the run goes on. A lost
/// control channel still unwinds: `stop_all` panics on it, outside the catch.
fn attempt<T>(
    nodes: &mut Nodes,
    failures: &mut Vec<String>,
    what: &str,
    f: impl FnOnce(&mut Nodes) -> T,
) -> Option<(T, u64)> {
    let out = panic::catch_unwind(AssertUnwindSafe(|| f(nodes)));
    let panicked = out.as_ref().err().map(|p| {
        p.downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_else(|| "panicked".into())
    });
    let stopped = nodes.stop_all();
    if panicked.is_none()
        && let Ok(&rss) = stopped.as_ref()
    {
        return out.ok().map(|v| (v, rss));
    }
    let died = stopped.err();
    let why: Vec<String> = panicked.into_iter().chain(died).collect();
    println!("FAILED {what}: {}", why.join("; ").replace('\n', " | "));
    failures.push(what.to_owned());
    None
}

fn span(cells: &[&Cell], f: impl Fn(&Cell) -> f64) -> String {
    let v: Vec<f64> = cells.iter().map(|c| f(c)).collect();
    let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    format!("{lo:.0}-{hi:.0}")
}

fn drive(specs: &[(u64, String)], cfg: &Config) {
    let mut nodes = Nodes::connect(specs);
    let nats = nodes.nats.clone();
    println!("=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===");
    println!(
        "commit={} trials={} warmup_ms={} run_ms={} failover_trials={} durability=fdatasync \
         nats-server={} nats_sync_interval=always",
        build_commit(),
        cfg.trials,
        cfg.warmup.as_millis(),
        cfg.run_for.as_millis(),
        cfg.failover_trials,
        nats.as_deref().unwrap_or("skipped"),
    );
    nodes.rtt();

    let mut failures = Vec::new();
    if let Err(found) = &nodes.commits {
        println!("FAILED the build: {found}");
        failures.push(format!("the build ({found})"));
    }
    if let Err(found) = &nats {
        println!("NATS cells skipped: {found}");
        if cfg.require_nats {
            failures.push(format!("the NATS cells ({found})"));
        }
    }

    println!(
        "--- leader-kill failover, rvisor ({} trials) ---",
        cfg.failover_trials
    );
    for t in 1..=cfg.failover_trials {
        let what = format!("failover trial={t}");
        attempt(&mut nodes, &mut failures, &what, |n| {
            failover_trial(n, t, cfg);
        });
    }

    let mut results: HashMap<(System, Op, usize), Vec<Cell>> = HashMap::new();
    for trial in 1..=cfg.trials {
        for &op in cfg.ops {
            for &clients in cfg.clients {
                let mut systems = vec![System::Rvisor];
                if nats.is_ok() && op.nats_gap().is_none() {
                    systems.push(System::Nats);
                }
                if trial % 2 == 0 {
                    systems.reverse();
                }
                for sys in systems {
                    let what =
                        format!("trial={trial} system={} {op} clients={clients}", sys.name());
                    let cell = attempt(&mut nodes, &mut failures, &what, |n| match sys {
                        System::Rvisor => rv_cell(&RvGroup::start(n), op, clients, cfg),
                        System::Nats => nats_cell(&NatsGroup::start(n), op, clients, cfg),
                    });
                    let Some((mut cell, rss)) = cell else {
                        continue;
                    };
                    cell.peak_rss_kib = rss;
                    println!("{what} {cell}");
                    let calls = cell.samples as u64 + cell.errors;
                    let why = if cell.samples == 0 {
                        Some("no call succeeded".to_owned())
                    } else if cell.errors * 100 > calls * MAX_ERROR_PERCENT {
                        Some(format!("errors above {MAX_ERROR_PERCENT}% of calls"))
                    } else {
                        None
                    };
                    if let Some(why) = why {
                        println!("FAILED {what}: {why}");
                        failures.push(what);
                    }
                    results.entry((sys, op, clients)).or_default().push(cell);
                }
            }
        }
    }

    println!(
        "\n| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |"
    );
    println!("|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for &op in cfg.ops {
        for &clients in cfg.clients {
            for sys in [System::Rvisor, System::Nats] {
                let head = format!(
                    "| {} | {} | {} | {clients} | {} |",
                    op.name(),
                    op.size(),
                    op.batch(),
                    sys.name()
                );
                let Some(cells) = results.get(&(sys, op, clients)) else {
                    println!("{head} - | - | - | - | - | - | - | - | - | - |");
                    continue;
                };
                let cells: Vec<&Cell> = cells.iter().collect();
                let total = |f: fn(&Cell) -> u64| cells.iter().map(|c| f(c)).sum::<u64>();
                println!(
                    "{head} {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                    cells.len(),
                    span(&cells, |c| c.samples as f64),
                    span(&cells, |c| c.calls_per_s),
                    span(&cells, |c| c.msgs_per_s),
                    span(&cells, |c| c.p50_us as f64),
                    span(&cells, |c| c.p99_us as f64),
                    total(|c| c.redirects),
                    total(|c| c.unknown),
                    total(|c| c.errors),
                    cells.iter().map(|c| c.peak_rss_kib).max().unwrap_or(0) / 1024,
                );
            }
        }
    }
    for &op in cfg.ops {
        if let Some(gap) = op.nats_gap() {
            println!("- {} on NATS: {gap}.", op.name());
        }
    }
    println!(
        "- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 \
         and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is \
         the largest. A trial with errors in more than {MAX_ERROR_PERCENT}% of its calls is in the \
         range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials."
    );
    if let Err(found) = &nats {
        println!("- NATS cells skipped: {found}.");
    }

    for c in &mut nodes.ctl {
        if let Err(e) = c.try_cmd("DONE") {
            failures.push(e);
        }
    }
    println!("failures={}", failures.len());
    for f in &failures {
        println!("- FAILED {f}");
    }
    assert!(
        failures.is_empty(),
        "{} failed; see the FAILED lines",
        failures.len()
    );
}

// ============================================================================
// Local mode and entry points
// ============================================================================

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "rvisor-data-multihost-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Three node agents, each this bench binary re-run as `multihost_node` on `127.0.0.1:0`.
struct LocalNodes {
    agents: Vec<ChildGuard>,
    specs: Vec<(u64, String)>,
    _dir: TempDirGuard,
}

impl LocalNodes {
    fn spawn(tag: &str) -> Self {
        let dir = TempDirGuard::new(tag);
        let exe = env::current_exe().expect("bench binary path");
        let mut agents = Vec::new();
        for id in 1..=NODES {
            let mut cmd = Command::new(&exe);
            cmd.arg("multihost_node")
                .env("RVISOR_NODE_ID", id.to_string())
                .env("RVISOR_LISTEN", "127.0.0.1:0")
                .env("RVISOR_DATA_DIR", dir.0.join(format!("n{id}")))
                .env("RVISOR_ADDR_FILE", dir.0.join(format!("n{id}.addr")))
                .env_remove("RVISOR_BENCH_NODES");
            agents.push(
                ChildGuard::spawn(cmd, dir.0.join(format!("n{id}.log"))).expect("spawn agent"),
            );
        }
        let specs = (1..=NODES)
            .zip(&mut agents)
            .map(|(id, a)| {
                let file = dir.0.join(format!("n{id}.addr"));
                let addr = wait_for(a, "agent addr file", || read_trimmed(&file))
                    .unwrap_or_else(|e| panic!("node {id}: {e}"));
                (id, addr)
            })
            .collect();
        Self {
            agents,
            specs,
            _dir: dir,
        }
    }
}

impl Drop for LocalNodes {
    /// An agent closes its servers when the driver's channel closes; give it time to do so.
    fn drop(&mut self) {
        for a in &mut self.agents {
            a.wait_for_exit(Duration::from_secs(10));
        }
    }
}

fn run_local(cfg: &Config, tag: &str) {
    let mut local = LocalNodes::spawn(tag);
    drive(&local.specs, cfg);
    for (id, a) in (1..=NODES).zip(&mut local.agents) {
        let st = a.wait_for_exit(Duration::from_secs(30));
        assert!(
            st.is_some_and(|s| s.success()),
            "node {id} exit {st:?}:\n{}",
            a.log_tail()
        );
    }
}

#[allow(dead_code)]
pub(crate) fn run_smoke() {
    let dir = TempDirGuard::new("smoke");
    let mut threads = Vec::new();
    for id in 1..=NODES {
        let node_dir = dir.0.join(format!("n{id}"));
        let addr_file = dir.0.join(format!("n{id}.addr"));
        threads.push(thread::spawn(move || {
            run_node_with(id, "127.0.0.1:0", node_dir, Some(&addr_file))
        }));
    }
    let specs: Vec<(u64, String)> = (1..=NODES)
        .zip(&threads)
        .map(|(id, h)| {
            let file = dir.0.join(format!("n{id}.addr"));
            let deadline = Instant::now() + STARTUP;
            loop {
                if let Some(addr) = read_trimmed(&file) {
                    return (id, addr);
                }
                assert!(
                    !h.is_finished() && Instant::now() < deadline,
                    "smoke node {id} did not publish its addr file within {STARTUP:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        })
        .collect();
    let drive_res = panic::catch_unwind(AssertUnwindSafe(|| drive(&specs, &SMOKE)));
    if drive_res.is_err() {
        for (_, addr) in &specs {
            let _ = TcpStream::connect(addr);
        }
    }
    let mut node_errs = Vec::new();
    for (id, h) in (1..=NODES).zip(threads) {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => node_errs.push(format!("node {id}: {e}")),
            Err(_) => node_errs.push(format!("node {id} panicked")),
        }
    }
    if let Err(payload) = drive_res {
        panic::resume_unwind(payload);
    }
    assert!(node_errs.is_empty(), "smoke nodes failed: {node_errs:?}");
}

fn multihost_local() {
    run_local(&full(), "local");
}

/// A node machine: `RVISOR_NODE_ID`, `RVISOR_LISTEN=<ip:port>`, `RVISOR_DATA_DIR`.
fn multihost_node() {
    if let Err(e) = run_node() {
        panic!("bench node: {e}");
    }
}

/// The driver machine: `RVISOR_BENCH_NODES=1=<ip:port>,2=<ip:port>,3=<ip:port>`.
fn multihost_driver() {
    let spec = env_var("RVISOR_BENCH_NODES").expect("RVISOR_BENCH_NODES is required");
    assert!(
        env_var("RVISOR_BENCH_COMMIT").is_some(),
        "RVISOR_BENCH_COMMIT must name the commit the nodes and the driver were built from"
    );
    let specs: Vec<(u64, String)> = spec
        .split(',')
        .map(|s| {
            let (id, addr) = s
                .split_once('=')
                .expect("RVISOR_BENCH_NODES: <id>=<ip:port>");
            (id.parse().expect("node id"), addr.to_owned())
        })
        .collect();
    let ids: Vec<u64> = specs.iter().map(|s| s.0).collect();
    assert_eq!(
        ids,
        [1, 2, 3],
        "RVISOR_BENCH_NODES lists nodes 1, 2, 3 in order"
    );
    drive(&specs, &full());
}

fn main() {
    let args: Vec<String> = env::args().skip(1).filter(|a| a != "--bench").collect();
    match args.as_slice() {
        [] => {
            println!("SKIP multihost_node: multi-host role (see MULTIHOST.md)");
            println!("SKIP multihost_driver: multi-host role (see MULTIHOST.md)");
            if nats_server_bin().is_some() {
                multihost_local();
            } else {
                println!(
                    "SKIP multihost_local: nats-server not found in PATH or {NATS_FALLBACKS:?} (pass `multihost_local` explicitly to require it)"
                );
            }
        }
        [case] if case == "multihost_local" => multihost_local(),
        [case] if case == "multihost_node" => multihost_node(),
        [case] if case == "multihost_driver" => multihost_driver(),
        _ => {
            eprintln!(
                "unknown multihost bench argument: {}\nvalid cases: multihost_local, multihost_node, multihost_driver",
                args.join(" ")
            );
            std::process::exit(1);
        }
    }
}
