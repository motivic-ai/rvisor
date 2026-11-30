#![forbid(unsafe_code)]

//! Cross-process 3-node `ReplicatedPortBlockGroup` steady-state & leader SIGKILL failover benchmark.
//!
//! Default single-host 3-process loopback mode (spawns 3 real OS child processes with unique
//! temporary WAL directories and ephemeral ports):
//! ```sh
//! cargo bench -p rvisor-infra-edge --bench port_block_failover
//! ```
//!
//! 3-host peer mode (run each node on a separate host, then run the driver):
//! ```sh
//! RVISOR_NET_ROLE=node RVISOR_NODE_ID=1 RVISOR_LISTEN=0.0.0.0:9101 RVISOR_RAFT_LISTEN=0.0.0.0:9201 \
//!   cargo bench -p rvisor-infra-edge --bench port_block_failover
//! RVISOR_NET_ROLE=driver RVISOR_NET_PEERS=<h1:p1>,<h2:p2>,<h3:p3> \
//!   cargo bench -p rvisor-infra-edge --bench port_block_failover
//! ```

use std::collections::{HashMap, HashSet};
use std::env;
use std::fmt::Display;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::port_blocks::{
    EgressBlock, PoolConfig, PoolId, PortBlockStateMachine, ReplicatedAllocatorError,
    ReplicatedPortBlockGroup,
};
use rvisor_infra_edge::router::LookupResult;
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftError, WalDurability,
};
use rvisor_protocol::{JobId, RequestId};

const REGION_ID: u16 = 1;
const POOL_IP_COUNT: usize = 64;
const DEFAULT_SINGLE_HOST_TRIALS: usize = 3;
const DEFAULT_PEER_TRIALS: usize = 1;
const DEFAULT_STEADY_OPS: usize = 200;
const DEFAULT_POST_FAILOVER_OPS: usize = 50;
const CHUNK_ALLOC_COUNT: u16 = 8;
const CHUNK_WORKER_ID: u64 = 101;
const ASSIGN_WORKER_ID: u64 = 1;

const CTRL_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CTRL_IO_TIMEOUT: Duration = Duration::from_secs(15);
const ELECTION_TIMEOUT: Duration = Duration::from_secs(15);
const FAILOVER_TIMEOUT: Duration = Duration::from_secs(15);
const REJOIN_TIMEOUT: Duration = Duration::from_secs(15);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(600);
const POLL_INTERVAL: Duration = Duration::from_millis(2);

type Res<T> = Result<T, String>;

trait Ctx<T> {
    fn ctx(self, what: &str) -> Res<T>;
}

impl<T, E: Display> Ctx<T> for Result<T, E> {
    fn ctx(self, what: &str) -> Res<T> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

fn main() -> ExitCode {
    let role = env::var("RVISOR_NET_ROLE").unwrap_or_default();
    let result = match role.as_str() {
        "" => run_single_host(),
        "node" => run_node(),
        "driver" => run_driver(),
        other => Err(format!(
            "unknown RVISOR_NET_ROLE `{other}` (expected empty, `node`, or `driver`)"
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("port_block_failover: error: {e}");
            ExitCode::FAILURE
        }
    }
}

// ===========================================================================
// Environment & Isolation Helpers
// ===========================================================================

fn env_usize(name: &str, default: usize) -> Res<usize> {
    match env::var(name) {
        Ok(v) => {
            let n: usize = v
                .parse()
                .map_err(|_| format!("{name} must be a positive integer"))?;
            if n == 0 {
                return Err(format!("{name} must be at least 1"));
            }
            Ok(n)
        }
        Err(_) => Ok(default),
    }
}

fn env_u64(name: &str) -> Res<u64> {
    let v = env::var(name).map_err(|_| format!("{name} must be set"))?;
    v.parse()
        .map_err(|_| format!("{name} must be an unsigned integer"))
}

fn env_addr(name: &str) -> Res<SocketAddr> {
    let v = env::var(name).map_err(|_| format!("{name} must be set to <ip>:<port>"))?;
    v.parse()
        .map_err(|_| format!("{name} is not a valid <ip>:<port>"))
}

fn env_durability() -> Res<WalDurability> {
    match env::var("RVISOR_WAL_DURABILITY")
        .unwrap_or_else(|_| "fdatasync".to_owned())
        .to_ascii_lowercase()
        .as_str()
    {
        "fdatasync" => Ok(WalDurability::Fdatasync),
        "writeonly" | "write_only" | "write-only" => Ok(WalDurability::WriteOnly),
        "inmemory" | "in_memory" | "in-memory" => Ok(WalDurability::InMemory),
        other => Err(format!(
            "unknown RVISOR_WAL_DURABILITY `{other}` (expected fdatasync|writeonly|inmemory)"
        )),
    }
}

fn parse_peer_addrs() -> Res<Vec<SocketAddr>> {
    let raw = env::var("RVISOR_NET_PEERS")
        .map_err(|_| "RVISOR_NET_PEERS must be set to <h1:p1>,<h2:p2>,<h3:p3>".to_owned())?;
    let mut addrs = Vec::new();
    for (idx, part) in raw.split(',').enumerate() {
        let trimmed = part.trim();
        let addr: SocketAddr = trimmed
            .parse()
            .map_err(|_| format!("RVISOR_NET_PEERS entry {idx} is not a valid <ip>:<port>"))?;
        addrs.push(addr);
    }
    if addrs.len() != 3 {
        return Err(format!(
            "RVISOR_NET_PEERS must contain exactly 3 endpoints, got {}",
            addrs.len()
        ));
    }
    Ok(addrs)
}

fn req_id_from_u64(n: u64) -> RequestId {
    let mut id: RequestId = [0u8; 16];
    id[..8].copy_from_slice(&n.to_le_bytes());
    id
}

fn bench_pool_config() -> PoolConfig {
    PoolConfig {
        port_start: 1024,
        port_end: 65_536, // 1,008 blocks of 64 ports per IP -> 64,512 blocks across 64 IPs
        block_size: 64,
        quarantine_ms: 60_000,
    }
}

fn pool_ips(count: usize) -> Vec<Ipv4Addr> {
    (0..count)
        .map(|i| {
            let third = 100 + ((i / 250) as u8);
            let fourth = 1 + ((i % 250) as u8);
            Ipv4Addr::new(198, 51, third, fourth)
        })
        .collect()
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Res<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-pbf-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).ctx("create unique temp dir")?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait_graceful(&mut self, timeout: Duration) {
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + timeout;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

// ===========================================================================
// Control Protocol Framing
// ===========================================================================

struct Ctl {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Ctl {
    fn new(conn: TcpStream, timeout: Duration) -> Res<Self> {
        conn.set_nodelay(true).ctx("control nodelay")?;
        conn.set_read_timeout(Some(timeout))
            .ctx("control read timeout")?;
        conn.set_write_timeout(Some(timeout))
            .ctx("control write timeout")?;
        let reader = BufReader::new(conn.try_clone().ctx("control clone")?);
        Ok(Self {
            reader,
            writer: conn,
        })
    }

    fn connect(addr: SocketAddr, deadline: Duration, peer_label: &str) -> Res<Self> {
        let end = Instant::now() + deadline;
        loop {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
                Ok(stream) => return Self::new(stream, CTRL_IO_TIMEOUT),
                Err(_) if Instant::now() < end => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    return Err(format!("connect to {peer_label} failed: {}", e.kind()));
                }
            }
        }
    }

    fn send(&mut self, line: &str) -> Res<()> {
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .map_err(|e| format!("control write: {}", e.kind()))
    }

    fn recv(&mut self) -> Res<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Err("control connection closed".to_owned()),
            Ok(_) => Ok(line.trim().to_owned()),
            Err(e) => Err(format!("control read: {}", e.kind())),
        }
    }

    fn request(&mut self, line: &str) -> Res<String> {
        self.send(line)?;
        self.recv()
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct NodeStatus {
    is_leader: bool,
    leader_id: Option<NodeId>,
    term: u64,
    commit_index: u64,
    applied_index: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct BlockInfo {
    ip_u32: u32,
    block_index: u16,
    port_start: u16,
    port_count: u16,
}

impl BlockInfo {
    fn from_egress(b: EgressBlock) -> Self {
        Self {
            ip_u32: u32::from(b.public_ip),
            block_index: b.block_index,
            port_start: b.port_start,
            port_count: b.port_count,
        }
    }
}

enum RpcError {
    Retryable {
        leader_hint: Option<NodeId>,
        reason: String,
    },
    Fatal(String),
}

// ===========================================================================
// Node Role (Real OS Process Running ReplicatedPortBlockGroup)
// ===========================================================================

fn bind_raft_with_retry(addr: SocketAddr) -> Res<BoundRaftNode<PortBlockStateMachine>> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match BoundRaftNode::<PortBlockStateMachine>::bind(addr) {
            Ok(b) => return Ok(b),
            Err(e) if Instant::now() < deadline => {
                let msg = e.to_string();
                if msg.contains("Address already in use") || msg.contains("AddrInUse") {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                return Err(format!("bind raft listener failed: {msg}"));
            }
            Err(e) => return Err(format!("bind raft listener failed: {e}")),
        }
    }
}

fn accept_with_deadline(listener: &TcpListener, deadline: Duration) -> Res<TcpStream> {
    listener.set_nonblocking(true).ctx("listener nonblocking")?;
    let end = Instant::now() + deadline;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).ctx("stream blocking")?;
                return Ok(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= end {
                    return Err(format!(
                        "timed out waiting for driver after {}s",
                        deadline.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("accept failed: {}", e.kind())),
        }
    }
}

fn format_raft_err(err: &RaftError) -> String {
    match err {
        RaftError::NotLeader { leader_hint, .. } => {
            format!("ERR NOT_LEADER {}", leader_hint.unwrap_or(0))
        }
        RaftError::OutcomeUnknown { leader_hint, .. } => {
            format!("ERR OUTCOME_UNKNOWN {}", leader_hint.unwrap_or(0))
        }
        RaftError::Timeout => "ERR TIMEOUT".to_owned(),
        other => format!("ERR RAFT {}", sanitize_line(&other.to_string())),
    }
}

fn format_alloc_err(err: &ReplicatedAllocatorError) -> String {
    match err {
        ReplicatedAllocatorError::Raft(r) => format_raft_err(r),
        ReplicatedAllocatorError::Allocator(a) => {
            format!("ERR ALLOC {}", sanitize_line(&a.to_string()))
        }
        ReplicatedAllocatorError::Codec(c) => format!("ERR CODEC {}", sanitize_line(c)),
    }
}

fn sanitize_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn run_node() -> Res<()> {
    let node_id = env_u64("RVISOR_NODE_ID")?;
    if node_id == 0 {
        return Err("RVISOR_NODE_ID must be >= 1".to_owned());
    }
    let ctrl_listen = env_addr("RVISOR_LISTEN")?;
    let raft_listen = match env::var("RVISOR_RAFT_LISTEN") {
        Ok(v) => v
            .parse::<SocketAddr>()
            .map_err(|_| "RVISOR_RAFT_LISTEN is not a valid <ip>:<port>".to_owned())?,
        Err(_) => "127.0.0.1:0".parse().unwrap(),
    };
    let raft_advertise_env = match env::var("RVISOR_RAFT_ADVERTISE") {
        Ok(v) if !v.trim().is_empty() => Some(
            v.trim()
                .parse::<SocketAddr>()
                .map_err(|_| "RVISOR_RAFT_ADVERTISE is not a valid <ip>:<port>".to_owned())?,
        ),
        _ => None,
    };
    let durability = env_durability()?;

    let _owned_wal_guard: Option<TempDirGuard>;
    let wal_dir: Option<PathBuf> = if durability == WalDurability::InMemory {
        _owned_wal_guard = None;
        None
    } else if let Ok(dir) = env::var("RVISOR_WAL_DIR") {
        let path = PathBuf::from(dir);
        fs::create_dir_all(&path).ctx("create RVISOR_WAL_DIR")?;
        _owned_wal_guard = None;
        Some(path)
    } else {
        let g = TempDirGuard::new(&format!("node-{node_id}"))?;
        let p = g.path().to_path_buf();
        _owned_wal_guard = Some(g);
        Some(p)
    };

    let ctrl_listener = TcpListener::bind(ctrl_listen).ctx("bind RVISOR_LISTEN")?;
    let ctrl_local = ctrl_listener.local_addr().ctx("control local_addr")?;
    let mut bound_raft = Some(bind_raft_with_retry(raft_listen)?);
    let raft_bound_addr = bound_raft.as_ref().unwrap().addr;

    if env::var("RVISOR_PRINT_LISTEN").ok().as_deref() == Some("1") {
        println!("LISTENING {ctrl_local}");
        let _ = std::io::stdout().flush();
    } else {
        println!("role=node id={node_id} listening");
        let _ = std::io::stdout().flush();
    }

    let conn = accept_with_deadline(&ctrl_listener, ACCEPT_TIMEOUT)?;
    let conn_local_ip = conn.local_addr().ctx("conn local_addr")?.ip();
    let raft_advertise = match raft_advertise_env {
        Some(addr) => addr,
        None if raft_bound_addr.ip().is_unspecified() => {
            SocketAddr::new(conn_local_ip, raft_bound_addr.port())
        }
        None => raft_bound_addr,
    };

    let mut ctl = Ctl::new(conn, ACCEPT_TIMEOUT)?;
    let mut group: Option<ReplicatedPortBlockGroup> = None;

    while let Ok(line) = ctl.recv() {
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts[0] {
            "HELLO" => {
                ctl.send(&format!(
                    "HELLO {node_id} {raft_advertise} {}",
                    std::process::id()
                ))?;
            }
            "START" => {
                if group.is_some() {
                    ctl.send("ERR ALREADY_STARTED")?;
                    continue;
                }
                if parts.len() < 4 {
                    ctl.send("ERR BAD_ARGS expected 3 peers")?;
                    continue;
                }
                let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(parts.len() - 1);
                let mut parse_err = None;
                for spec in &parts[1..] {
                    let Some((id_s, addr_s)) = spec.split_once('=') else {
                        parse_err = Some("invalid peer spec".to_owned());
                        break;
                    };
                    let Ok(pid) = id_s.parse::<NodeId>() else {
                        parse_err = Some("invalid peer node_id".to_owned());
                        break;
                    };
                    let Ok(paddr) = addr_s.parse::<SocketAddr>() else {
                        parse_err = Some("invalid peer addr".to_owned());
                        break;
                    };
                    addrs.push((pid, paddr));
                }
                if let Some(msg) = parse_err {
                    ctl.send(&format!("ERR BAD_ARGS {msg}"))?;
                    continue;
                }
                let cluster_cfg = ClusterConfig::voters_only(addrs);
                let raft_cfg = RaftConfig::new(node_id, cluster_cfg, durability, wal_dir.clone());
                let bound = bound_raft.take();
                match ReplicatedPortBlockGroup::spawn(bench_pool_config(), raft_cfg, bound) {
                    Ok(g) => {
                        group = Some(g);
                        ctl.send("OK")?;
                    }
                    Err(e) => {
                        ctl.send(&format_raft_err(&e))?;
                    }
                }
            }
            "STATUS" => {
                let Some(ref g) = group else {
                    ctl.send("ERR NOT_STARTED")?;
                    continue;
                };
                let is_leader = u8::from(g.is_leader());
                let leader_id = g.leader_id().unwrap_or(0);
                let term = g.leader_term().0;
                let commit_index = g.commit_index();
                let applied_index = g.applied_index();
                ctl.send(&format!(
                    "STATUS {is_leader} {leader_id} {term} {commit_index} {applied_index}"
                ))?;
            }
            "ADD_POOL" => {
                let Some(ref g) = group else {
                    ctl.send("ERR NOT_STARTED")?;
                    continue;
                };
                if parts.len() != 4 {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                }
                let (Ok(req_n), Ok(region_id), Ok(ip_count)) = (
                    parts[1].parse::<u64>(),
                    parts[2].parse::<u16>(),
                    parts[3].parse::<usize>(),
                ) else {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                };
                let ips = pool_ips(ip_count);
                match g.add_pool(req_id_from_u64(req_n), PoolId::Shared, &ips, region_id) {
                    Ok(blocks_added) => ctl.send(&format!("OK {blocks_added}"))?,
                    Err(e) => ctl.send(&format_alloc_err(&e))?,
                }
            }
            "ASSIGN" => {
                let Some(ref g) = group else {
                    ctl.send("ERR NOT_STARTED")?;
                    continue;
                };
                if parts.len() != 5 {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                }
                let (Ok(req_n), Ok(job_seq), Ok(_worker_id), Ok(now_ms)) = (
                    parts[1].parse::<u64>(),
                    parts[2].parse::<u64>(),
                    parts[3].parse::<u64>(),
                    parts[4].parse::<u64>(),
                ) else {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                };
                match g.assign_placement(
                    req_id_from_u64(req_n),
                    JobId::new(1, job_seq),
                    PoolId::Shared,
                    now_ms,
                ) {
                    Ok(block) => {
                        let b = BlockInfo::from_egress(block);
                        ctl.send(&format!(
                            "OK {} {} {} {}",
                            b.ip_u32, b.block_index, b.port_start, b.port_count
                        ))?;
                    }
                    Err(e) => ctl.send(&format_alloc_err(&e))?,
                }
            }
            "ALLOC_CHUNK" => {
                let Some(ref g) = group else {
                    ctl.send("ERR NOT_STARTED")?;
                    continue;
                };
                if parts.len() != 5 {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                }
                let (Ok(req_n), Ok(worker_id), Ok(count), Ok(now_ms)) = (
                    parts[1].parse::<u64>(),
                    parts[2].parse::<u64>(),
                    parts[3].parse::<u16>(),
                    parts[4].parse::<u64>(),
                ) else {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                };
                match g.allocate_chunk(
                    req_id_from_u64(req_n),
                    worker_id,
                    PoolId::Shared,
                    count,
                    now_ms,
                ) {
                    Ok(blocks) => {
                        let mut out = format!("OK {}", blocks.len());
                        for blk in blocks {
                            let b = BlockInfo::from_egress(blk);
                            out.push_str(&format!(
                                " {}:{}:{}:{}",
                                b.ip_u32, b.block_index, b.port_start, b.port_count
                            ));
                        }
                        ctl.send(&out)?;
                    }
                    Err(e) => ctl.send(&format_alloc_err(&e))?,
                }
            }
            "RELEASE_SANDBOX" => {
                let Some(ref g) = group else {
                    ctl.send("ERR NOT_STARTED")?;
                    continue;
                };
                if parts.len() != 4 {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                }
                let (Ok(req_n), Ok(job_seq), Ok(now_ms)) = (
                    parts[1].parse::<u64>(),
                    parts[2].parse::<u64>(),
                    parts[3].parse::<u64>(),
                ) else {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                };
                match g.release_sandbox(
                    req_id_from_u64(req_n),
                    JobId::new(1, job_seq),
                    true,
                    now_ms,
                ) {
                    Ok(released) => ctl.send(&format!("OK {}", released.len()))?,
                    Err(e) => ctl.send(&format_alloc_err(&e))?,
                }
            }
            "LOOKUP" => {
                let Some(ref g) = group else {
                    ctl.send("ERR NOT_STARTED")?;
                    continue;
                };
                if parts.len() != 3 {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                }
                let (Ok(ip_u32), Ok(port)) = (parts[1].parse::<u32>(), parts[2].parse::<u16>())
                else {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                };
                match g.linearizable_lookup_owner(Ipv4Addr::from(ip_u32), port) {
                    Ok(LookupResult::Found(job_id)) => {
                        ctl.send(&format!("OK FOUND {}", job_id.sequence))?;
                    }
                    Ok(LookupResult::NotFound) => {
                        ctl.send("OK NOT_FOUND")?;
                    }
                    Ok(LookupResult::Pending) => {
                        ctl.send("OK PENDING")?;
                    }
                    Err(e) => ctl.send(&format_raft_err(&e))?,
                }
            }
            "BLOCKS_FOR" => {
                let Some(ref g) = group else {
                    ctl.send("ERR NOT_STARTED")?;
                    continue;
                };
                if parts.len() != 2 {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                }
                let Ok(job_seq) = parts[1].parse::<u64>() else {
                    ctl.send("ERR BAD_ARGS")?;
                    continue;
                };
                let blocks = g.blocks_for_sandbox(JobId::new(1, job_seq));
                let mut out = format!("OK {}", blocks.len());
                for blk in blocks {
                    let b = BlockInfo::from_egress(blk);
                    out.push_str(&format!(
                        " {}:{}:{}:{}",
                        b.ip_u32, b.block_index, b.port_start, b.port_count
                    ));
                }
                ctl.send(&out)?;
            }
            "CRASH" => {
                std::process::exit(137);
            }
            "SHUTDOWN" => {
                if let Some(g) = group.take() {
                    g.shutdown();
                }
                let _ = ctl.send("OK");
                break;
            }
            other => {
                ctl.send(&format!("ERR UNKNOWN_CMD {}", sanitize_line(other)))?;
            }
        }
    }

    if let Some(g) = group.take() {
        g.shutdown();
    }
    Ok(())
}

// ===========================================================================
// Driver Client & Cluster Handle
// ===========================================================================

struct NodeConn {
    node_id: NodeId,
    raft_addr: SocketAddr,
    ctl: Option<Ctl>,
    child: Option<ChildGuard>,
    wal_dir: Option<PathBuf>,
}

impl NodeConn {
    fn is_connected(&self) -> bool {
        self.ctl.is_some()
    }

    fn status(&mut self) -> Res<NodeStatus> {
        let ctl = self
            .ctl
            .as_mut()
            .ok_or_else(|| format!("node {} disconnected", self.node_id))?;
        let resp = ctl.request("STATUS")?;
        let parts: Vec<&str> = resp.split_whitespace().collect();
        if parts.len() != 6 || parts[0] != "STATUS" {
            return Err(format!("node {} bad STATUS reply: `{resp}`", self.node_id));
        }
        let is_leader = parts[1]
            .parse::<u8>()
            .map_err(|_| "bad is_leader".to_owned())?
            != 0;
        let lid = parts[2]
            .parse::<NodeId>()
            .map_err(|_| "bad leader_id".to_owned())?;
        let term = parts[3].parse::<u64>().map_err(|_| "bad term".to_owned())?;
        let commit_index = parts[4]
            .parse::<u64>()
            .map_err(|_| "bad commit_index".to_owned())?;
        let applied_index = parts[5]
            .parse::<u64>()
            .map_err(|_| "bad applied_index".to_owned())?;
        Ok(NodeStatus {
            is_leader,
            leader_id: if lid == 0 { None } else { Some(lid) },
            term,
            commit_index,
            applied_index,
        })
    }

    fn call_raw(&mut self, cmd: &str) -> Result<String, RpcError> {
        let Some(ref mut ctl) = self.ctl else {
            return Err(RpcError::Retryable {
                leader_hint: None,
                reason: format!("node {} disconnected", self.node_id),
            });
        };
        let resp = match ctl.request(cmd) {
            Ok(r) => r,
            Err(e) => {
                self.ctl = None;
                return Err(RpcError::Retryable {
                    leader_hint: None,
                    reason: e,
                });
            }
        };
        if resp.starts_with("OK") {
            return Ok(resp);
        }
        let parts: Vec<&str> = resp.split_whitespace().collect();
        if parts.len() >= 2 && parts[0] == "ERR" {
            match parts[1] {
                "NOT_LEADER" | "OUTCOME_UNKNOWN" => {
                    let hint = parts
                        .get(2)
                        .and_then(|s| s.parse::<NodeId>().ok())
                        .filter(|&id| id != 0);
                    return Err(RpcError::Retryable {
                        leader_hint: hint,
                        reason: resp,
                    });
                }
                "TIMEOUT" => {
                    return Err(RpcError::Retryable {
                        leader_hint: None,
                        reason: resp,
                    });
                }
                _ => return Err(RpcError::Fatal(resp)),
            }
        }
        Err(RpcError::Fatal(format!("unexpected reply: `{resp}`")))
    }

    fn blocks_for(&mut self, job_seq: u64) -> Res<Vec<BlockInfo>> {
        let resp = match self.call_raw(&format!("BLOCKS_FOR {job_seq}")) {
            Ok(r) => r,
            Err(RpcError::Retryable { reason, .. }) | Err(RpcError::Fatal(reason)) => {
                return Err(format!("node {} BLOCKS_FOR failed: {reason}", self.node_id));
            }
        };
        parse_block_list(&resp)
    }

    fn kill_hard(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Single-host mode: real OS SIGKILL + wait!
            self.ctl = None;
            child.kill_and_wait();
        } else if let Some(mut ctl) = self.ctl.take() {
            // 3-host peer mode: ask remote node to exit(137) immediately without graceful shutdown.
            let _ = ctl.send("CRASH");
        }
    }

    fn shutdown_graceful(&mut self) {
        if let Some(mut ctl) = self.ctl.take() {
            let _ = ctl.request("SHUTDOWN");
        }
        if let Some(mut child) = self.child.take() {
            child.wait_graceful(Duration::from_secs(5));
        }
    }
}

fn parse_block_tuple(s: &str) -> Res<BlockInfo> {
    let mut it = s.split(':');
    let ip_u32 = it
        .next()
        .ok_or("missing ip")?
        .parse::<u32>()
        .map_err(|_| "bad ip")?;
    let block_index = it
        .next()
        .ok_or("missing block_index")?
        .parse::<u16>()
        .map_err(|_| "bad block_index")?;
    let port_start = it
        .next()
        .ok_or("missing port_start")?
        .parse::<u16>()
        .map_err(|_| "bad port_start")?;
    let port_count = it
        .next()
        .ok_or("missing port_count")?
        .parse::<u16>()
        .map_err(|_| "bad port_count")?;
    Ok(BlockInfo {
        ip_u32,
        block_index,
        port_start,
        port_count,
    })
}

fn parse_block_list(resp: &str) -> Res<Vec<BlockInfo>> {
    let parts: Vec<&str> = resp.split_whitespace().collect();
    if parts.len() < 2 || parts[0] != "OK" {
        return Err(format!("unexpected block list reply: `{resp}`"));
    }
    let count: usize = parts[1].parse().map_err(|_| "bad block count")?;
    if parts.len() != 2 + count {
        return Err(format!(
            "block list count mismatch: expected {count}, got {}",
            parts.len() - 2
        ));
    }
    let mut blocks = Vec::with_capacity(count);
    for item in &parts[2..] {
        blocks.push(parse_block_tuple(item)?);
    }
    Ok(blocks)
}

fn parse_single_block(resp: &str) -> Res<BlockInfo> {
    let parts: Vec<&str> = resp.split_whitespace().collect();
    if parts.len() != 5 || parts[0] != "OK" {
        return Err(format!("unexpected ASSIGN reply: `{resp}`"));
    }
    Ok(BlockInfo {
        ip_u32: parts[1].parse().map_err(|_| "bad ip_u32")?,
        block_index: parts[2].parse().map_err(|_| "bad block_index")?,
        port_start: parts[3].parse().map_err(|_| "bad port_start")?,
        port_count: parts[4].parse().map_err(|_| "bad port_count")?,
    })
}

fn spawn_local_node(
    exe: &Path,
    node_id: NodeId,
    wal_dir: &Path,
    raft_listen: SocketAddr,
    durability: &str,
) -> Res<NodeConn> {
    let mut cmd = Command::new(exe);
    cmd.env("RVISOR_NET_ROLE", "node")
        .env("RVISOR_NODE_ID", node_id.to_string())
        .env("RVISOR_LISTEN", "127.0.0.1:0")
        .env("RVISOR_RAFT_LISTEN", raft_listen.to_string())
        .env("RVISOR_WAL_DIR", wal_dir)
        .env("RVISOR_WAL_DURABILITY", durability)
        .env("RVISOR_PRINT_LISTEN", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = cmd.spawn().ctx("spawn child node process")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "child stdout not piped".to_owned())?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .ctx("read child LISTENING line")?;
    let mut guard = ChildGuard::new(child);
    if n == 0 {
        guard.kill_and_wait();
        return Err(format!("node {node_id} exited before printing LISTENING"));
    }
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() != 2 || parts[0] != "LISTENING" {
        guard.kill_and_wait();
        return Err(format!(
            "node {node_id} printed unexpected startup line: `{}`",
            line.trim()
        ));
    }
    let ctrl_addr: SocketAddr = parts[1]
        .parse()
        .map_err(|_| format!("node {node_id} printed invalid control addr"))?;
    let mut ctl = Ctl::connect(ctrl_addr, CTRL_CONNECT_TIMEOUT, &format!("node {node_id}"))?;
    let hello = ctl.request("HELLO")?;
    let (reported_id, raft_addr) = parse_hello(&hello)?;
    if reported_id != node_id {
        return Err(format!(
            "node_id mismatch: expected {node_id}, got {reported_id}"
        ));
    }
    Ok(NodeConn {
        node_id,
        raft_addr,
        ctl: Some(ctl),
        child: Some(guard),
        wal_dir: Some(wal_dir.to_path_buf()),
    })
}

fn connect_remote_nodes(peers: &[SocketAddr]) -> Res<Vec<NodeConn>> {
    let mut nodes = Vec::with_capacity(peers.len());
    for (idx, &addr) in peers.iter().enumerate() {
        let label = format!("peer[{idx}]");
        let mut ctl = Ctl::connect(addr, CTRL_CONNECT_TIMEOUT, &label)?;
        let hello = ctl.request("HELLO")?;
        let (node_id, raft_addr) = parse_hello(&hello)?;
        nodes.push(NodeConn {
            node_id,
            raft_addr,
            ctl: Some(ctl),
            child: None,
            wal_dir: None,
        });
    }
    nodes.sort_by_key(|n| n.node_id);
    Ok(nodes)
}

fn parse_hello(resp: &str) -> Res<(NodeId, SocketAddr)> {
    let parts: Vec<&str> = resp.split_whitespace().collect();
    if parts.len() != 4 || parts[0] != "HELLO" {
        return Err(format!("unexpected HELLO reply: `{resp}`"));
    }
    let node_id: NodeId = parts[1].parse().map_err(|_| "bad node_id in HELLO")?;
    let raft_addr: SocketAddr = parts[2].parse().map_err(|_| "bad raft_addr in HELLO")?;
    let _pid: u32 = parts[3].parse().map_err(|_| "bad pid in HELLO")?;
    Ok((node_id, raft_addr))
}

fn start_cluster_cmd(nodes: &[NodeConn]) -> String {
    let mut cmd = String::from("START");
    for n in nodes {
        cmd.push_str(&format!(" {}={}", n.node_id, n.raft_addr));
    }
    cmd
}

// ===========================================================================
// Trial Execution & Invariant Verification
// ===========================================================================

struct TrialMetrics {
    trial: usize,
    election_ms: f64,
    steady_ops: usize,
    steady_ops_s: f64,
    commit_p50_ms: f64,
    commit_p95_ms: f64,
    commit_p99_ms: f64,
    failover_ms: f64,
    post_failover_p50_ms: f64,
    post_failover_p99_ms: f64,
    rejoin_ms: Option<f64>,
    double_alloc_count: usize,
    idempotent_ok: bool,
}

struct TrialConfig {
    steady_ops: usize,
    post_failover_ops: usize,
    single_host: bool,
    durability_str: String,
}

fn find_leader(
    nodes: &mut [NodeConn],
    min_term: u64,
    exclude: Option<NodeId>,
) -> Option<(usize, NodeStatus)> {
    let mut best: Option<(usize, NodeStatus)> = None;
    for (idx, node) in nodes.iter_mut().enumerate() {
        if Some(node.node_id) == exclude || !node.is_connected() {
            continue;
        }
        if let Ok(st) = node.status()
            && st.is_leader
            && st.term >= min_term
            && best.is_none_or(|(_, b)| st.term > b.term)
        {
            best = Some((idx, st));
        }
    }
    best
}

fn wait_for_leader(
    nodes: &mut [NodeConn],
    min_term: u64,
    exclude: Option<NodeId>,
    timeout: Duration,
) -> Res<(usize, NodeStatus)> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(found) = find_leader(nodes, min_term, exclude) {
            return Ok(found);
        }
        thread::sleep(POLL_INTERVAL);
    }
    Err(format!(
        "timed out waiting for leader (min_term={min_term}) after {}s",
        timeout.as_secs()
    ))
}

fn call_on_leader(
    nodes: &mut [NodeConn],
    leader_idx: &mut usize,
    cmd: &str,
    timeout: Duration,
) -> Res<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            return Err(format!("timed out running `{cmd}` on leader"));
        }
        if !nodes[*leader_idx].is_connected() {
            let (new_idx, _) = wait_for_leader(nodes, 1, None, Duration::from_secs(5))?;
            *leader_idx = new_idx;
        }
        match nodes[*leader_idx].call_raw(cmd) {
            Ok(resp) => return Ok(resp),
            Err(RpcError::Fatal(msg)) => return Err(format!("command `{cmd}` failed: {msg}")),
            Err(RpcError::Retryable { leader_hint, .. }) => {
                if let Some(hint_id) = leader_hint
                    && let Some(pos) = nodes
                        .iter()
                        .position(|n| n.node_id == hint_id && n.is_connected())
                {
                    *leader_idx = pos;
                } else if let Some((new_idx, _)) = find_leader(nodes, 1, None) {
                    *leader_idx = new_idx;
                }
                thread::sleep(POLL_INTERVAL);
            }
        }
    }
}

fn run_trial(
    trial: usize,
    nodes: &mut [NodeConn],
    cfg: &TrialConfig,
    exe: Option<&Path>,
) -> Res<TrialMetrics> {
    let start_cmd = start_cluster_cmd(nodes);
    let mut next_req_id: u64 = (trial as u64) * 1_000_000 + 1;
    let mut alloc_req = || -> u64 {
        let id = next_req_id;
        next_req_id += 1;
        id
    };

    // -----------------------------------------------------------------------
    // Phase A: Bootstrap & Leader Election
    // -----------------------------------------------------------------------
    let election_t0 = Instant::now();
    for node in nodes.iter_mut() {
        let resp = node.call_raw(&start_cmd).map_err(|e| match e {
            RpcError::Retryable { reason, .. } | RpcError::Fatal(reason) => {
                format!("node {} START failed: {reason}", node.node_id)
            }
        })?;
        if resp != "OK" {
            return Err(format!(
                "node {} START unexpected reply: `{resp}`",
                node.node_id
            ));
        }
    }
    let (mut leader_idx, _) = wait_for_leader(nodes, 1, None, ELECTION_TIMEOUT)?;
    let election_ms = election_t0.elapsed().as_secs_f64() * 1_000.0;

    // Register 64 public IPv4s into PoolId::Shared (64 * 1008 = 64,512 port blocks).
    let pool_req = alloc_req();
    call_on_leader(
        nodes,
        &mut leader_idx,
        &format!("ADD_POOL {pool_req} {REGION_ID} {POOL_IP_COUNT}"),
        Duration::from_secs(10),
    )?;

    // -----------------------------------------------------------------------
    // Phase B: Steady-State Replicated Commits
    // -----------------------------------------------------------------------
    let mut allocated_slots: HashSet<(u32, u16)> = HashSet::new();
    let mut allocated_jobs: HashMap<u64, BlockInfo> = HashMap::new();
    let double_alloc_count: usize = 0;
    let mut steady_lat_ns: Vec<u64> = Vec::with_capacity(cfg.steady_ops);

    let steady_t0 = Instant::now();
    for i in 0..cfg.steady_ops {
        let job_seq = (i as u64) + 1;
        let req_id = alloc_req();
        let now_ms = 1_000 + (i as u64);
        let cmd = format!("ASSIGN {req_id} {job_seq} {ASSIGN_WORKER_ID} {now_ms}");
        let op_t0 = Instant::now();
        let resp = call_on_leader(nodes, &mut leader_idx, &cmd, Duration::from_secs(10))?;
        steady_lat_ns.push(op_t0.elapsed().as_nanos() as u64);
        let block = parse_single_block(&resp)?;
        if !allocated_slots.insert((block.ip_u32, block.port_start)) {
            return Err(format!(
                "INVARIANT VIOLATION: duplicate block allocation in Phase B for job {job_seq}"
            ));
        }
        allocated_jobs.insert(job_seq, block);
    }
    let steady_elapsed_s = steady_t0.elapsed().as_secs_f64();
    let steady_ops_s = cfg.steady_ops as f64 / steady_elapsed_s.max(1e-9);

    // Also exercise ALLOC_CHUNK across the 3-node Raft quorum.
    let chunk_req = alloc_req();
    let chunk_resp = call_on_leader(
        nodes,
        &mut leader_idx,
        &format!("ALLOC_CHUNK {chunk_req} {CHUNK_WORKER_ID} {CHUNK_ALLOC_COUNT} 5000"),
        Duration::from_secs(10),
    )?;
    let chunk_blocks = parse_block_list(&chunk_resp)?;
    if chunk_blocks.len() != usize::from(CHUNK_ALLOC_COUNT) {
        return Err(format!(
            "ALLOC_CHUNK returned {} blocks, expected {CHUNK_ALLOC_COUNT}",
            chunk_blocks.len()
        ));
    }
    for blk in chunk_blocks {
        if !allocated_slots.insert((blk.ip_u32, blk.port_start)) {
            return Err(
                "INVARIANT VIOLATION: ALLOC_CHUNK collided with existing allocation".to_owned(),
            );
        }
    }

    steady_lat_ns.sort_unstable();
    let commit_p50_ms = percentile_ms(&steady_lat_ns, 0.50);
    let commit_p95_ms = percentile_ms(&steady_lat_ns, 0.95);
    let commit_p99_ms = percentile_ms(&steady_lat_ns, 0.99);

    // -----------------------------------------------------------------------
    // Phase C: Leader SIGKILL Failover & RequestId Idempotency
    // -----------------------------------------------------------------------
    let (old_leader_idx, old_status) = wait_for_leader(nodes, 1, None, Duration::from_secs(5))?;
    leader_idx = old_leader_idx;
    let old_leader_id = nodes[old_leader_idx].node_id;
    let old_leader_raft_addr = nodes[old_leader_idx].raft_addr;
    let old_leader_wal_dir = nodes[old_leader_idx].wal_dir.clone();
    let old_term = old_status.term;

    // Issue pre-kill allocation (req_pre) to verify idempotency across leader crash.
    let req_pre = alloc_req();
    let job_seq_pre = (cfg.steady_ops as u64) + 1000;
    let pre_cmd = format!("ASSIGN {req_pre} {job_seq_pre} {ASSIGN_WORKER_ID} 6000");
    let pre_resp = call_on_leader(nodes, &mut leader_idx, &pre_cmd, Duration::from_secs(10))?;
    let pre_block = parse_single_block(&pre_resp)?;
    if !allocated_slots.insert((pre_block.ip_u32, pre_block.port_start)) {
        return Err("INVARIANT VIOLATION: req_pre collided with existing allocation".to_owned());
    }
    allocated_jobs.insert(job_seq_pre, pre_block);

    // Prepare fresh RequestId for post-kill failover commit.
    let req_failover = alloc_req();
    let job_seq_failover = job_seq_pre + 1;
    let failover_assign_cmd =
        format!("ASSIGN {req_failover} {job_seq_failover} {ASSIGN_WORKER_ID} 7000");

    // Kill the leader HARD and start the failover stopwatch.
    nodes[old_leader_idx].kill_hard();
    let failover_t0 = Instant::now();

    let failover_deadline = Instant::now() + FAILOVER_TIMEOUT;
    let (new_leader_idx, failover_block) = loop {
        if Instant::now() >= failover_deadline {
            return Err(format!(
                "Phase C failover timed out after {}s waiting for new leader > term {old_term}",
                FAILOVER_TIMEOUT.as_secs()
            ));
        }
        let Some((cand_idx, st)) = find_leader(nodes, old_term + 1, Some(old_leader_id)) else {
            thread::sleep(POLL_INTERVAL);
            continue;
        };
        if st.term <= old_term {
            thread::sleep(POLL_INTERVAL);
            continue;
        }
        match nodes[cand_idx].call_raw(&failover_assign_cmd) {
            Ok(resp) => {
                let blk = parse_single_block(&resp)?;
                // Immediately verify quorum linearizable read on the new leader!
                let lookup_cmd = format!("LOOKUP {} {}", blk.ip_u32, blk.port_start);
                match nodes[cand_idx].call_raw(&lookup_cmd) {
                    Ok(lresp) if lresp == format!("OK FOUND {job_seq_failover}") => {
                        break (cand_idx, blk);
                    }
                    Ok(other) => {
                        return Err(format!(
                            "INVARIANT VIOLATION: post-failover LOOKUP returned `{other}`, expected `OK FOUND {job_seq_failover}`"
                        ));
                    }
                    Err(RpcError::Retryable { .. }) => {
                        thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                    Err(RpcError::Fatal(msg)) => {
                        return Err(format!("post-failover LOOKUP fatal error: {msg}"));
                    }
                }
            }
            Err(RpcError::Retryable { .. }) => {
                thread::sleep(POLL_INTERVAL);
            }
            Err(RpcError::Fatal(msg)) => {
                return Err(format!("post-failover ASSIGN fatal error: {msg}"));
            }
        }
    };
    let failover_ms = failover_t0.elapsed().as_secs_f64() * 1_000.0;
    leader_idx = new_leader_idx;

    if !allocated_slots.insert((failover_block.ip_u32, failover_block.port_start)) {
        return Err(
            "INVARIANT VIOLATION: failover_block collided with existing allocation".to_owned(),
        );
    }
    allocated_jobs.insert(job_seq_failover, failover_block);

    // Invariant 1: Re-sending req_pre with the SAME RequestId returns the EXACT same EgressBlock.
    let retry_pre_cmd = format!("ASSIGN {req_pre} {job_seq_pre} {ASSIGN_WORKER_ID} 7001");
    let retry_pre_resp = call_on_leader(
        nodes,
        &mut leader_idx,
        &retry_pre_cmd,
        Duration::from_secs(10),
    )?;
    let retry_pre_block = parse_single_block(&retry_pre_resp)?;
    let idempotent_ok = retry_pre_block == pre_block;
    if !idempotent_ok {
        return Err(format!(
            "INVARIANT VIOLATION: RequestId idempotency broken across leader crash: expected {pre_block:?}, got {retry_pre_block:?}"
        ));
    }

    // Invariant 2: Every single one of the N pre-failover sandboxes still maps to its exact
    // EgressBlock on the new leader (`blocks_for_sandbox` for all N + linearizable `LOOKUP` spot-checks).
    let spot_stride = (cfg.steady_ops / 10).max(1);
    for i in 0..cfg.steady_ops {
        let job_seq = (i as u64) + 1;
        let expected = allocated_jobs[&job_seq];
        let got = nodes[leader_idx].blocks_for(job_seq)?;
        if got != vec![expected] {
            return Err(format!(
                "INVARIANT VIOLATION: post-failover blocks_for({job_seq}) mismatch: expected [{expected:?}], got {got:?}"
            ));
        }
        if i == 0 || i + 1 == cfg.steady_ops || i % spot_stride == 0 {
            let lresp = call_on_leader(
                nodes,
                &mut leader_idx,
                &format!("LOOKUP {} {}", expected.ip_u32, expected.port_start),
                Duration::from_secs(10),
            )?;
            if lresp != format!("OK FOUND {job_seq}") {
                return Err(format!(
                    "INVARIANT VIOLATION: linearizable LOOKUP for pre-failover job {job_seq} returned `{lresp}`"
                ));
            }
        }
    }

    // Invariant 3: Run M post-failover assign_placement ops on the 2-of-3 surviving quorum and
    // assert zero block collisions with any pre-failover allocation.
    let mut post_lat_ns: Vec<u64> = Vec::with_capacity(cfg.post_failover_ops);
    let mut last_post_job = job_seq_failover;
    for i in 0..cfg.post_failover_ops {
        let job_seq = job_seq_failover + 1 + (i as u64);
        last_post_job = job_seq;
        let req_id = alloc_req();
        let now_ms = 8_000 + (i as u64);
        let cmd = format!("ASSIGN {req_id} {job_seq} {ASSIGN_WORKER_ID} {now_ms}");
        let op_t0 = Instant::now();
        let resp = call_on_leader(nodes, &mut leader_idx, &cmd, Duration::from_secs(10))?;
        post_lat_ns.push(op_t0.elapsed().as_nanos() as u64);
        let blk = parse_single_block(&resp)?;
        if !allocated_slots.insert((blk.ip_u32, blk.port_start)) {
            return Err(format!(
                "INVARIANT VIOLATION: duplicate block allocation in Phase C post-failover for job {job_seq}"
            ));
        }
        allocated_jobs.insert(job_seq, blk);
    }

    // Exercise RELEASE_SANDBOX on the surviving 2-of-3 quorum as well.
    let rel_req = alloc_req();
    let rel_resp = call_on_leader(
        nodes,
        &mut leader_idx,
        &format!("RELEASE_SANDBOX {rel_req} {last_post_job} 9000"),
        Duration::from_secs(10),
    )?;
    if rel_resp != "OK 1" {
        return Err(format!("RELEASE_SANDBOX expected `OK 1`, got `{rel_resp}`"));
    }

    post_lat_ns.sort_unstable();
    let post_failover_p50_ms = percentile_ms(&post_lat_ns, 0.50);
    let post_failover_p99_ms = percentile_ms(&post_lat_ns, 0.99);

    // -----------------------------------------------------------------------
    // Phase D (Single-Host Only): Crash Recovery / WAL Rejoin
    // -----------------------------------------------------------------------
    let rejoin_ms = if cfg.single_host {
        let exe_path = exe.ok_or("missing current_exe for Phase D rejoin")?;
        let wal_dir = old_leader_wal_dir.ok_or("missing wal_dir for Phase D rejoin")?;
        let target_commit = nodes[leader_idx].status()?.commit_index;

        let rejoin_t0 = Instant::now();
        let mut respawned = spawn_local_node(
            exe_path,
            old_leader_id,
            &wal_dir,
            old_leader_raft_addr,
            &cfg.durability_str,
        )?;
        let start_resp = respawned.call_raw(&start_cmd).map_err(|e| match e {
            RpcError::Retryable { reason, .. } | RpcError::Fatal(reason) => {
                format!("rejoined node {old_leader_id} START failed: {reason}")
            }
        })?;
        if start_resp != "OK" {
            return Err(format!(
                "rejoined node {old_leader_id} START unexpected reply: `{start_resp}`"
            ));
        }
        nodes[old_leader_idx] = respawned;

        let rejoin_deadline = Instant::now() + REJOIN_TIMEOUT;
        loop {
            if Instant::now() >= rejoin_deadline {
                return Err(format!(
                    "Phase D rejoin timed out after {}s waiting for node {old_leader_id} applied_index >= {target_commit}",
                    REJOIN_TIMEOUT.as_secs()
                ));
            }
            if let Ok(st) = nodes[old_leader_idx].status()
                && st.applied_index >= target_commit
            {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
        let elapsed_ms = rejoin_t0.elapsed().as_secs_f64() * 1_000.0;

        // Verify rejoined node caught up on post-failover committed state!
        let rejoined_blocks = nodes[old_leader_idx].blocks_for(job_seq_failover)?;
        if rejoined_blocks != vec![failover_block] {
            return Err(format!(
                "INVARIANT VIOLATION: rejoined node {old_leader_id} blocks_for({job_seq_failover}) mismatch: expected [{failover_block:?}], got {rejoined_blocks:?}"
            ));
        }
        Some(elapsed_ms)
    } else {
        None
    };

    Ok(TrialMetrics {
        trial,
        election_ms,
        steady_ops: cfg.steady_ops,
        steady_ops_s,
        commit_p50_ms,
        commit_p95_ms,
        commit_p99_ms,
        failover_ms,
        post_failover_p50_ms,
        post_failover_p99_ms,
        rejoin_ms,
        double_alloc_count,
        idempotent_ok,
    })
}

// ===========================================================================
// Top-Level Entry Points (Single-Host vs 3-Host Driver)
// ===========================================================================

fn run_single_host() -> Res<()> {
    let trials = env_usize("RVISOR_BENCH_TRIALS", DEFAULT_SINGLE_HOST_TRIALS)?;
    let steady_ops = env_usize("RVISOR_BENCH_OPS", DEFAULT_STEADY_OPS)?;
    let post_failover_ops = env_usize("RVISOR_BENCH_POST_OPS", DEFAULT_POST_FAILOVER_OPS)?;
    let durability = env_durability()?;
    let durability_str = match durability {
        WalDurability::Fdatasync => "fdatasync",
        WalDurability::WriteOnly => "writeonly",
        WalDurability::InMemory => "inmemory",
    }
    .to_owned();
    let exe = env::current_exe().ctx("resolve current_exe")?;

    let cfg = TrialConfig {
        steady_ops,
        post_failover_ops,
        single_host: true,
        durability_str,
    };

    println!(
        "port_block_failover: mode=single-host-3proc trials={trials} steady_ops={steady_ops} post_ops={post_failover_ops} durability={}",
        cfg.durability_str
    );

    let mut results = Vec::with_capacity(trials);
    for trial in 1..=trials {
        // TempDirGuards declared BEFORE nodes so nodes drop (killing children) before WAL dirs are removed.
        let wal_guards = [
            TempDirGuard::new(&format!("t{trial}-n1"))?,
            TempDirGuard::new(&format!("t{trial}-n2"))?,
            TempDirGuard::new(&format!("t{trial}-n3"))?,
        ];
        let loopback_ephemeral: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut nodes = vec![
            spawn_local_node(
                &exe,
                1,
                wal_guards[0].path(),
                loopback_ephemeral,
                &cfg.durability_str,
            )?,
            spawn_local_node(
                &exe,
                2,
                wal_guards[1].path(),
                loopback_ephemeral,
                &cfg.durability_str,
            )?,
            spawn_local_node(
                &exe,
                3,
                wal_guards[2].path(),
                loopback_ephemeral,
                &cfg.durability_str,
            )?,
        ];
        let trial_res = run_trial(trial, &mut nodes, &cfg, Some(&exe));
        for node in &mut nodes {
            node.shutdown_graceful();
        }
        drop(nodes);
        drop(wal_guards);
        let metrics = trial_res?;
        print_trial_row(&metrics);
        results.push(metrics);
    }

    print_summary(&results);
    Ok(())
}

fn run_driver() -> Res<()> {
    let peers = parse_peer_addrs()?;
    let trials = env_usize("RVISOR_BENCH_TRIALS", DEFAULT_PEER_TRIALS)?;
    let steady_ops = env_usize("RVISOR_BENCH_OPS", DEFAULT_STEADY_OPS)?;
    let post_failover_ops = env_usize("RVISOR_BENCH_POST_OPS", DEFAULT_POST_FAILOVER_OPS)?;
    let cfg = TrialConfig {
        steady_ops,
        post_failover_ops,
        single_host: false,
        durability_str: "remote".to_owned(),
    };

    println!(
        "port_block_failover: mode=3-host-peers trials={trials} steady_ops={steady_ops} post_ops={post_failover_ops}"
    );

    let mut results = Vec::with_capacity(trials);
    for trial in 1..=trials {
        let mut nodes = connect_remote_nodes(&peers)?;
        let trial_res = run_trial(trial, &mut nodes, &cfg, None);
        for node in &mut nodes {
            node.shutdown_graceful();
        }
        let metrics = trial_res?;
        print_trial_row(&metrics);
        results.push(metrics);
    }

    print_summary(&results);
    Ok(())
}

// ===========================================================================
// Statistics & Reporting
// ===========================================================================

fn percentile_ms(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx] as f64 / 1_000_000.0
}

fn spread(v: &[f64]) -> String {
    if v.is_empty() {
        return "n/a".to_owned();
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    format!("{:.2} [{:.2}-{:.2}]", s[s.len() / 2], s[0], s[s.len() - 1])
}

fn print_trial_row(m: &TrialMetrics) {
    let rejoin_str = match m.rejoin_ms {
        Some(v) => format!("{v:.2}"),
        None => "n/a".to_owned(),
    };
    println!(
        "trial={} election_ms={:.2} steady_ops={} steady_ops_s={:.1} commit_p50_ms={:.2} commit_p95_ms={:.2} commit_p99_ms={:.2} failover_ms={:.2} post_failover_p50_ms={:.2} post_failover_p99_ms={:.2} rejoin_ms={} double_alloc_count={} idempotent_ok={}",
        m.trial,
        m.election_ms,
        m.steady_ops,
        m.steady_ops_s,
        m.commit_p50_ms,
        m.commit_p95_ms,
        m.commit_p99_ms,
        m.failover_ms,
        m.post_failover_p50_ms,
        m.post_failover_p99_ms,
        rejoin_str,
        m.double_alloc_count,
        m.idempotent_ok,
    );
}

fn print_summary(results: &[TrialMetrics]) {
    let election: Vec<f64> = results.iter().map(|r| r.election_ms).collect();
    let ops_s: Vec<f64> = results.iter().map(|r| r.steady_ops_s).collect();
    let p50: Vec<f64> = results.iter().map(|r| r.commit_p50_ms).collect();
    let p95: Vec<f64> = results.iter().map(|r| r.commit_p95_ms).collect();
    let p99: Vec<f64> = results.iter().map(|r| r.commit_p99_ms).collect();
    let failover: Vec<f64> = results.iter().map(|r| r.failover_ms).collect();
    let post_p50: Vec<f64> = results.iter().map(|r| r.post_failover_p50_ms).collect();
    let post_p99: Vec<f64> = results.iter().map(|r| r.post_failover_p99_ms).collect();
    let rejoin: Vec<f64> = results.iter().filter_map(|r| r.rejoin_ms).collect();
    let total_double_alloc: usize = results.iter().map(|r| r.double_alloc_count).sum();
    let all_idempotent = results.iter().all(|r| r.idempotent_ok);

    println!(
        "=== summary over {} trials: median [min-max] ===",
        results.len()
    );
    println!("  election_ms          {}", spread(&election));
    println!("  steady_ops_s         {}", spread(&ops_s));
    println!("  commit_p50_ms        {}", spread(&p50));
    println!("  commit_p95_ms        {}", spread(&p95));
    println!("  commit_p99_ms        {}", spread(&p99));
    println!("  failover_ms          {}", spread(&failover));
    println!("  post_failover_p50_ms {}", spread(&post_p50));
    println!("  post_failover_p99_ms {}", spread(&post_p99));
    println!("  rejoin_ms            {}", spread(&rejoin));
    println!("  double_alloc_count   {total_double_alloc}");
    println!("  idempotent_ok        {all_idempotent}");
}
