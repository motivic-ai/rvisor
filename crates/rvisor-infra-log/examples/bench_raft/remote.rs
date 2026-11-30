//! Multi-host mode: a bench node serving shard replicas, and the driver backend
//! that sets up clusters on those nodes over a small length-prefixed TCP protocol.

use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftError, ReplicatedShardLog,
    ShardStateMachine, WalDurability,
};
use rvisor_protocol::{JobId, LeaderTerm, RequestId, ShardId};

use super::{
    Appender, Backend, Committed, LatencyTracker, NodeStatus, ShardCluster, StateSummary,
    count_losses, item_job_id,
};

const OP_HELLO: u8 = 1;
const OP_PING: u8 = 2;
const OP_PREPARE: u8 = 3;
const OP_START: u8 = 4;
const OP_STATUS: u8 = 5;
const OP_APPEND: u8 = 6;
const OP_KILL: u8 = 7;
const OP_LOSSES: u8 = 8;
const OP_SUMMARY: u8 = 9;
const OP_TEARDOWN: u8 = 10;
const OP_DONE: u8 = 11;

const OK: u8 = 0;
const ERR_NOT_LEADER: u8 = 1;
const ERR_STOPPED: u8 = 2;
const ERR_TIMEOUT: u8 = 3;
const ERR_OTHER: u8 = 4;
const ERR_OUTCOME_UNKNOWN: u8 = 5;

const MAX_FRAME: usize = 64 << 20;
const CONNECT_WAIT: Duration = Duration::from_secs(1200);
const RENDEZVOUS_WAIT: Duration = Duration::from_secs(1800);
const NODE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const IO_TIMEOUT: Duration = Duration::from_secs(60);
const ACKED_LEN: usize = 16 + JobId::WIRE_LEN;
const ITEM_LEN: usize = 1 + JobId::WIRE_LEN;

fn env_var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn wire_err(what: &str) -> RaftError {
    RaftError::Wire(format!("bench wire: {what}"))
}

fn write_frame(s: &mut TcpStream, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
    let len = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut buf = Vec::with_capacity(4 + len);
    buf.extend_from_slice(&(len as u32).to_le_bytes());
    buf.push(tag);
    for p in parts {
        buf.extend_from_slice(p);
    }
    s.write_all(&buf)
}

fn read_frame<'a>(s: &mut TcpStream, buf: &'a mut Vec<u8>) -> io::Result<(u8, &'a [u8])> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame length"));
    }
    buf.resize(len, 0);
    s.read_exact(buf)?;
    Ok((buf[0], &buf[1..]))
}

struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], RaftError> {
        let (head, rest) = self
            .0
            .split_first_chunk::<N>()
            .ok_or_else(|| wire_err("short"))?;
        self.0 = rest;
        Ok(*head)
    }

    fn u8(&mut self) -> Result<u8, RaftError> {
        Ok(self.take::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, RaftError> {
        self.take().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32, RaftError> {
        self.take().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, RaftError> {
        self.take().map(u64::from_le_bytes)
    }

    fn rest(self) -> &'a [u8] {
        self.0
    }
}

fn durability_code(d: WalDurability) -> u8 {
    match d {
        WalDurability::InMemory => 0,
        WalDurability::WriteOnly => 1,
        WalDurability::Fdatasync => 2,
    }
}

fn durability_from(code: u8) -> Result<WalDurability, RaftError> {
    match code {
        0 => Ok(WalDurability::InMemory),
        1 => Ok(WalDurability::WriteOnly),
        2 => Ok(WalDurability::Fdatasync),
        _ => Err(wire_err("durability")),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Trial {
    dir: Option<PathBuf>,
    durability: Option<WalDurability>,
    bound: Vec<BoundRaftNode<ShardStateMachine>>,
    logs: Vec<Arc<ReplicatedShardLog>>,
}

struct Node {
    id: NodeId,
    bind_ip: IpAddr,
    data_dir: PathBuf,
    exit_on_session_end: bool,
    session_started: AtomicBool,
    trial: Mutex<Trial>,
}

/// Serves one bench node in the background when `RVISOR_NODE_ID` is set.
pub fn serve_from_env() -> bool {
    let Some(id) = env_var("RVISOR_NODE_ID") else {
        return false;
    };
    let id: NodeId = id.parse().expect("RVISOR_NODE_ID must be a u64");
    let listen = env_var("RVISOR_LISTEN").expect("RVISOR_LISTEN=<ip:port> is required");
    let data_dir = PathBuf::from(env_var("RVISOR_DATA_DIR").expect("RVISOR_DATA_DIR is required"));
    fs::create_dir_all(&data_dir).expect("create RVISOR_DATA_DIR");
    let listener = TcpListener::bind(&listen).expect("bind RVISOR_LISTEN");
    let node = Arc::new(Node {
        id,
        bind_ip: listener.local_addr().expect("listen addr").ip(),
        data_dir,
        exit_on_session_end: env_var("RVISOR_RAFT_PEERS").is_none(),
        session_started: AtomicBool::new(false),
        trial: Mutex::default(),
    });
    eprintln!("bench node {id} ready");
    if node.exit_on_session_end {
        let node = Arc::clone(&node);
        thread::spawn(move || {
            thread::sleep(RENDEZVOUS_WAIT);
            if !node.session_started.load(Ordering::Acquire) {
                eprintln!("bench node {id}: no driver within {RENDEZVOUS_WAIT:?}");
                process::exit(1);
            }
        });
    }
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let node = Arc::clone(&node);
            thread::spawn(move || node.serve(stream));
        }
    });
    true
}

impl Node {
    fn serve(&self, mut s: TcpStream) {
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(NODE_IDLE_TIMEOUT));
        let mut buf = Vec::new();
        let (mut session, mut done) = (false, false);
        while let Ok((op, body)) = read_frame(&mut s, &mut buf) {
            if op == OP_HELLO {
                session = true;
                self.session_started.store(true, Ordering::Release);
            }
            done |= op == OP_DONE;
            let (status, reply) = match self.handle(op, body) {
                Ok(reply) => (OK, reply),
                Err(RaftError::NotLeader { .. }) => (ERR_NOT_LEADER, Vec::new()),
                Err(RaftError::NodeStopped) => (ERR_STOPPED, Vec::new()),
                Err(RaftError::Timeout) => (ERR_TIMEOUT, Vec::new()),
                Err(RaftError::OutcomeUnknown { .. }) => (ERR_OUTCOME_UNKNOWN, Vec::new()),
                Err(e) => (ERR_OTHER, e.to_string().into_bytes()),
            };
            if write_frame(&mut s, status, &[&reply]).is_err() {
                break;
            }
        }
        if session {
            self.teardown();
            if self.exit_on_session_end {
                if done {
                    eprintln!("bench node {} done", self.id);
                    process::exit(0);
                }
                eprintln!(
                    "bench node {}: driver session ended before the run finished",
                    self.id
                );
                process::exit(1);
            }
        }
    }

    fn handle(&self, op: u8, body: &[u8]) -> Result<Vec<u8>, RaftError> {
        let mut c = Cur(body);
        match op {
            OP_HELLO => return Ok(self.id.to_le_bytes().to_vec()),
            OP_PING | OP_DONE => return Ok(Vec::new()),
            OP_PREPARE => {
                let durability = durability_from(c.u8()?)?;
                return self.prepare(durability, c.u16()?);
            }
            OP_START => {
                let text = std::str::from_utf8(c.rest()).map_err(|_| wire_err("utf8"))?;
                return self.start(text).map(|()| Vec::new());
            }
            OP_TEARDOWN => {
                self.teardown();
                return Ok(Vec::new());
            }
            _ => {}
        }
        let shard = c.u16()?;
        let log = (shard as usize)
            .checked_sub(1)
            .and_then(|i| lock(&self.trial).logs.get(i).cloned())
            .ok_or_else(|| wire_err("no such shard"))?;
        let mut out = Vec::new();
        match op {
            OP_STATUS => {
                out.push(u8::from(log.is_leader()));
                for v in [
                    log.leader_term().0,
                    log.commit_index(),
                    log.applied_index(),
                    log.node().wal_sync_count(),
                ] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            OP_APPEND => {
                let want_job_ids = c.u8()? != 0;
                let now = c.u64()?;
                let timeout = Duration::from_millis(u64::from(c.u32()?));
                let res = log.append_packed_creates_timeout(now, c.rest(), timeout)?;
                out.extend_from_slice(&res.leader_term.0.to_le_bytes());
                out.extend_from_slice(&res.created_count.to_le_bytes());
                if want_job_ids {
                    for item in &res.items {
                        let id = item_job_id(item);
                        out.push(u8::from(id.is_some()));
                        out.extend_from_slice(&id.unwrap_or(JobId::ZERO).to_le_bytes());
                    }
                }
            }
            OP_KILL => log.kill(),
            OP_LOSSES => {
                let (chunks, tail) = c.rest().as_chunks::<ACKED_LEN>();
                if !tail.is_empty() {
                    return Err(wire_err("acked list"));
                }
                let acked: HashMap<RequestId, JobId> = chunks
                    .iter()
                    .map(|e| {
                        let (req, job) = e.split_at(16);
                        (
                            req.try_into().unwrap(),
                            JobId::from_le_bytes(job.try_into().unwrap()),
                        )
                    })
                    .collect();
                let losses = count_losses(&log.snapshot_state()?, &acked) as u64;
                out.extend_from_slice(&losses.to_le_bytes());
            }
            OP_SUMMARY => {
                let sm = log.snapshot_state()?;
                for v in [
                    sm.next_sequence(),
                    sm.job_count() as u64,
                    sm.dedup_len() as u64,
                ] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            _ => return Err(wire_err("unknown op")),
        }
        Ok(out)
    }

    fn prepare(&self, durability: WalDurability, shards: u16) -> Result<Vec<u8>, RaftError> {
        static TRIAL_SEQ: AtomicU64 = AtomicU64::new(0);
        self.teardown();
        let dir = (durability != WalDurability::InMemory).then(|| {
            self.data_dir.join(format!(
                "rvisor-bench-raft-n{}-{}-{}",
                self.id,
                process::id(),
                TRIAL_SEQ.fetch_add(1, Ordering::Relaxed)
            ))
        });
        let mut bound = Vec::with_capacity(shards as usize);
        let mut ports = Vec::with_capacity(2 * shards as usize);
        for _ in 0..shards {
            let b = BoundRaftNode::bind(SocketAddr::new(self.bind_ip, 0))?;
            ports.extend_from_slice(&b.addr.port().to_le_bytes());
            bound.push(b);
        }
        *lock(&self.trial) = Trial {
            dir,
            durability: Some(durability),
            bound,
            logs: Vec::new(),
        };
        Ok(ports)
    }

    fn start(&self, peers_per_shard: &str) -> Result<(), RaftError> {
        let mut t = lock(&self.trial);
        let durability = t
            .durability
            .ok_or_else(|| wire_err("start before prepare"))?;
        let bound = std::mem::take(&mut t.bound);
        if peers_per_shard.lines().count() != bound.len() {
            return Err(wire_err("peer lines"));
        }
        for ((idx, line), b) in peers_per_shard.lines().enumerate().zip(bound) {
            let peers = line
                .split_whitespace()
                .map(|p| {
                    let (id, addr) = p.split_once('=')?;
                    Some((id.parse().ok()?, addr.parse().ok()?))
                })
                .collect::<Option<Vec<(NodeId, SocketAddr)>>>()
                .ok_or_else(|| wire_err("peer entry"))?;
            let cfg = ClusterConfig::try_voters_only(peers)
                .map_err(|e| RaftError::InvalidConfig(format!("{e:?}")))?;
            let shard_id = (idx + 1) as ShardId;
            let state_dir = t.dir.as_ref().map(|d| d.join(format!("s{shard_id}")));
            let raft_cfg = RaftConfig::new(self.id, cfg, durability, state_dir);
            let log = ReplicatedShardLog::spawn(shard_id, raft_cfg, Some(b))?;
            t.logs.push(Arc::new(log));
        }
        Ok(())
    }

    fn teardown(&self) {
        let t = std::mem::take(&mut *lock(&self.trial));
        for l in &t.logs {
            l.shutdown();
        }
        drop(t.bound);
        if let Some(dir) = &t.dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

struct Conn {
    s: TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    fn connect(addr: SocketAddr) -> io::Result<Self> {
        let s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(IO_TIMEOUT))?;
        Ok(Self { s, buf: Vec::new() })
    }

    fn call(&mut self, op: u8, parts: &[&[u8]]) -> Result<&[u8], RaftError> {
        let io = |e: io::Error| RaftError::Io(format!("bench wire: {e}"));
        write_frame(&mut self.s, op, parts).map_err(io)?;
        let (status, body) = read_frame(&mut self.s, &mut self.buf).map_err(io)?;
        match status {
            OK => Ok(body),
            ERR_NOT_LEADER => Err(RaftError::NotLeader {
                leader_hint: None,
                current_term: LeaderTerm(0),
            }),
            ERR_STOPPED => Err(RaftError::NodeStopped),
            ERR_TIMEOUT => Err(RaftError::Timeout),
            ERR_OUTCOME_UNKNOWN => Err(RaftError::OutcomeUnknown {
                leader_hint: None,
                current_term: LeaderTerm(0),
            }),
            _ => Err(RaftError::Wire(String::from_utf8_lossy(body).into_owned())),
        }
    }
}

struct RemoteNode {
    id: NodeId,
    addr: SocketAddr,
    session: Mutex<Conn>,
}

/// Driver side: the nodes named by `RVISOR_RAFT_PEERS`, one session each.
pub struct RemoteBackend {
    nodes: Arc<Vec<RemoteNode>>,
}

impl RemoteBackend {
    pub fn from_env() -> Option<Self> {
        let peers = env_var("RVISOR_RAFT_PEERS")?;
        let mut entries: Vec<(NodeId, SocketAddr)> = peers
            .split(',')
            .map(|p| {
                let (id, addr) = p
                    .trim()
                    .split_once('=')
                    .expect("RVISOR_RAFT_PEERS entries are <id>=<host:port>");
                let id: NodeId = id.parse().expect("RVISOR_RAFT_PEERS node id");
                let addr = addr
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut a| a.next())
                    .expect("RVISOR_RAFT_PEERS address");
                (id, addr)
            })
            .collect();
        entries.sort_unstable_by_key(|e| e.0);
        assert_eq!(entries.len(), 3, "RVISOR_RAFT_PEERS must name 3 nodes");
        // Reach every node before greeting any, so no greeted session idles out.
        let deadline = Instant::now() + CONNECT_WAIT;
        for &(id, addr) in &entries {
            drop(connect_with_retry(id, addr, deadline));
        }
        let nodes = entries
            .into_iter()
            .map(|(id, addr)| {
                let mut conn = connect_with_retry(id, addr, Instant::now() + IO_TIMEOUT);
                let hello = conn.call(OP_HELLO, &[]).expect("hello");
                let got = Cur(hello).u64().expect("hello reply");
                assert_eq!(got, id, "RVISOR_RAFT_PEERS entry {id} reached node {got}");
                RemoteNode {
                    id,
                    addr,
                    session: Mutex::new(conn),
                }
            })
            .collect();
        Some(Self {
            nodes: Arc::new(nodes),
        })
    }

    /// Tells every node the run finished, so node-only processes exit 0.
    pub fn finish(&self) {
        for n in self.nodes.iter() {
            lock(&n.session).call(OP_DONE, &[]).expect("done");
        }
    }

    pub fn print_rtt(&self) {
        println!("mode=multi-host nodes={}", self.nodes.len());
        for n in self.nodes.iter() {
            let mut conn = lock(&n.session);
            let mut t = LatencyTracker::with_capacity(1000);
            for i in 0..1100 {
                let t0 = Instant::now();
                conn.call(OP_PING, &[]).expect("ping");
                if i >= 100 {
                    t.record(t0.elapsed());
                }
            }
            let (p50, _, p99, max) = t.summary_us();
            println!(
                "[node={}] RTT pings=1000 p50_us={p50:.1} p99_us={p99:.1} max_us={max:.1}",
                n.id
            );
        }
    }
}

fn connect_with_retry(id: NodeId, addr: SocketAddr, deadline: Instant) -> Conn {
    let mut said = false;
    loop {
        match Conn::connect(addr) {
            Ok(c) => return c,
            Err(_) if Instant::now() < deadline => {
                if !said {
                    eprintln!("waiting for bench node {id}");
                    said = true;
                }
                thread::sleep(Duration::from_millis(200));
            }
            Err(e) => panic!("bench node {id} unreachable: {e}"),
        }
    }
}

impl Backend for RemoteBackend {
    fn start(&self, shards: usize, durability: WalDurability) -> Vec<Arc<dyn ShardCluster>> {
        let mut lines = vec![String::new(); shards];
        for n in self.nodes.iter() {
            let mut conn = lock(&n.session);
            let req = [durability_code(durability)];
            let ports = conn
                .call(OP_PREPARE, &[&req, &(shards as u16).to_le_bytes()])
                .expect("prepare");
            for (line, port) in lines.iter_mut().zip(ports.as_chunks::<2>().0) {
                let addr = SocketAddr::new(n.addr.ip(), u16::from_le_bytes(*port));
                let _ = write!(line, "{}={addr} ", n.id);
            }
        }
        let peers = lines.join("\n");
        for n in self.nodes.iter() {
            lock(&n.session)
                .call(OP_START, &[peers.as_bytes()])
                .expect("start");
        }
        let trial = Arc::new(RemoteTrial(Arc::clone(&self.nodes)));
        (1..=shards)
            .map(|s| {
                Arc::new(RemoteShard {
                    trial: Arc::clone(&trial),
                    shard: s as ShardId,
                }) as Arc<dyn ShardCluster>
            })
            .collect()
    }
}

struct RemoteTrial(Arc<Vec<RemoteNode>>);

impl Drop for RemoteTrial {
    fn drop(&mut self) {
        for n in self.0.iter() {
            let _ = lock(&n.session).call(OP_TEARDOWN, &[]);
        }
    }
}

struct RemoteShard {
    trial: Arc<RemoteTrial>,
    shard: ShardId,
}

impl RemoteShard {
    fn node(&self, id: NodeId) -> &RemoteNode {
        self.trial.0.iter().find(|n| n.id == id).expect("node id")
    }

    fn call(&self, id: NodeId, op: u8, body: &[u8]) -> Vec<u8> {
        lock(&self.node(id).session)
            .call(op, &[&self.shard.to_le_bytes(), body])
            .unwrap_or_else(|e| panic!("bench node {id} op {op}: {e}"))
            .to_vec()
    }
}

impl ShardCluster for RemoteShard {
    fn node_ids(&self) -> Vec<NodeId> {
        self.trial.0.iter().map(|n| n.id).collect()
    }

    fn status(&self, node: NodeId) -> NodeStatus {
        let body = self.call(node, OP_STATUS, &[]);
        let mut c = Cur(&body);
        let mut parse = || -> Result<NodeStatus, RaftError> {
            Ok(NodeStatus {
                is_leader: c.u8()? != 0,
                term: LeaderTerm(c.u64()?),
                commit_index: c.u64()?,
                applied_index: c.u64()?,
                wal_syncs: c.u64()?,
            })
        };
        parse().expect("status reply")
    }

    fn appender(&self, node: NodeId) -> Box<dyn Appender> {
        let conn = Conn::connect(self.node(node).addr).expect("connect appender");
        Box::new(RemoteAppender {
            conn,
            shard: self.shard,
        })
    }

    fn kill(&self, node: NodeId) {
        self.call(node, OP_KILL, &[]);
    }

    fn losses(&self, node: NodeId, acked: &HashMap<RequestId, JobId>) -> usize {
        let mut body = Vec::with_capacity(acked.len() * ACKED_LEN);
        for (req, job) in acked {
            body.extend_from_slice(req);
            body.extend_from_slice(&job.to_le_bytes());
        }
        let reply = self.call(node, OP_LOSSES, &body);
        Cur(&reply).u64().expect("losses reply") as usize
    }

    fn summary(&self, node: NodeId) -> StateSummary {
        let body = self.call(node, OP_SUMMARY, &[]);
        let mut c = Cur(&body);
        let mut parse = || -> Result<StateSummary, RaftError> {
            Ok(StateSummary {
                next_sequence: c.u64()?,
                job_count: c.u64()?,
                dedup_len: c.u64()?,
            })
        };
        parse().expect("summary reply")
    }
}

struct RemoteAppender {
    conn: Conn,
    shard: ShardId,
}

impl Appender for RemoteAppender {
    fn append(
        &mut self,
        now_unix_ms: u64,
        packed: &[u8],
        timeout: Duration,
        want_job_ids: bool,
    ) -> Result<Committed, RaftError> {
        let mut hdr = [0u8; 15];
        hdr[0..2].copy_from_slice(&self.shard.to_le_bytes());
        hdr[2] = u8::from(want_job_ids);
        hdr[3..11].copy_from_slice(&now_unix_ms.to_le_bytes());
        hdr[11..15].copy_from_slice(&(timeout.as_millis() as u32).to_le_bytes());
        let body = self.conn.call(OP_APPEND, &[&hdr, packed])?;
        let mut c = Cur(body);
        let term = LeaderTerm(c.u64()?);
        let created = c.u32()?;
        let job_ids = c
            .rest()
            .as_chunks::<ITEM_LEN>()
            .0
            .iter()
            .map(|e| (e[0] != 0).then(|| JobId::from_le_bytes(e[1..].try_into().unwrap())))
            .collect();
        Ok(Committed {
            term,
            created,
            job_ids,
        })
    }
}
