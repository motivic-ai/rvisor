#![cfg(unix)]

//! Shared process-harness helpers for `tests/shutdown.rs` and `benches/shutdown.rs`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_data::{CreateOrOpenReq, DataClient, DataError, ObjectKind};

pub(crate) const WRITERS: usize = 4;
pub(crate) const RETRY_FOR: Duration = Duration::from_secs(30);

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(label: &str) -> Self {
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
pub(crate) struct Proc {
    child: Child,
    exit: Option<ExitStatus>,
    stderr: PathBuf,
}

impl Proc {
    pub(crate) fn spawn(mut cmd: Command, stderr: PathBuf) -> Self {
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

    pub(crate) fn signal(&self, sig: &str) {
        let status = Command::new("kill")
            .arg(sig)
            .arg(self.child.id().to_string())
            .status()
            .expect("run kill on a tracked pid");
        assert!(status.success(), "kill {sig} failed: {status}");
    }

    pub(crate) fn exited(&mut self) -> Option<ExitStatus> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().expect("try_wait");
        }
        self.exit
    }

    pub(crate) fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while self.exited().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        self.exit
    }

    pub(crate) fn kill(&mut self) {
        if self.exited().is_none() {
            let _ = self.child.kill();
            self.exit = self.child.wait().ok();
        }
    }

    pub(crate) fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

pub(crate) fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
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
pub(crate) fn published_addr(proc: &mut Proc, addr_file: &Path) -> Option<String> {
    wait_for("addr file", RETRY_FOR, || {
        if let Ok(s) = fs::read_to_string(addr_file)
            && !s.trim().is_empty()
        {
            return Some(Some(s.trim().to_owned()));
        }
        proc.exited().map(|_| None)
    })
}

pub(crate) fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

// --- clients ---

pub(crate) enum Outcome<T> {
    Acked(T),
    /// Not applied, and the server said so: safe to send again.
    Refused,
    Unknown(DataError),
}

/// Follows `NotLeader` hints, leaves a node that says `Draining`, walks the member list when a
/// node is gone.
pub(crate) struct Client {
    addrs: Vec<String>,
    pub(crate) target: usize,
    conn: Option<DataClient>,
    /// A node that said `Draining`: hints naming it are not followed for a while.
    shunned: Option<(usize, Instant)>,
    /// Where the last unknown outcome came from.
    failed_on: usize,
    draining: u64,
    redirects: u64,
}

impl Client {
    pub(crate) fn new(addrs: &[String], target: usize) -> Self {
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
    pub(crate) fn write<T>(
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
    pub(crate) fn must<T>(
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
    pub(crate) fn read<T>(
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

pub(crate) struct Ack {
    pub(crate) at: Instant,
    pub(crate) node: usize,
}

pub(crate) struct Unknown {
    pub(crate) at: Instant,
    pub(crate) node: usize,
    pub(crate) err: String,
}

#[derive(Default)]
pub(crate) struct Tally {
    pub(crate) counter_acked: i64,
    pub(crate) counter_unknown: i64,
    pub(crate) ring_acked: Vec<(u64, Vec<u8>)>,
    pub(crate) ring_unknown: Vec<Vec<u8>>,
    pub(crate) acks: Vec<Ack>,
    pub(crate) unknown: Vec<Unknown>,
    pub(crate) draining: u64,
    pub(crate) redirects: u64,
}

pub(crate) struct Load {
    stop: Arc<AtomicBool>,
    acked: Arc<AtomicU64>,
    writers: Vec<JoinHandle<Tally>>,
}

impl Load {
    /// `WRITERS` clients alternating a durable `CounterAdd(+1)` and a durable one-item
    /// `RingAppend` of a unique payload.
    pub(crate) fn start(addrs: &[String], target: usize, ctr: u64, ring: u64) -> Self {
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

    pub(crate) fn acked(&self) -> u64 {
        self.acked.load(Ordering::Relaxed)
    }

    pub(crate) fn wait_acked(&self, at_least: u64, what: &str) {
        wait_for(what, RETRY_FOR, || (self.acked() >= at_least).then_some(()));
    }

    pub(crate) fn finish(self) -> Vec<Tally> {
        self.stop.store(true, Ordering::Relaxed);
        self.writers
            .into_iter()
            .map(|w| w.join().expect("writer thread"))
            .collect()
    }
}

pub(crate) struct Verdict {
    pub(crate) counter: i64,
    pub(crate) counter_acked: i64,
    pub(crate) ring_items: usize,
    pub(crate) ring_acked: usize,
    pub(crate) unknown: usize,
    pub(crate) lost: i64,
    pub(crate) duplicated: i64,
}

/// Read the counter and the whole ring back and hold them against what the writers saw.
pub(crate) fn audit(cli: &mut Client, ctr: u64, ring: u64, tallies: &[Tally]) -> Verdict {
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

pub(crate) fn named(kind: ObjectKind, name: &str) -> CreateOrOpenReq {
    CreateOrOpenReq::named(kind, "app", name)
}

pub(crate) fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor-infra-data")
}

// --- three-process Raft cluster ---

pub(crate) struct Member {
    pub(crate) id: u64,
    pub(crate) proc: Proc,
    pub(crate) client: String,
    pub(crate) raft: String,
    pub(crate) starts: u32,
}

/// Three `rvisor-infra-data --node-id` processes. They start on ephemeral ports and find each
/// other through addr files; a restarted member has to come back on the addresses its peers
/// hold, so it binds the two ports it was given the first time.
pub(crate) struct Cluster {
    pub(crate) dir: TempDir,
    pub(crate) members: Vec<Member>,
}

impl Cluster {
    pub(crate) fn start(label: &str) -> Self {
        Self::start_with_args(label, &[])
    }

    pub(crate) fn start_with_args(label: &str, extra: &[&str]) -> Self {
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
        let mut cmd = Command::new(server_bin());
        cmd.arg("--node-id")
            .arg(id.to_string())
            .arg("--state-dir")
            .arg(dir.0.join(format!("state-{id}")))
            .args(["--durability", "fdatasync", "--region", "us-east"]);
        cmd
    }

    pub(crate) fn addrs(&self) -> Vec<String> {
        self.members.iter().map(|m| m.client.clone()).collect()
    }

    /// Start member `idx` again on its state directory and its two addresses. Another process
    /// on this host may hold one of the ports for a moment, so a failed bind is tried again.
    pub(crate) fn restart(&mut self, idx: usize) {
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

    pub(crate) fn stderr(&self) -> String {
        self.members
            .iter()
            .map(|m| format!("--- node {} ---\n{}", m.id, m.proc.stderr()))
            .collect()
    }
}

/// The leader as a linearizable read finds it. It can move again at any time.
pub(crate) fn find_leader(cli: &mut Client, ctr: u64) -> usize {
    cli.read("find the leader", |c| c.counter_get(ctr, false));
    cli.target
}
