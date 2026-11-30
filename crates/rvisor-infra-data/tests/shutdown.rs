#![forbid(unsafe_code)]
#![cfg(unix)]

//! `rvisor-infra-data` under `SIGTERM`: a single node in every durability mode, the bounds on
//! the exit, a rolling restart of a three-process Raft cluster under load, and (ignored, a
//! benchmark) the write gap clients see when the leader gets `SIGTERM` against `SIGKILL`.
//!
//! Clients here never resend a non-idempotent request after an ambiguous failure: a request is
//! acknowledged, cleanly refused (`Draining`, `NotLeader`, or no connection: not applied, so it
//! is sent again), or counted as unknown and dropped.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataError, FRAME_HEADER_LEN, ObjectKind, Opcode, RawFrameHeader,
    StatusCode,
};

const WRITERS: usize = 4;
const RETRY_FOR: Duration = Duration::from_secs(30);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-shutdown-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A server process with its stderr in a file; killed and reaped on drop.
struct Proc {
    child: Child,
    exit: Option<ExitStatus>,
    stderr: PathBuf,
}

impl Proc {
    fn spawn(mut cmd: Command, stderr: PathBuf) -> Self {
        let log = fs::File::create(&stderr).expect("create stderr log");
        let child = cmd
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn rvisor-infra-data");
        Self {
            child,
            exit: None,
            stderr,
        }
    }

    fn signal(&self, sig: &str) {
        let status = Command::new("kill")
            .arg(sig)
            .arg(self.child.id().to_string())
            .status()
            .expect("run kill on a tracked pid");
        assert!(status.success(), "kill {sig} failed: {status}");
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().expect("try_wait");
        }
        self.exit
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while self.exited().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        self.exit
    }

    fn kill(&mut self) {
        if self.exited().is_none() {
            let _ = self.child.kill();
            self.exit = self.child.wait().ok();
        }
    }

    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Wait for `proc` to publish `addr_file`; `None` if it exited first.
fn published_addr(proc: &mut Proc, addr_file: &Path) -> Option<String> {
    wait_for("addr file", RETRY_FOR, || {
        if let Ok(s) = fs::read_to_string(addr_file)
            && !s.trim().is_empty()
        {
            return Some(Some(s.trim().to_owned()));
        }
        proc.exited().map(|_| None)
    })
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

// --- clients ---

enum Outcome<T> {
    Acked(T),
    /// Not applied, and the server said so: safe to send again.
    Refused,
    Unknown(DataError),
}

/// Follows `NotLeader` hints, leaves a node that says `Draining`, walks the member list when a
/// node is gone.
struct Client {
    addrs: Vec<String>,
    target: usize,
    conn: Option<DataClient>,
    /// A node that said `Draining`: hints naming it are not followed for a while.
    shunned: Option<(usize, Instant)>,
    /// Where the last unknown outcome came from.
    failed_on: usize,
    draining: u64,
    redirects: u64,
}

impl Client {
    fn new(addrs: &[String], target: usize) -> Self {
        Self {
            addrs: addrs.to_vec(),
            target,
            conn: None,
            shunned: None,
            failed_on: target,
            draining: 0,
            redirects: 0,
        }
    }

    fn is_shunned(&self, node: usize) -> bool {
        self.shunned
            .is_some_and(|(n, until)| n == node && Instant::now() < until)
    }

    fn rotate(&mut self) {
        self.conn = None;
        for step in 1..=self.addrs.len() {
            let next = (self.target + step) % self.addrs.len();
            if !self.is_shunned(next) {
                self.target = next;
                return;
            }
        }
        // Every node is draining (a single node): come back later.
        thread::sleep(Duration::from_millis(20));
    }

    fn attempt<T>(
        &mut self,
        op: &mut impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> Outcome<T> {
        if self.conn.is_none() {
            let Ok(conn) = DataClient::connect_str(&self.addrs[self.target]) else {
                self.rotate();
                return Outcome::Refused;
            };
            let timeout = Some(Duration::from_secs(10));
            conn.set_timeouts(timeout, timeout).expect("set timeouts");
            self.conn = Some(conn);
        }
        match op(self.conn.as_mut().expect("connected")) {
            Ok(v) => Outcome::Acked(v),
            Err(DataError::NotLeader { leader_addr, .. }) => {
                self.redirects += 1;
                match self.addrs.iter().position(|a| *a == leader_addr) {
                    Some(hint) if hint != self.target && !self.is_shunned(hint) => {
                        self.target = hint;
                        self.conn = None;
                    }
                    _ => self.rotate(),
                }
                Outcome::Refused
            }
            Err(DataError::Draining(_)) => {
                self.draining += 1;
                self.shunned = Some((self.target, Instant::now() + Duration::from_secs(1)));
                self.rotate();
                Outcome::Refused
            }
            Err(err) => {
                self.failed_on = self.target;
                self.rotate();
                Outcome::Unknown(err)
            }
        }
    }

    /// One non-idempotent request: sent again only after a clean refusal. `None` once `stop`
    /// is set while it is still being refused.
    fn write<T>(
        &mut self,
        stop: &AtomicBool,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> Option<Result<T, DataError>> {
        let deadline = Instant::now() + RETRY_FOR;
        loop {
            match self.attempt(&mut op) {
                Outcome::Acked(v) => return Some(Ok(v)),
                Outcome::Unknown(err) => return Some(Err(err)),
                Outcome::Refused if stop.load(Ordering::Relaxed) => return None,
                Outcome::Refused => {
                    assert!(Instant::now() < deadline, "refused for {RETRY_FOR:?}");
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    /// A setup request on a quiet cluster: any failure but a clean refusal is a test failure.
    fn must<T>(
        &mut self,
        what: &str,
        op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> T {
        match self.write(&AtomicBool::new(false), op) {
            Some(Ok(v)) => v,
            Some(Err(err)) => panic!("{what}: {err}"),
            None => unreachable!(),
        }
    }

    /// An idempotent request, retried through any failure.
    fn read<T>(
        &mut self,
        what: &str,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> T {
        let deadline = Instant::now() + RETRY_FOR;
        loop {
            match self.attempt(&mut op) {
                Outcome::Acked(v) => return v,
                Outcome::Unknown(err) => {
                    assert!(Instant::now() < deadline, "{what} kept failing: {err}");
                }
                Outcome::Refused => {
                    assert!(
                        Instant::now() < deadline,
                        "{what} refused for {RETRY_FOR:?}"
                    );
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

struct Ack {
    at: Instant,
    node: usize,
}

struct Unknown {
    at: Instant,
    node: usize,
    err: String,
}

#[derive(Default)]
struct Tally {
    counter_acked: i64,
    counter_unknown: i64,
    ring_acked: Vec<(u64, Vec<u8>)>,
    ring_unknown: Vec<Vec<u8>>,
    acks: Vec<Ack>,
    unknown: Vec<Unknown>,
    draining: u64,
    redirects: u64,
}

struct Load {
    stop: Arc<AtomicBool>,
    acked: Arc<AtomicU64>,
    writers: Vec<JoinHandle<Tally>>,
}

impl Load {
    /// `WRITERS` clients alternating a durable `CounterAdd(+1)` and a durable one-item
    /// `RingAppend` of a unique payload.
    fn start(addrs: &[String], target: usize, ctr: u64, ring: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let acked = Arc::new(AtomicU64::new(0));
        let writers = (0..WRITERS)
            .map(|w| {
                let (stop, acked) = (Arc::clone(&stop), Arc::clone(&acked));
                let mut cli = Client::new(addrs, target);
                thread::spawn(move || {
                    let mut t = Tally::default();
                    for n in 0u64.. {
                        let Some(res) = cli.write(&stop, |c| c.counter_add(ctr, 1, true)) else {
                            break;
                        };
                        let at = Instant::now();
                        match res {
                            Ok(_) => {
                                t.counter_acked += 1;
                                t.acks.push(Ack {
                                    at,
                                    node: cli.target,
                                });
                                acked.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(err) => {
                                t.counter_unknown += 1;
                                t.unknown.push(Unknown {
                                    at,
                                    node: cli.failed_on,
                                    err: err.to_string(),
                                });
                            }
                        }
                        let payload = format!("w{w}-{n}").into_bytes();
                        let Some(res) =
                            cli.write(&stop, |c| c.ring_append_batch(ring, &[&payload], true))
                        else {
                            break;
                        };
                        let at = Instant::now();
                        match res {
                            Ok(r) => {
                                t.ring_acked.push((r.first_seq, payload));
                                t.acks.push(Ack {
                                    at,
                                    node: cli.target,
                                });
                                acked.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(err) => {
                                t.ring_unknown.push(payload);
                                t.unknown.push(Unknown {
                                    at,
                                    node: cli.failed_on,
                                    err: err.to_string(),
                                });
                            }
                        }
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    t.draining = cli.draining;
                    t.redirects = cli.redirects;
                    t
                })
            })
            .collect();
        Self {
            stop,
            acked,
            writers,
        }
    }

    fn acked(&self) -> u64 {
        self.acked.load(Ordering::Relaxed)
    }

    fn wait_acked(&self, at_least: u64, what: &str) {
        wait_for(what, RETRY_FOR, || (self.acked() >= at_least).then_some(()));
    }

    fn finish(self) -> Vec<Tally> {
        self.stop.store(true, Ordering::Relaxed);
        self.writers
            .into_iter()
            .map(|w| w.join().expect("writer thread"))
            .collect()
    }
}

struct Verdict {
    counter: i64,
    counter_acked: i64,
    ring_items: usize,
    ring_acked: usize,
    unknown: usize,
    lost: i64,
    duplicated: i64,
}

/// Read the counter and the whole ring back and hold them against what the writers saw.
fn audit(cli: &mut Client, ctr: u64, ring: u64, tallies: &[Tally]) -> Verdict {
    let counter = cli.read("read counter", |c| c.counter_get(ctr, false));
    let mut items: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut from = 0;
    loop {
        let resp = cli.read("read ring", |c| c.ring_fetch(ring, "audit", from, 0, 0, 0));
        items.extend(resp.items.into_iter().map(|it| (it.seq, it.payload)));
        if resp.next_seq >= resp.tail_seq {
            break;
        }
        from = resp.next_seq;
    }

    let counter_acked: i64 = tallies.iter().map(|t| t.counter_acked).sum();
    let counter_unknown: i64 = tallies.iter().map(|t| t.counter_unknown).sum();
    let ring_acked: Vec<&(u64, Vec<u8>)> = tallies.iter().flat_map(|t| &t.ring_acked).collect();
    let sent: HashSet<&Vec<u8>> = ring_acked
        .iter()
        .map(|(_, p)| p)
        .chain(tallies.iter().flat_map(|t| &t.ring_unknown))
        .collect();
    let ring_lost = ring_acked
        .iter()
        .filter(|(seq, p)| items.get(seq) != Some(p))
        .count() as i64;
    let mut seen = HashSet::new();
    let ring_dup = items
        .values()
        .filter(|p| !seen.insert(*p) || !sent.contains(p))
        .count() as i64;
    Verdict {
        counter,
        counter_acked,
        ring_items: items.len(),
        ring_acked: ring_acked.len(),
        unknown: tallies.iter().map(|t| t.unknown.len()).sum(),
        lost: (counter_acked - counter).max(0) + ring_lost,
        duplicated: (counter - counter_acked - counter_unknown).max(0) + ring_dup,
    }
}

// --- single node ---

struct Single {
    dir: TempDir,
    runs: u32,
    durability: &'static str,
}

impl Single {
    fn new(label: &str, durability: &'static str) -> Self {
        Self {
            dir: TempDir::new(label),
            runs: 0,
            durability,
        }
    }

    fn start(&mut self, extra: &[&str]) -> (Proc, Vec<String>) {
        self.runs += 1;
        let addr_file = self.dir.0.join(format!("addr-{}", self.runs));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-data"));
        cmd.arg("--state-dir")
            .arg(self.dir.0.join("state"))
            .args(["--durability", self.durability])
            .arg("--addr-file")
            .arg(&addr_file)
            .args(extra);
        let mut proc = Proc::spawn(cmd, self.dir.0.join(format!("stderr-{}", self.runs)));
        let addr = published_addr(&mut proc, &addr_file)
            .unwrap_or_else(|| panic!("server exited at startup: {}", proc.stderr()));
        (proc, vec![addr])
    }
}

fn named(kind: ObjectKind, name: &str) -> CreateOrOpenReq {
    CreateOrOpenReq::named(kind, "app", name)
}

fn read_frame_header(stream: &mut TcpStream) -> RawFrameHeader {
    let mut hdr = [0u8; FRAME_HEADER_LEN];
    stream.read_exact(&mut hdr).expect("read frame header");
    RawFrameHeader::decode(&hdr)
}

/// SIGTERM under load: exit 0, no unknown outcome, and after a restart on the same state
/// directory every acknowledged write is there exactly once. The writes carry `FLAG_DURABLE`:
/// without it (and without `durable_default`) a single node never logs a write at all, so no
/// restart keeps it. In `buffered` mode the acknowledgement does not wait for the disk either.
fn single_node_sigterm_under_load(durability: &'static str) {
    let mut node = Single::new(durability, durability);
    let (mut proc, addrs) = node.start(&[]);
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin.must("counter", |c| {
        c.create_or_open(&named(ObjectKind::Counter, "hits"))
    });
    let ring = admin.must("ring", |c| {
        c.create_or_open(&named(ObjectKind::Ring, "events"))
    });
    let quiet = admin.must("ring", |c| {
        c.create_or_open(&named(ObjectKind::Ring, "quiet"))
    });

    // Parked in a long-poll, idle after one request, and stuck half-way through a header.
    let parked = {
        let mut c = DataClient::connect_str(&addrs[0]).expect("connect long-poll client");
        let quiet = quiet.object_id;
        thread::spawn(move || {
            c.ring_fetch(quiet, "parked", 0, 0, 0, 60_000)
                .map(|r| r.items.len())
        })
    };
    let mut idle = DataClient::connect_str(&addrs[0]).expect("connect idle client");
    idle.ping(1).expect("ping");
    let mut half = TcpStream::connect(&addrs[0]).expect("connect half-frame client");
    half.write_all(b"RVDT\x01\x00")
        .expect("write half a header");

    let load = Load::start(&addrs, 0, ctr.object_id, ring.object_id);
    load.wait_acked(400, "load before SIGTERM");
    let sent = Instant::now();
    proc.signal("-TERM");
    let status = proc
        .wait_exit(Duration::from_secs(10))
        .unwrap_or_else(|| panic!("no exit after SIGTERM: {}", proc.stderr()));
    let exit = sent.elapsed();
    let tallies = load.finish();
    assert_eq!(status.code(), Some(0), "stderr: {}", proc.stderr());

    let unknown: Vec<&str> = tallies
        .iter()
        .flat_map(|t| t.unknown.iter().map(|u| u.err.as_str()))
        .collect();
    assert!(unknown.is_empty(), "unknown outcomes: {unknown:?}");
    // A writer the host starves through the whole drain never sends during it.
    assert!(
        tallies.iter().any(|t| t.draining > 0),
        "no writer was told Draining"
    );
    match parked.join().expect("long-poll client") {
        Ok(0) | Err(DataError::Draining(_)) => {}
        other => panic!("parked long-poll: {other:?}"),
    }
    // The idle connection was closed, yet its next request reads the shutdown notice.
    assert!(matches!(
        idle.counter_add(ctr.object_id, 1, true),
        Err(DataError::Draining(_))
    ));
    // Having taken the notice, the client sends nothing more on that connection.
    assert!(matches!(idle.ping(2), Err(DataError::Draining(_))));
    let notice = read_frame_header(&mut half);
    assert_eq!(
        (notice.status, notice.stream_id, notice.opcode),
        (StatusCode::Draining as u16, 0, Opcode::Ping as u16)
    );

    let acked: u64 = tallies.iter().map(|t| t.acks.len() as u64).sum();
    eprintln!("single {durability}: acked={acked} exit_ms={:.1}", ms(exit));
    if durability == "memory" {
        return;
    }
    let (_proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    let v = audit(&mut cli, ctr.object_id, ring.object_id, &tallies);
    assert_eq!((v.lost, v.duplicated), (0, 0));
    assert_eq!(v.counter, v.counter_acked);
    assert_eq!(v.ring_items, v.ring_acked);
}

#[test]
fn sigterm_single_node_memory() {
    single_node_sigterm_under_load("memory");
}

#[test]
fn sigterm_single_node_buffered() {
    single_node_sigterm_under_load("buffered");
}

#[test]
fn sigterm_single_node_fdatasync() {
    single_node_sigterm_under_load("fdatasync");
}

#[test]
fn sigint_stops_cleanly_too() {
    let mut node = Single::new("sigint", "buffered");
    let (mut proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    let ctr = cli.must("counter", |c| {
        c.create_or_open(&named(ObjectKind::Counter, "hits"))
    });
    cli.must("add", |c| c.counter_add(ctr.object_id, 5, true));
    proc.signal("-INT");
    let status = proc
        .wait_exit(Duration::from_secs(10))
        .expect("exit after SIGINT");
    assert_eq!(status.code(), Some(0), "stderr: {}", proc.stderr());
    let (_proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    assert_eq!(cli.read("get", |c| c.counter_get(ctr.object_id, false)), 5);
}

/// A client that asks for far more than it reads leaves its connection thread blocked in
/// `write`, which no drain can finish. It connects to the member `target` picks once the value
/// it asks for is written.
fn stuck_client(
    addrs: &[String],
    cli: &mut Client,
    target: impl FnOnce(&mut Client) -> usize,
) -> (DataClient, usize) {
    // Both are idempotent, so they are retried through a leader lost to a slow disk.
    let dict = cli.read("dict", |c| {
        c.create_or_open(&named(ObjectKind::Dict, "big"))
    });
    let value = vec![7u8; 1 << 20];
    cli.read("put", |c| {
        c.dict_put(dict.object_id, &[(b"k", &value)], false)
    });
    let idx = target(cli);
    let mut stuck = DataClient::connect_str(&addrs[idx]).expect("connect stuck client");
    let mut req = Vec::new();
    req.extend_from_slice(&dict.object_id.to_le_bytes());
    req.extend_from_slice(&1u32.to_le_bytes());
    req.extend_from_slice(&1u32.to_le_bytes());
    req.push(b'k');
    for _ in 0..256 {
        stuck
            .send_pipelined(Opcode::DictGet, 0, &req)
            .expect("queue DictGet");
    }
    stuck.flush().expect("send DictGets");
    // Let the server fill both socket buffers.
    thread::sleep(Duration::from_millis(300));
    (stuck, idx)
}

/// The deadline: a stuck client cannot hold the process, and what was acknowledged before the
/// deadline is flushed even though the stop is not clean.
#[test]
fn sigterm_deadline_bounds_the_exit_and_still_flushes() {
    let mut node = Single::new("deadline", "buffered");
    let (mut proc, addrs) = node.start(&["--shutdown-timeout-ms", "400"]);
    let mut cli = Client::new(&addrs, 0);
    let ctr = cli.must("counter", |c| {
        c.create_or_open(&named(ObjectKind::Counter, "hits"))
    });
    for _ in 0..100 {
        cli.must("add", |c| c.counter_add(ctr.object_id, 1, true));
    }
    let _stuck = stuck_client(&addrs, &mut cli, |_| 0);

    let sent = Instant::now();
    proc.signal("-TERM");
    let status = proc
        .wait_exit(Duration::from_secs(10))
        .unwrap_or_else(|| panic!("no exit at the deadline: {}", proc.stderr()));
    let exit = sent.elapsed();
    eprintln!("deadline: exit_ms={:.1}", ms(exit));
    assert_eq!(status.code(), Some(1), "stderr: {}", proc.stderr());
    assert!(
        exit >= Duration::from_millis(400),
        "exited before the deadline"
    );
    // 400 ms of drain plus the 1 s the final flush is allowed. A thread inside `fdatasync` holds
    // the exit until the call returns, which on a loaded host has taken over a second more.
    assert!(
        exit < Duration::from_millis(1_400 + 3_000),
        "exit took {exit:?}: {}",
        proc.stderr()
    );
    assert!(proc.stderr().contains("shutdown was not clean"));

    let (_proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    assert_eq!(
        cli.read("get", |c| c.counter_get(ctr.object_id, false)),
        100
    );
}

#[test]
fn second_sigterm_exits_at_once() {
    let mut node = Single::new("twice", "memory");
    let (mut proc, addrs) = node.start(&["--shutdown-timeout-ms", "60000"]);
    let mut cli = Client::new(&addrs, 0);
    let _stuck = stuck_client(&addrs, &mut cli, |_| 0);

    proc.signal("-TERM");
    assert!(
        proc.wait_exit(Duration::from_millis(500)).is_none(),
        "the drain should be waiting on the stuck client"
    );
    proc.signal("-TERM");
    let status = proc
        .wait_exit(Duration::from_secs(5))
        .unwrap_or_else(|| panic!("no exit after the second SIGTERM: {}", proc.stderr()));
    assert_eq!(status.code(), Some(1));
}

// --- three-process Raft cluster ---

struct Member {
    id: u64,
    proc: Proc,
    client: String,
    raft: String,
    starts: u32,
}

/// Three `rvisor-infra-data --node-id` processes. They start on ephemeral ports and find each
/// other through addr files; a restarted member has to come back on the addresses its peers
/// hold, so it binds the two ports it was given the first time.
struct Cluster {
    dir: TempDir,
    members: Vec<Member>,
}

impl Cluster {
    fn start(label: &str) -> Self {
        Self::start_with_args(label, &[])
    }

    fn start_with_args(label: &str, extra: &[&str]) -> Self {
        let dir = TempDir::new(label);
        let file = |id: u64, kind: &str| dir.0.join(format!("node-{id}.{kind}"));
        let ids = [1u64, 2, 3];
        let mut procs: Vec<Proc> = ids
            .iter()
            .map(|&id| {
                let mut cmd = Self::base_cmd(&dir, id);
                cmd.args(extra)
                    .arg("--addr-file")
                    .arg(file(id, "addr"))
                    .arg("--raft-addr-file")
                    .arg(file(id, "raft"));
                for peer in ids.iter().filter(|&&p| p != id) {
                    cmd.arg("--raft-peer").arg(format!(
                        "{peer}=@{},@{}",
                        file(*peer, "raft").display(),
                        file(*peer, "addr").display()
                    ));
                }
                Proc::spawn(cmd, file(id, "stderr-1"))
            })
            .collect();
        let members = ids
            .iter()
            .zip(procs.drain(..))
            .map(|(&id, mut proc)| {
                let mut addr = |kind: &str| {
                    published_addr(&mut proc, &file(id, kind))
                        .unwrap_or_else(|| panic!("node {id} exited: {}", proc.stderr()))
                };
                let (client, raft) = (addr("addr"), addr("raft"));
                Member {
                    id,
                    proc,
                    client,
                    raft,
                    starts: 1,
                }
            })
            .collect();
        Self { dir, members }
    }

    fn base_cmd(dir: &TempDir, id: u64) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-data"));
        cmd.arg("--node-id")
            .arg(id.to_string())
            .arg("--state-dir")
            .arg(dir.0.join(format!("state-{id}")))
            .args(["--durability", "fdatasync", "--region", "us-east"]);
        cmd
    }

    fn addrs(&self) -> Vec<String> {
        self.members.iter().map(|m| m.client.clone()).collect()
    }

    /// Start member `idx` again on its state directory and its two addresses. Another process
    /// on this host may hold one of the ports for a moment, so a failed bind is tried again.
    fn restart(&mut self, idx: usize) {
        for _ in 0..50 {
            let m = &self.members[idx];
            let starts = m.starts + 1;
            let addr_file = self.dir.0.join(format!("node-{}.addr-{starts}", m.id));
            let mut cmd = Self::base_cmd(&self.dir, m.id);
            cmd.args(["--listen", &m.client, "--raft-listen", &m.raft])
                .arg("--addr-file")
                .arg(&addr_file);
            for peer in self.members.iter().filter(|p| p.id != m.id) {
                cmd.arg("--raft-peer")
                    .arg(format!("{}={},{}", peer.id, peer.raft, peer.client));
            }
            let stderr = self.dir.0.join(format!("node-{}.stderr-{starts}", m.id));
            let mut proc = Proc::spawn(cmd, stderr);
            let up = published_addr(&mut proc, &addr_file).is_some();
            let m = &mut self.members[idx];
            m.starts = starts;
            if up {
                m.proc = proc;
                return;
            }
            let err = proc.stderr();
            assert!(
                err.contains("failed to bind"),
                "node {} restart: {err}",
                m.id
            );
            thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "node {} could not bind its addresses again",
            self.members[idx].id
        );
    }

    fn stderr(&self) -> String {
        self.members
            .iter()
            .map(|m| format!("--- node {} ---\n{}", m.id, m.proc.stderr()))
            .collect()
    }
}

/// The leader as a linearizable read finds it. It can move again at any time.
fn find_leader(cli: &mut Client, ctr: u64) -> usize {
    cli.read("find the leader", |c| c.counter_get(ctr, false));
    cli.target
}

/// Every member gets SIGTERM and is started again, the leader first, while four clients write.
/// Nothing acknowledged is lost, nothing is applied twice, no request sent to a member that was
/// shutting down ends with an unknown outcome (other than a leader deposed by a slow disk, which
/// is counted and printed), and a session opened before the restarts keeps its ephemeral object.
#[test]
fn raft_rolling_restart_under_load_loses_nothing() {
    let mut cluster = Cluster::start("rolling");
    let addrs = cluster.addrs();
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin
        .read("counter", |c| {
            c.create_or_open(&named(ObjectKind::Counter, "hits"))
        })
        .object_id;
    let ring = admin
        .read("ring", |c| {
            c.create_or_open(&named(ObjectKind::Ring, "events"))
        })
        .object_id;
    let (session, _) = admin.must("session", |c| c.open_session(120_000, "rolling"));
    let ephemeral = admin
        .must("ephemeral counter", |c| {
            c.create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Counter,
                "app",
                session,
            ))
        })
        .object_id;
    admin.must("write ephemeral", |c| c.counter_add(ephemeral, 7, true));

    let began = Instant::now();
    let load = Load::start(&addrs, admin.target, ctr, ring);
    load.wait_acked(100, "load before the first restart");

    // (member, SIGTERM sent, member serving again)
    let mut windows: Vec<(usize, Instant, Instant)> = Vec::new();
    let leader = find_leader(&mut admin, ctr);
    let order = [leader, (leader + 1) % 3, (leader + 2) % 3];
    for idx in order {
        let was_leader = find_leader(&mut admin, ctr) == idx;
        let m = &mut cluster.members[idx];
        let sent = Instant::now();
        m.proc.signal("-TERM");
        let status = m.proc.wait_exit(Duration::from_secs(10));
        let exit = sent.elapsed();
        let code = status.and_then(|s| s.code());
        assert_eq!(code, Some(0), "node {}: {}", m.id, m.proc.stderr());
        let id = m.id;
        cluster.restart(idx);

        // The member is back once it has applied everything acknowledged before it returned.
        let floor = admin.read("read counter", |c| c.counter_get(ctr, false));
        wait_for("restarted member catches up", RETRY_FOR, || {
            let mut c = DataClient::connect_str(&addrs[idx]).ok()?;
            (c.counter_get(ctr, true).ok()? >= floor).then_some(())
        });
        windows.push((idx, sent, Instant::now()));
        eprintln!(
            "rolling: node={id} was_leader={was_leader} sigterm_at_ms={:.0} exit_ms={:.1} back_ms={:.1}",
            ms(sent - began),
            ms(exit),
            ms(sent.elapsed())
        );
        load.wait_acked(load.acked() + 100, "load after a restart");
    }

    let tallies = load.finish();
    let v = audit(&mut admin, ctr, ring, &tallies);
    let draining: u64 = tallies.iter().map(|t| t.draining).sum();
    let redirects: u64 = tallies.iter().map(|t| t.redirects).sum();
    let unknown: Vec<&Unknown> = tallies.iter().flat_map(|t| &t.unknown).collect();
    let in_window = |u: &Unknown, same_node: bool| {
        windows
            .iter()
            .any(|&(idx, from, to)| (u.node == idx) == same_node && from <= u.at && u.at <= to)
    };
    // From a member between its SIGTERM and its return: the shutdown's doing, unless it is the
    // ambiguous leadership-loss error (`not leader` / `OutcomeUnknown` "leadership was lost") of
    // a leader that lost its quorum to a slow disk (issue 301); the stop itself never deposes a
    // leader, it stops the node once no request is dispatching.
    let (deposed_in_window, from_shutdown): (Vec<String>, Vec<String>) = unknown
        .iter()
        .filter(|u| in_window(u, true))
        .map(|u| format!("node {}: {}", cluster.members[u.node].id, u.err))
        .partition(|e| is_deposed_unknown(e));
    // From another member while one was away: a leader that lost its quorum to a slow disk.
    let beside_shutdown = unknown.iter().filter(|u| in_window(u, false)).count();
    eprintln!(
        "rolling: counter={} acked={} ring_items={} ring_acked={} unknown={} unknown_from_shutdown={} \
         deposed_in_window={} unknown_on_other_members_meanwhile={beside_shutdown} draining={draining} \
         redirects={redirects} lost={} duplicated={}",
        v.counter,
        v.counter_acked,
        v.ring_items,
        v.ring_acked,
        v.unknown,
        from_shutdown.len(),
        deposed_in_window.len(),
        v.lost,
        v.duplicated
    );
    for u in &unknown {
        eprintln!(
            "rolling: unknown at_ms={:.0} on node {}: {}",
            ms(u.at - began),
            cluster.members[u.node].id,
            u.err
        );
    }
    assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
    assert!(from_shutdown.is_empty(), "{from_shutdown:?}");
    assert!(draining > 0, "no client was told Draining by the leader");
    if v.unknown == 0 {
        assert_eq!(v.counter, v.counter_acked);
        assert_eq!(v.ring_items, v.ring_acked);
    }

    admin.read("heartbeat", |c| c.heartbeat_session(session, 0));
    assert_eq!(
        admin.read("read ephemeral", |c| c.counter_get(ephemeral, false)),
        7
    );
}

/// Returns true when an `unknown` error string represents a leader that lost quorum / leadership
/// after appending a proposal (legacy `"not leader"` or post-#434 `RaftError::OutcomeUnknown`'s
/// `"appended, then leadership was lost"`). Any other unknown error (such as an I/O drop or
/// shutdown-induced timeout) returns false so the test still fails on real shutdown bugs.
fn is_deposed_unknown(err: &str) -> bool {
    err.contains("not leader") || err.contains("leadership was lost")
}

#[test]
fn deposed_unknown_matcher_recognizes_outcome_unknown_and_rejects_other_errors() {
    assert!(is_deposed_unknown(
        "Timeout(\"proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)\")"
    ));
    assert!(is_deposed_unknown("Timeout(\"not leader\")"));
    assert!(!is_deposed_unknown("Timeout(\"raft operation timed out\")"));
    assert!(!is_deposed_unknown("Io(\"connection reset by peer\")"));
}

/// The reviewer's case: a client connected to the leader that never reads keeps the leader's
/// drain open until `--shutdown-timeout-ms`, but not its Raft node, so the writers fail over
/// to a new leader before the deadline and the stopping leader leaves none of them with an
/// unknown outcome.
///
/// A trial is inconclusive, and run again on a fresh cluster (at most three), when the client
/// did not stick (the leader exits 0 before the deadline), when the member signalled had not
/// acknowledged the last write before the signal (leadership had moved), when the leader logs
/// that real requests were still dispatching at the deadline, or when a write on it ended with
/// the ambiguous leadership-loss error (`not leader` / `OutcomeUnknown` "leadership was lost")
/// of a leader that lost its quorum to a slow host (issue 301). A stop held by the non-reading
/// client's own request fails the test, and so does any other unknown outcome. The leader logs
/// when it stopped its Raft node: a stop at the deadline fails the test, and a failover past
/// the deadline after an early stop (an election the host slowed down) is inconclusive.
#[test]
fn raft_leader_stop_is_not_held_by_a_client_that_does_not_read() {
    const DEADLINE: Duration = Duration::from_millis(3_000);
    let mut inconclusive = Vec::new();
    for attempt in 1..=3 {
        let mut cluster = Cluster::start(&format!("stuck-{attempt}"));
        let addrs = cluster.addrs();
        let mut admin = Client::new(&addrs, 0);
        let ctr = admin
            .read("counter", |c| {
                c.create_or_open(&named(ObjectKind::Counter, "hits"))
            })
            .object_id;
        let ring = admin
            .read("ring", |c| {
                c.create_or_open(&named(ObjectKind::Ring, "events"))
            })
            .object_id;
        let load = Load::start(&addrs, admin.target, ctr, ring);
        load.wait_acked(50, "load before SIGTERM");
        let (stuck, leader) = stuck_client(&addrs, &mut admin, |c| find_leader(c, ctr));

        let m = &mut cluster.members[leader];
        let sent = Instant::now();
        m.proc.signal("-TERM");
        let status = m
            .proc
            .wait_exit(DEADLINE + Duration::from_secs(5))
            .unwrap_or_else(|| panic!("no exit: {}", m.proc.stderr()));
        let exit = sent.elapsed();
        let stderr = m.proc.stderr();
        load.wait_acked(load.acked() + WRITERS as u64, "writes after the exit");
        let tallies = load.finish();
        drop(stuck);
        let v = audit(&mut admin, ctr, ring, &tallies);

        let mut acks: Vec<&Ack> = tallies.iter().flat_map(|t| &t.acks).collect();
        acks.sort_by_key(|a| a.at);
        let led = acks.iter().rfind(|a| a.at < sent).map(|a| a.node) == Some(leader);
        let failover = acks
            .iter()
            .find(|a| a.at >= sent && a.node != leader)
            .map(|a| a.at - sent)
            .expect("a write acknowledged by another member");
        let unknown: Vec<&String> = tallies
            .iter()
            .flat_map(|t| &t.unknown)
            .filter(|u| u.node == leader && u.at >= sent)
            .map(|u| &u.err)
            .collect();
        let deposed = unknown.iter().any(|e| is_deposed_unknown(e));
        let stuck = status.code() == Some(1) && exit >= DEADLINE;
        let cut = stderr
            .lines()
            .find(|l| l.contains("still dispatching"))
            .map(str::to_owned);
        let raft_stop_ms: u64 = stderr
            .lines()
            .find_map(|l| l.strip_prefix("rvisor-infra-data: Raft node stopped "))
            .and_then(|l| l.split(' ').next()?.parse().ok())
            .unwrap_or_else(|| panic!("no Raft stop logged: {stderr}"));
        eprintln!(
            "stuck: attempt={attempt} stuck={stuck} led={led} exit_ms={:.1} code={:?} \
             raft_stop_ms={raft_stop_ms} failover_ms={:.1} unknown_on_stopped_leader={} lost={} \
             duplicated={} cut={cut:?}",
            ms(exit),
            status.code(),
            ms(failover),
            unknown.len(),
            v.lost,
            v.duplicated
        );
        assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
        if let Some(line) = &cut {
            assert!(
                !line.contains("DictGet"),
                "the non-reading client held the Raft stop: {line}"
            );
        }
        let why = if !stuck {
            Some("the client did not stick")
        } else if !led {
            Some("leadership had moved before the signal")
        } else if cut.is_some() {
            Some("real requests were still dispatching at the deadline")
        } else if deposed {
            assert!(unknown.iter().all(|e| is_deposed_unknown(e)), "{unknown:?}");
            Some("the leader lost its quorum to the host before its Raft stop")
        } else {
            None
        };
        let why = why.or_else(|| {
            // Not held: the leader stopped its node early; the election took the rest.
            assert!(
                raft_stop_ms < DEADLINE.as_millis() as u64,
                "the Raft stop waited {raft_stop_ms} ms"
            );
            (failover >= DEADLINE).then_some("the election after an early Raft stop was slow")
        });
        if let Some(why) = why {
            inconclusive.push(format!("attempt {attempt}: {why}"));
            continue;
        }
        assert!(unknown.is_empty(), "{unknown:?}");
        return;
    }
    panic!("no conclusive trial: {inconclusive:?}");
}

/// Planned SIGTERM on the leader transfers leadership via `TimeoutNow` before stopping Raft,
/// exits 0 cleanly, loses or duplicates zero writes, and hands leadership to a follower quickly.
#[test]
fn raft_planned_sigterm_transfers_leadership_without_election_timeout() {
    let mut cluster =
        Cluster::start_with_args("planned-transfer", &["--shutdown-timeout-ms", "2000"]);
    let addrs = cluster.addrs();
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin
        .read("counter", |c| {
            c.create_or_open(&named(ObjectKind::Counter, "hits"))
        })
        .object_id;
    let ring = admin
        .read("ring", |c| {
            c.create_or_open(&named(ObjectKind::Ring, "events"))
        })
        .object_id;

    let load = Load::start(&addrs, admin.target, ctr, ring);
    load.wait_acked(50, "load before SIGTERM");
    let leader = find_leader(&mut admin, ctr);
    let old_leader_id = cluster.members[leader].id;

    let sent = Instant::now();
    cluster.members[leader].proc.signal("-TERM");
    let status = cluster.members[leader]
        .proc
        .wait_exit(Duration::from_secs(10))
        .unwrap_or_else(|| {
            panic!(
                "leader node-{old_leader_id} did not exit after SIGTERM: {}",
                cluster.members[leader].proc.stderr()
            )
        });
    let exit = sent.elapsed();
    let leader_stderr = cluster.members[leader].proc.stderr();
    assert_eq!(status.code(), Some(0), "leader stderr: {leader_stderr}");

    load.wait_acked(load.acked() + WRITERS as u64, "writes after SIGTERM");
    let tallies = load.finish();
    let v = audit(&mut admin, ctr, ring, &tallies);

    let mut acks: Vec<&Ack> = tallies.iter().flat_map(|t| &t.acks).collect();
    acks.sort_by_key(|a| a.at);
    let led = acks.iter().rfind(|a| a.at < sent).map(|a| a.node) == Some(leader);
    let failover = acks
        .iter()
        .find(|a| a.at >= sent && a.node != leader)
        .map(|a| a.at - sent)
        .expect("a write acknowledged by a follower after SIGTERM");
    let unknown_on_leader: Vec<&String> = tallies
        .iter()
        .flat_map(|t| &t.unknown)
        .filter(|u| u.node == leader && u.at >= sent)
        .map(|u| &u.err)
        .collect();
    let new_leader = find_leader(&mut admin, ctr);
    let new_leader_id = cluster.members[new_leader].id;

    eprintln!(
        "planned-transfer: old_leader=node-{old_leader_id} new_leader=node-{new_leader_id} \
         led={led} exit_ms={:.1} failover_ms={:.1} unknown_on_leader={} lost={} duplicated={}",
        ms(exit),
        ms(failover),
        unknown_on_leader.len(),
        v.lost,
        v.duplicated,
    );

    assert_ne!(
        new_leader_id, old_leader_id,
        "leadership must move to a follower"
    );
    assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
    assert!(
        unknown_on_leader.is_empty(),
        "unknown outcomes on stopped leader: {unknown_on_leader:?}\n{leader_stderr}"
    );
    if led {
        assert!(
            leader_stderr.contains("transferred Raft leadership to node "),
            "expected planned leadership transfer log in leader stderr:\n{leader_stderr}"
        );
    }
    assert!(
        failover < Duration::from_secs(2),
        "failover took too long: {failover:?}\n{}",
        cluster.stderr()
    );
}

/// If all followers are already dead when the leader receives SIGTERM, leadership transfer must
/// abort cleanly within the bounded shutdown budget and the leader must exit 0 without hanging.
#[test]
fn raft_sigterm_transfer_with_unreachable_peers_stays_bounded() {
    let mut cluster =
        Cluster::start_with_args("unreachable-peers", &["--shutdown-timeout-ms", "600"]);
    let addrs = cluster.addrs();
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin
        .read("counter", |c| {
            c.create_or_open(&named(ObjectKind::Counter, "hits"))
        })
        .object_id;
    admin.must("initial write", |c| c.counter_add(ctr, 1, true));
    let leader = find_leader(&mut admin, ctr);
    // Drop our client connection so no client holds the drain open.
    drop(admin);

    for (idx, m) in cluster.members.iter_mut().enumerate() {
        if idx != leader {
            m.proc.kill();
        }
    }

    let sent = Instant::now();
    cluster.members[leader].proc.signal("-TERM");
    let status = cluster.members[leader]
        .proc
        .wait_exit(Duration::from_secs(5))
        .unwrap_or_else(|| {
            panic!(
                "leader hung on SIGTERM with unreachable peers: {}",
                cluster.members[leader].proc.stderr()
            )
        });
    let exit = sent.elapsed();
    let stderr = cluster.members[leader].proc.stderr();
    eprintln!(
        "unreachable-peers: leader=node-{} exit_ms={:.1} code={:?}",
        cluster.members[leader].id,
        ms(exit),
        status.code()
    );
    assert_eq!(status.code(), Some(0), "leader stderr: {stderr}");
    assert!(
        exit < Duration::from_millis(2_500),
        "leader exit was not bounded ({exit:?}): {stderr}"
    );
    assert!(
        stderr.contains("Raft node stopped"),
        "expected Raft shutdown log in stderr: {stderr}"
    );
}

// --- benchmark: leader SIGTERM against leader SIGKILL ---

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Term,
    Kill,
    /// Control: the same load for the same time on an undisturbed cluster.
    Nothing,
}

struct GapRow {
    /// The member signalled had acknowledged the last write before the signal.
    led: bool,
    gap_ms: f64,
    failover_ms: f64,
    max_silence_ms: f64,
    unknown_stopped: usize,
    unknown_other: usize,
}

/// A fresh cluster, four durable writers, one signal to the leader. `gap_ms` is the silence
/// that ends at the first write acknowledged by another member after the signal: no client had
/// a write acknowledged for that long. `failover_ms` runs from the signal to that write.
fn leader_gap_trial(trial: usize, stop: Stop) -> GapRow {
    let name = match stop {
        Stop::Term => "TERM",
        Stop::Kill => "KILL",
        Stop::Nothing => "NONE",
    };
    let mut cluster = Cluster::start(&format!("gap-{name}-{trial}"));
    let addrs = cluster.addrs();
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin
        .read("counter", |c| {
            c.create_or_open(&named(ObjectKind::Counter, "hits"))
        })
        .object_id;
    let mut ring_req = named(ObjectKind::Ring, "events");
    ring_req.capacity = 1 << 22;
    ring_req.max_bytes = 1 << 30;
    let ring = admin
        .read("ring", |c| c.create_or_open(&ring_req))
        .object_id;

    let load = Load::start(&addrs, admin.target, ctr, ring);
    load.wait_acked(1, "first write");
    thread::sleep(Duration::from_secs(1));
    let leader = find_leader(&mut admin, ctr);
    let m = &mut cluster.members[leader];
    let sent = Instant::now();
    let (exit_ms, code) = match stop {
        Stop::Term => {
            m.proc.signal("-TERM");
            let status = m.proc.wait_exit(Duration::from_secs(10));
            (ms(sent.elapsed()), status.and_then(|s| s.code()))
        }
        Stop::Kill => {
            m.proc.kill();
            (ms(sent.elapsed()), None)
        }
        Stop::Nothing => (0.0, None),
    };
    load.wait_acked(load.acked() + WRITERS as u64, "writes after the signal");
    thread::sleep(Duration::from_secs(1));
    let tallies = load.finish();
    let v = audit(&mut admin, ctr, ring, &tallies);

    let mut acks: Vec<&Ack> = tallies.iter().flat_map(|t| &t.acks).collect();
    acks.sort_by_key(|a| a.at);
    let max_silence_ms = acks
        .windows(2)
        .map(|w| ms(w[1].at - w[0].at))
        .fold(0.0, f64::max);
    let led = acks.iter().rfind(|a| a.at < sent).map(|a| a.node) == Some(leader);
    let (failover_ms, gap_ms) = acks
        .iter()
        .position(|a| a.at >= sent && a.node != leader)
        .filter(|_| stop != Stop::Nothing)
        .map_or((f64::NAN, f64::NAN), |i| {
            let before = acks[i.saturating_sub(1)].at;
            (ms(acks[i].at - sent), ms(acks[i].at - before))
        });
    let unknown: Vec<&Unknown> = tallies.iter().flat_map(|t| &t.unknown).collect();
    let unknown_stopped = unknown
        .iter()
        .filter(|u| stop != Stop::Nothing && u.node == leader && u.at >= sent)
        .count();
    let acked_by: HashSet<usize> = acks.iter().map(|a| a.node).collect();
    println!(
        "[trial={trial}] signal={name} leader=node-{} led={led} exit_ms={exit_ms:.1} exit_code={code:?} \
         failover_ms={failover_ms:.1} gap_ms={gap_ms:.1} max_silence_ms={max_silence_ms:.1} acked={} \
         acked_by_members={} unknown_on_stopped_leader={unknown_stopped} unknown_elsewhere={} \
         draining={} redirects={} lost={} duplicated={}",
        cluster.members[leader].id,
        acks.len(),
        acked_by.len(),
        unknown.len() - unknown_stopped,
        tallies.iter().map(|t| t.draining).sum::<u64>(),
        tallies.iter().map(|t| t.redirects).sum::<u64>(),
        v.lost,
        v.duplicated,
    );
    for u in &unknown {
        let at = if u.at >= sent {
            ms(u.at - sent)
        } else {
            -ms(sent - u.at)
        };
        println!(
            "[trial={trial}] signal={name} unknown at {at:.1} ms from the signal on node-{}: {}",
            cluster.members[u.node].id, u.err
        );
    }
    assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
    GapRow {
        led,
        gap_ms,
        failover_ms,
        max_silence_ms,
        unknown_stopped,
        unknown_other: unknown.len() - unknown_stopped,
    }
}

#[test]
#[ignore = "benchmark: cargo test --release -p rvisor-infra-data --test shutdown -- --ignored --nocapture --test-threads=1"]
fn bench_leader_sigterm_vs_sigkill_gap() {
    let trials: usize = std::env::var("RVISOR_DATA_SHUTDOWN_TRIALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let kinds = [Stop::Term, Stop::Kill, Stop::Nothing];
    let mut rows: [Vec<GapRow>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for trial in 1..=trials {
        // Rotate the order so no kind always runs first.
        for k in 0..kinds.len() {
            let k = (k + trial) % kinds.len();
            rows[k].push(leader_gap_trial(trial, kinds[k]));
        }
    }
    let span = |rows: &[GapRow], f: fn(&GapRow) -> f64| {
        let (lo, hi) = rows
            .iter()
            .filter(|r| r.led)
            .map(f)
            .fold((f64::MAX, f64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
        if lo > hi {
            "-".to_owned()
        } else {
            format!("{lo:.1}-{hi:.1}")
        }
    };
    println!(
        "--- leader stop, {WRITERS} durable writers, {trials} trials each, min-max over trials \
         whose signal reached the leader ---"
    );
    println!(
        "| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |"
    );
    println!("|---|---|---|---|---|---|---|");
    for (name, rows) in ["SIGTERM", "SIGKILL", "nothing"].iter().zip(&rows) {
        println!(
            "| {name} | {} | {} | {} | {} | {} | {} |",
            rows.iter().filter(|r| r.led).count(),
            span(rows, |r| r.gap_ms),
            span(rows, |r| r.failover_ms),
            span(rows, |r| r.max_silence_ms),
            span(rows, |r| r.unknown_stopped as f64),
            span(rows, |r| r.unknown_other as f64),
        );
    }
}
