#![forbid(unsafe_code)]

//! Real-TCP multi-crate M5 control-plane end-to-end integration test suite.
//!
//! Exercises all 5 M5 control-plane crates together over real loopback TCP sockets
//! (`127.0.0.1:0`), unique PID+counter temp directories cleaned on drop, RAII
//! shutdown guards, and condition-based waits (no blind sleeps):
//! - `rvisor-infra-membership` (3-node Raft C0 cluster + `"RVMB"` TCP servers)
//! - `rvisor-infra-log` (two independent 3-node Raft C1 `ReplicatedShardLog` clusters + `"RVSC"` TCP RPC servers)
//! - `rvisor-infra-api` (live binary discovering shards & workers via `--membership-addr` + multi-tenant authz/quotas)
//! - `rvisor-infra-scheduler` (columnar `WorkerTable`, `ReservationTracker`, Wasmtime `pack`/`spread` live swap, `MembershipWorkerBridge`)
//! - `rvisor-infra-autoscaler` (`DrainOrchestrator`, `MembershipDrainBackend`, `MembershipAutoscalerClient`)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_autoscaler::{
    AutoscalerError, CloudDriver, CloudInstanceId, CommittedPass, CordonAck, DrainBackend,
    DrainConfig, DrainOrchestrator, DrainTrigger, HostedJob, Locality as AutoscalerLocality,
    MaintenanceNotice, MembershipAutoscalerClient, MembershipDrainBackend, NoticeSource,
    SnapshotUploadOutcome, SourceWorkerState, StaticDriver, WorkerDrainTarget, parse_json,
    worker_record_to_drain_target,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, CreateBatchItem, NodeId, RaftConfig, RaftError,
    ReplicatedShardLog, ShardStateMachine, WalDurability,
};
use rvisor_infra_log::rpc::{ControlMessage, JobSummary, read_control_frame, write_control_frame};
use rvisor_infra_log::{CreateOutcome, JobState, route_shard};
use rvisor_infra_membership::{
    GroupId, JoinOutcome, Locality as MembershipLocality, MembershipClient, MembershipConfig,
    MembershipNode, MembershipServer, MembershipStateMachine, ReplicaEndpoint, ReplicaRole,
};
use rvisor_infra_scheduler::{
    BatchPlacementRequest, DEFAULT_JOIN_SHAPE_CLASS, MembershipBridgeConfig, SchedulerConfig,
    SchedulerServer,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, HashAlgorithm,
    HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobTier, JoinRequest, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome, RECORD_VERSION, ShardId, WorkerId,
    format_worker_id,
};

// ============================================================================
// Isolation, condition waiting, and binary helpers
// ============================================================================

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-m5-e2e-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create unique temp dir");
        Self(dir)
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

fn wait_until<F>(timeout: Duration, desc: &str, mut cond: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(cond(), "timed out after {timeout:?} waiting for: {desc}");
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000_000, |d| {
            u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
        })
}

struct ChildGuard {
    label: &'static str,
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(label: &'static str, cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {label}: {e}"));
        Self {
            label,
            child: Some(child),
        }
    }

    fn assert_still_running(&mut self) {
        if let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait().expect("try_wait child")
        {
            let mut stderr = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr);
            }
            self.child = None;
            panic!(
                "{} exited prematurely with {status}; stderr:\n{}",
                self.label,
                stderr.trim()
            );
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Ensure the `rvisor-infra-api` workspace binary is built and up-to-date, resolving
/// its exact executable path from `cargo build --message-format=json` (built once per test binary).
fn ensure_rvisor_api_binary() -> &'static PathBuf {
    static BIN_PATH: OnceLock<PathBuf> = OnceLock::new();
    BIN_PATH.get_or_init(|| {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args([
            "build",
            "-p",
            "rvisor-infra-api",
            "--bin",
            "rvisor-infra-api",
            "--message-format=json",
        ]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let output = cmd
            .output()
            .expect("invoke cargo build for rvisor-infra-api");
        assert!(
            output.status.success(),
            "failed to build rvisor-infra-api binary: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines().rev() {
            let Ok(val) = parse_json(line) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };
            if obj.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
                continue;
            }
            let is_api_bin = obj
                .get("target")
                .and_then(|v| v.as_object())
                .and_then(|t| t.get("name"))
                .and_then(|v| v.as_str())
                == Some("rvisor-infra-api");
            if is_api_bin && let Some(exe) = obj.get("executable").and_then(|v| v.as_str()) {
                let bin = PathBuf::from(exe);
                assert!(bin.is_file(), "expected built binary at {}", bin.display());
                return bin;
            }
        }
        panic!("cargo build did not report an executable path for rvisor-infra-api");
    })
}

fn wait_for_addr_file(path: &Path, child: &mut ChildGuard, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        child.assert_still_running();
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(addr) = text.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(15));
    }
    child.assert_still_running();
    panic!(
        "timed out after {timeout:?} waiting for addr file {}",
        path.display()
    );
}

// ============================================================================
// Real 3-node Raft C0 Membership Cluster Guard
// ============================================================================

struct MembershipClusterGuard {
    nodes: HashMap<NodeId, Arc<MembershipNode>>,
    servers: HashMap<NodeId, MembershipServer>,
    _temp_dir: TempDirGuard,
}

impl MembershipClusterGuard {
    fn start_3node(label: &str, cfg: MembershipConfig) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<MembershipStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = MembershipNode::bind_ephemeral().expect("bind membership raft peer");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(addrs);
        let mut nodes = HashMap::new();
        let mut servers = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = temp_dir.path().join(format!("c0-node-{id}"));
            let raft_cfg = RaftConfig::new(
                id,
                cluster_cfg.clone(),
                WalDurability::WriteOnly,
                Some(state_dir),
            );
            let node = Arc::new(
                MembershipNode::spawn(cfg.clone(), raft_cfg, Some(b))
                    .expect("spawn membership node"),
            );
            let server =
                MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind membership rpc");
            nodes.insert(id, node);
            servers.insert(id, server);
        }
        let guard = Self {
            nodes,
            servers,
            _temp_dir: temp_dir,
        };
        guard.wait_for_leader(Duration::from_secs(5), None);
        guard
    }

    fn all_rpc_addrs(&self) -> Vec<SocketAddr> {
        let mut pairs: Vec<(NodeId, SocketAddr)> = self
            .servers
            .iter()
            .map(|(&id, srv)| (id, srv.local_addr()))
            .collect();
        pairs.sort_unstable_by_key(|(id, _)| *id);
        pairs.into_iter().map(|(_, a)| a).collect()
    }

    fn rpc_addr(&self, node_id: NodeId) -> SocketAddr {
        self.servers[&node_id].local_addr()
    }

    fn wait_for_leader(&self, timeout: Duration, exclude: Option<NodeId>) -> Arc<MembershipNode> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && !n.is_stopped() && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(leader) = best {
                return leader;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("C0 membership cluster failed to elect leader within {timeout:?}");
    }

    fn kill_node(&self, node_id: NodeId) {
        if let Some(srv) = self.servers.get(&node_id) {
            srv.shutdown();
        }
        if let Some(node) = self.nodes.get(&node_id) {
            node.kill();
        }
    }

    fn call_leader_tcp<T, F>(&self, mut op: F) -> T
    where
        F: FnMut(&mut MembershipClient) -> Result<T, rvisor_infra_membership::MembershipError>,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let leader = self.wait_for_leader(Duration::from_secs(5), None);
            let addr = self.rpc_addr(leader.node_id());
            if let Ok(mut client) = MembershipClient::connect_timeout(addr, Duration::from_secs(2))
                && let Ok(val) = op(&mut client)
            {
                return val;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("C0 TCP leader RPC did not succeed before timeout");
    }

    fn join_worker(&self, req: JoinRequest, loc: MembershipLocality) -> JoinOutcome {
        self.call_leader_tcp(|c| c.join_with_locality(req.clone(), loc.clone()))
    }

    fn set_group_replicas(&self, group_id: GroupId, replicas: Vec<ReplicaEndpoint>) {
        let _ = self.call_leader_tcp(|c| c.set_group_replicas(group_id, replicas.clone()));
    }
}

impl Drop for MembershipClusterGuard {
    fn drop(&mut self) {
        for srv in self.servers.values() {
            srv.shutdown();
        }
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

// ============================================================================
// Real 3-node Raft C1 ReplicatedShardLog Cluster + "RVSC" TCP ShardRpcServer
// ============================================================================

struct ShardRpcShared {
    log: Arc<ReplicatedShardLog>,
    peer_rpc_addrs: Arc<Mutex<HashMap<NodeId, SocketAddr>>>,
    stop: AtomicBool,
    next_conn_id: AtomicU64,
    active_streams: Mutex<HashMap<u64, TcpStream>>,
    client_threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ShardRpcShared {
    fn reap_finished(&self) {
        let mut guard = self
            .client_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.len() {
            if guard[i].is_finished() {
                let h = guard.swap_remove(i);
                let _ = h.join();
            } else {
                i += 1;
            }
        }
    }
}

struct ShardConnGuard {
    conn_id: u64,
    shared: Arc<ShardRpcShared>,
}

impl Drop for ShardConnGuard {
    fn drop(&mut self) {
        let mut streams = self
            .shared
            .active_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(s) = streams.remove(&self.conn_id) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// Real `"RVSC"` TCP RPC server exposing a [`ReplicatedShardLog`] replica to `rvisor-infra-api`.
struct ShardRpcServer {
    local_addr: SocketAddr,
    shared: Arc<ShardRpcShared>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl ShardRpcServer {
    fn bind_ephemeral(
        log: Arc<ReplicatedShardLog>,
        peer_rpc_addrs: Arc<Mutex<HashMap<NodeId, SocketAddr>>>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind shard rpc listener");
        listener.set_nonblocking(true).expect("set nonblocking");
        let local_addr = listener.local_addr().expect("shard rpc local_addr");

        let shared = Arc::new(ShardRpcShared {
            log,
            peer_rpc_addrs,
            stop: AtomicBool::new(false),
            next_conn_id: AtomicU64::new(1),
            active_streams: Mutex::new(HashMap::new()),
            client_threads: Mutex::new(Vec::new()),
        });

        let accept_shared = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name(format!(
                "e2e-shard-rpc-s{}-n{}",
                shared.log.shard_id(),
                shared.log.node_id()
            ))
            .spawn(move || shard_rpc_accept_loop(listener, accept_shared))
            .expect("spawn shard rpc accept thread");

        Self {
            local_addr,
            shared,
            accept_thread: Mutex::new(Some(accept_thread)),
        }
    }

    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn shutdown(&self) {
        if self.shared.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut streams = self
                .shared
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, s) in streams.drain() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        if let Some(h) = self
            .accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .shared
                .client_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for ShardRpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn shard_rpc_accept_loop(listener: TcpListener, shared: Arc<ShardRpcShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                shared.reap_finished();
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let Ok(cloned) = stream.try_clone() else {
                    continue;
                };
                let conn_id = shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
                {
                    let mut streams = shared
                        .active_streams
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if shared.stop.load(Ordering::Acquire) {
                        let _ = stream.shutdown(Shutdown::Both);
                        break;
                    }
                    streams.insert(conn_id, cloned);
                }
                let conn_shared = Arc::clone(&shared);
                if let Ok(h) = thread::Builder::new()
                    .name(format!("e2e-shard-conn-{conn_id}"))
                    .spawn(move || {
                        let _guard = ShardConnGuard {
                            conn_id,
                            shared: Arc::clone(&conn_shared),
                        };
                        handle_shard_rpc_client(stream, conn_shared);
                    })
                {
                    shared
                        .client_threads
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(h);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                shared.reap_finished();
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn handle_shard_rpc_client(mut stream: TcpStream, shared: Arc<ShardRpcShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        let (hdr, msg) = match read_control_frame(&mut stream) {
            Ok(pair) => pair,
            Err(rvisor_infra_log::rpc::RpcError::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(_) => break,
        };
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let Some(reply) = dispatch_shard_rpc(&shared, msg) else {
            // Close connection on non-leader read so the client rotates to the active leader.
            break;
        };
        if write_control_frame(&mut stream, hdr.correlation_id, &reply).is_err() {
            break;
        }
    }
}

fn dispatch_shard_rpc(shared: &ShardRpcShared, msg: ControlMessage) -> Option<ControlMessage> {
    let log = &shared.log;
    match msg {
        ControlMessage::Ping => Some(ControlMessage::Pong {
            shard_id: log.shard_id(),
            leader_term: log.leader_term(),
            log_index: log.applied_index(),
        }),
        ControlMessage::AppendCreate {
            request,
            now_unix_ms,
            ..
        } => {
            let reply = match log.append_creates(now_unix_ms, vec![request]) {
                Ok(batch) => match batch.items.into_iter().next() {
                    Some(CreateBatchItem::Created(job_id)) => ControlMessage::AppendCreateReply {
                        outcome: Some(CreateOutcome {
                            job_id,
                            log_index: batch.log_index,
                            deduplicated: false,
                        }),
                        error: None,
                    },
                    Some(CreateBatchItem::Deduplicated(job_id)) => {
                        ControlMessage::AppendCreateReply {
                            outcome: Some(CreateOutcome {
                                job_id,
                                log_index: batch.log_index,
                                deduplicated: true,
                            }),
                            error: None,
                        }
                    }
                    Some(CreateBatchItem::Error(err)) => ControlMessage::AppendCreateReply {
                        outcome: None,
                        error: Some(err),
                    },
                    None => ControlMessage::AppendCreateReply {
                        outcome: None,
                        error: Some("empty batch reply".into()),
                    },
                },
                Err(RaftError::NotLeader { leader_hint, .. }) => {
                    let hint_addr = leader_hint.and_then(|nid| {
                        shared
                            .peer_rpc_addrs
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&nid)
                            .copied()
                    });
                    let err_msg = match hint_addr {
                        Some(addr) => format!("NotLeader: redirect={addr}"),
                        None => "not leader".into(),
                    };
                    ControlMessage::AppendCreateReply {
                        outcome: None,
                        error: Some(err_msg),
                    }
                }
                Err(
                    RaftError::Timeout | RaftError::NodeStopped | RaftError::OutcomeUnknown { .. },
                ) => ControlMessage::AppendCreateReply {
                    outcome: None,
                    error: Some("NotLeader: leader unavailable".into()),
                },
                Err(other) => ControlMessage::AppendCreateReply {
                    outcome: None,
                    error: Some(other.to_string()),
                },
            };
            Some(reply)
        }
        ControlMessage::QueryJob { job_id } => {
            let entry = log.read_job(job_id).ok()?;
            Some(match entry {
                Some(e) => ControlMessage::QueryJobReply {
                    found: true,
                    job_id,
                    state: e.state,
                    create_request: Some(e.create_request),
                    placement: e.current_placement,
                    ready: false,
                    control_endpoint: String::new(),
                    failed_code: 0,
                    failed_message: String::new(),
                    exit: e.last_exit,
                    exit_count: e.exit_count,
                    last_snapshot: e.last_snapshot,
                    last_snapshot_incarnation: e.last_snapshot_incarnation,
                    incarnation: e.incarnation,
                    result: e.result,
                },
                None => ControlMessage::QueryJobReply {
                    found: false,
                    job_id,
                    state: JobState::Pending,
                    create_request: None,
                    placement: None,
                    ready: false,
                    control_endpoint: String::new(),
                    failed_code: 0,
                    failed_message: String::new(),
                    exit: None,
                    exit_count: 0,
                    last_snapshot: None,
                    last_snapshot_incarnation: 0,
                    incarnation: 0,
                    result: None,
                },
            })
        }
        ControlMessage::ListJobs => {
            let jobs = log
                .node()
                .linearizable_query(|sm| {
                    let mut out = Vec::with_capacity(sm.shard_log().job_count());
                    for entry in sm.shard_log().jobs() {
                        let (worker_id, attempt, epoch) = if let Some(p) = entry.current_placement {
                            (p.worker_id, p.attempt, p.epoch)
                        } else if let Some(ex) = entry.last_exit {
                            (ex.worker_id, ex.attempt, ex.epoch)
                        } else {
                            (0, Attempt(0), PlacementEpoch(0))
                        };
                        out.push(JobSummary {
                            job_id: entry.job_id,
                            tenant_id: entry.create_request.tenant_id,
                            runtime: entry.create_request.runtime,
                            tier: entry
                                .create_request
                                .flags
                                .tier()
                                .unwrap_or(rvisor_protocol::JobTier::OnDemand),
                            preemption_outcome: entry
                                .create_request
                                .flags
                                .preemption_outcome()
                                .unwrap_or(rvisor_protocol::PreemptionOutcome::Move),
                            cpu_millis: entry.create_request.cpu_millis,
                            memory_mib: entry.create_request.memory_mib,
                            state: entry.state,
                            worker_id,
                            attempt,
                            epoch,
                            control_endpoint: String::new(),
                            exit_code: entry.last_exit.map(|ex| ex.exit_code),
                            exit_reason: entry.last_exit.map(|ex| ex.reason),
                        });
                    }
                    out.sort_unstable_by_key(|s| s.job_id);
                    out
                })
                .ok()?;
            Some(ControlMessage::ListJobsReply { jobs })
        }
        ControlMessage::WaitReady { job_id, .. } => {
            let entry = log.read_job(job_id).ok()?;
            Some(match entry {
                Some(e) => ControlMessage::WaitReadyReply {
                    found: true,
                    job_id,
                    state: e.state,
                    placement: e.current_placement,
                    ready: false,
                    control_endpoint: String::new(),
                    failed_code: 0,
                    failed_message: String::new(),
                    exit: e.last_exit,
                    exit_count: e.exit_count,
                },
                None => ControlMessage::WaitReadyReply {
                    found: false,
                    job_id,
                    state: JobState::Pending,
                    placement: None,
                    ready: false,
                    control_endpoint: String::new(),
                    failed_code: 0,
                    failed_message: String::new(),
                    exit: None,
                    exit_count: 0,
                },
            })
        }
        ControlMessage::ListWorkers => Some(ControlMessage::ListWorkersReply {
            workers: Vec::new(),
        }),
        ControlMessage::LiveJobRoots => {
            let roots = log.live_job_roots().ok()?;
            Some(ControlMessage::LiveJobRootsReply { roots })
        }
        ControlMessage::GetShardCapabilities => {
            let caps = log.capabilities();
            Some(ControlMessage::ShardCapabilitiesReply {
                supported_version: caps.supported_version,
                effective_version: caps.effective_version,
            })
        }
        ControlMessage::RegisterWorker { .. }
        | ControlMessage::UnregisterWorker { .. }
        | ControlMessage::ReportReady { .. } => Some(ControlMessage::Ack),
        _ => None,
    }
}

struct ReplicatedShardClusterGuard {
    shard_id: ShardId,
    nodes: HashMap<NodeId, Arc<ReplicatedShardLog>>,
    rpc_servers: HashMap<NodeId, ShardRpcServer>,
    _temp_dir: TempDirGuard,
}

impl ReplicatedShardClusterGuard {
    fn start_3node(label: &str, shard_id: ShardId) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<ShardStateMachine>> = Vec::with_capacity(3);
        let mut raft_addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = ReplicatedShardLog::bind_ephemeral().expect("bind shard raft peer");
            raft_addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);
        let peer_rpc_addrs = Arc::new(Mutex::new(HashMap::new()));

        let mut nodes = HashMap::new();
        let mut rpc_servers = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = temp_dir.path().join(format!("s{shard_id}-node-{id}"));
            let raft_cfg = RaftConfig::new(
                id,
                cluster_cfg.clone(),
                WalDurability::WriteOnly,
                Some(state_dir),
            );
            let node = Arc::new(
                ReplicatedShardLog::spawn(shard_id, raft_cfg, Some(b))
                    .expect("spawn replicated shard node"),
            );
            let rpc =
                ShardRpcServer::bind_ephemeral(Arc::clone(&node), Arc::clone(&peer_rpc_addrs));
            peer_rpc_addrs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, rpc.local_addr());
            nodes.insert(id, node);
            rpc_servers.insert(id, rpc);
        }

        let guard = Self {
            shard_id,
            nodes,
            rpc_servers,
            _temp_dir: temp_dir,
        };
        guard.wait_for_leader(Duration::from_secs(5), None);
        guard
    }

    fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Arc<ReplicatedShardLog> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && !n.node().is_stopped() && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(leader) = best {
                return leader;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "shard {} Raft cluster failed to elect leader within {timeout:?}",
            self.shard_id
        );
    }

    fn kill_node(&self, node_id: NodeId) {
        if let Some(srv) = self.rpc_servers.get(&node_id) {
            srv.shutdown();
        }
        if let Some(node) = self.nodes.get(&node_id) {
            node.kill();
        }
    }

    fn replica_endpoints(&self, region: &str) -> Vec<ReplicaEndpoint> {
        let mut ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .map(|id| ReplicaEndpoint {
                node_id: id,
                raft_addr: self.nodes[&id].local_addr().to_string(),
                client_addr: self.rpc_servers[&id].local_addr().to_string(),
                region_id: region.into(),
                az_id: format!("{region}-az{id}"),
                role: ReplicaRole::Voter,
            })
            .collect()
    }
}

impl Drop for ReplicatedShardClusterGuard {
    fn drop(&mut self) {
        for srv in self.rpc_servers.values() {
            srv.shutdown();
        }
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

// ============================================================================
// HTTP/1.1 & fixture helpers
// ============================================================================

struct HttpResp {
    status: u16,
    body: String,
}

fn http_send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .expect("connect to rvisor-infra-api");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for &(k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write HTTP req");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .expect("read HTTP status line");
    assert!(n > 0, "unexpected EOF reading HTTP status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid status line: {status_line:?}"));

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let hn = reader.read_line(&mut line).expect("read header");
        assert!(hn > 0, "unexpected EOF reading HTTP headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse::<usize>().expect("parse Content-Length");
        }
    }

    let mut buf = vec![0u8; content_length];
    reader.read_exact(&mut buf).expect("read HTTP body");
    HttpResp {
        status,
        body: String::from_utf8(buf).expect("UTF-8 HTTP body"),
    }
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let pat = format!(r#""{key}":""#);
    let start = body.find(&pat)? + pat.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn make_probe(reclaimable: bool, cpu_millis: u32, mem_mib: u32, build_byte: u8) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: mem_mib,
        total_cpu_millis: cpu_millis,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [build_byte; 32],
        gpu_classes: Vec::new(),
    }
}

fn make_join_request(
    identity: &str,
    port: u16,
    reclaimable: bool,
    cpu_millis: u32,
    mem_mib: u32,
) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.into(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: make_probe(reclaimable, cpu_millis, mem_mib, 0x42),
    }
}

fn make_placement_req(seq: u64, tier: JobTier, cpu: u32, mem: u32) -> BatchPlacementRequest {
    let mut request_id = [0u8; 16];
    request_id[0..8].copy_from_slice(&seq.to_le_bytes());
    let req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: DEFAULT_JOIN_SHAPE_CLASS,
        tenant_id: 1,
        request_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0x5A; 32],
        cpu_millis: cpu,
        memory_mib: mem,
        deadline_unix_ms: now_unix_ms() + 120_000,
        flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    BatchPlacementRequest::new(JobId::new(0, seq), req)
}

/// Deterministic request_id generator that targets a specific shard (`0` or `1`)
/// under `SplitAcrossShards` routing so Test 1 exercises both Shard 0 and Shard 1 reliably.
fn find_request_id_for_shard(
    tenant_id: u64,
    target_shard: ShardId,
    start_nonce: u64,
) -> (String, [u8; 16]) {
    for nonce in start_nonce..start_nonce + 10_000 {
        let mut rid = [0u8; 16];
        rid[0..8].copy_from_slice(&tenant_id.to_le_bytes());
        rid[8..16].copy_from_slice(&nonce.to_le_bytes());
        let probe_req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag(0),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id,
            request_id: rid,
            manifest_digest: [0u8; 32],
            spec_digest: [0u8; 32],
            cpu_millis: 500,
            memory_mib: 256,
            deadline_unix_ms: u64::MAX,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        if route_shard(&probe_req, 2) == target_shard {
            let hex: String = rid.iter().map(|b| format!("{b:02x}")).collect();
            return (hex, rid);
        }
    }
    panic!("could not find request_id hashing to shard {target_shard}");
}

// ============================================================================
// Test 1: Multi-shard Raft + C0 discovery + API tenancy + Wasm live swap + leader failover
// ============================================================================

#[test]
fn e2e_multishard_raft_c0_discovery_api_wasm_live_swap_and_leader_failover() {
    // 1. Boot real 3-node Raft C0 membership cluster.
    let c0 = MembershipClusterGuard::start_3node("t1-c0", MembershipConfig::default());

    // 2. Boot 2 independent 3-node Raft C1 ReplicatedShardLog clusters (Shard 0 & Shard 1)
    //    with real "RVSC" TCP ShardRpcServers and register both replica sets in C0.
    let shard0 = ReplicatedShardClusterGuard::start_3node("t1-s0", 0);
    let shard1 = ReplicatedShardClusterGuard::start_3node("t1-s1", 1);
    c0.set_group_replicas(GroupId::log_shard(0), shard0.replica_endpoints("us-east-1"));
    c0.set_group_replicas(GroupId::log_shard(1), shard1.replica_endpoints("us-east-1"));

    // 3. Boot real rvisor-infra-api binary discovering both shards via --membership-addr
    //    (MembershipApiBridge::discover_shard_configs) and wired for live C0 worker listing.
    let api_tmp = TempDirGuard::new("t1-api");
    let addr_file = api_tmp.path().join("api.addr");
    let admin_key = "e2e-admin-master-key-0001";
    let c0_addrs = c0.all_rpc_addrs();

    let api_bin = ensure_rvisor_api_binary();
    let mut api_cmd = Command::new(api_bin);
    api_cmd
        .args(["--listen", "127.0.0.1:0"])
        .args(["--api-key", admin_key])
        .args(["--batch-window-ms", "2"])
        .arg("--addr-file")
        .arg(&addr_file);
    for a in &c0_addrs {
        api_cmd.arg("--membership-addr").arg(a.to_string());
    }
    let mut api_proc = ChildGuard::spawn("rvisor-infra-api", &mut api_cmd);
    let api_addr = wait_for_addr_file(&addr_file, &mut api_proc, Duration::from_secs(10));

    wait_until(Duration::from_secs(5), "API /healthz ready", || {
        api_proc.assert_still_running();
        let resp = http_send(api_addr, "GET", "/healthz", &[], "");
        resp.status == 200
    });

    // Provision 2 isolated tenants with per-tenant quotas & distinct bearer API keys.
    let admin_auth = format!("Bearer {admin_key}");
    let tenant_a_key = "e2e-tenant-a-key-101";
    let tenant_b_key = "e2e-tenant-b-key-202";

    let create_ta = http_send(
        api_addr,
        "POST",
        "/v1/tenants",
        &[
            ("Authorization", &admin_auth),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"tenant_id":101,"name":"tenant-a","quota_mode":"split_across_shards","api_key":"{tenant_a_key}","on_demand":{{"max_concurrent_jobs":32,"max_memory_mib":32768,"max_create_rate_per_sec":200,"burst":200}},"spot":{{"max_concurrent_jobs":32,"max_memory_mib":32768,"max_create_rate_per_sec":200,"burst":200}}}}"#
        ),
    );
    assert_eq!(create_ta.status, 201, "create tenant A: {}", create_ta.body);

    let create_tb = http_send(
        api_addr,
        "POST",
        "/v1/tenants",
        &[
            ("Authorization", &admin_auth),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"tenant_id":202,"name":"tenant-b","quota_mode":"split_across_shards","api_key":"{tenant_b_key}","on_demand":{{"max_concurrent_jobs":8,"max_memory_mib":4096,"max_create_rate_per_sec":100,"burst":100}},"spot":{{"max_concurrent_jobs":8,"max_memory_mib":4096,"max_create_rate_per_sec":100,"burst":100}}}}"#
        ),
    );
    assert_eq!(create_tb.status, 201, "create tenant B: {}", create_tb.body);

    // 4. Boot rvisor-infra-scheduler subscribed to C0 via MembershipWorkerBridge running Wasmtime pack.wasm.
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    sched.swap_builtin_pack().expect("swap to pack.wasm");
    let (plugin_name, _) = sched.active_plugin_info().expect("active plugin");
    assert!(
        plugin_name.contains("pack"),
        "expected pack plugin, got {plugin_name}"
    );
    sched
        .attach_membership_bridge(MembershipBridgeConfig::tcp(c0_addrs.clone()))
        .expect("attach membership bridge");

    // 5. Join 4 workers into C0 -> wait for MembershipWorkerBridge to converge all 4 into WorkerTable.
    let mut joined_wids = Vec::new();
    for i in 0..4u16 {
        let reclaimable = i >= 2;
        let loc = MembershipLocality::new(
            "us-east-1",
            format!("us-east-1{}", if i % 2 == 0 { "a" } else { "b" }),
            format!("vpc-{}", i % 2 + 1),
        );
        let out = c0.join_worker(
            make_join_request(&format!("e2e-w{i}"), 45_000 + i, reclaimable, 8_000, 16_384),
            loc,
        );
        joined_wids.push(out.record.worker_id);
    }

    wait_until(
        Duration::from_secs(5),
        "MembershipWorkerBridge converges all 4 workers into WorkerTable",
        || sched.worker_table_len() == 4,
    );

    // Verify admin GET /v1/frontend/workers returns all 4 workers while Tenant A gets 403!
    let ta_auth = format!("Bearer {tenant_a_key}");
    let tb_auth = format!("Bearer {tenant_b_key}");

    let admin_workers = http_send(
        api_addr,
        "GET",
        "/v1/frontend/workers",
        &[("Authorization", &admin_auth)],
        "",
    );
    assert_eq!(
        admin_workers.status, 200,
        "admin frontend workers: {}",
        admin_workers.body
    );
    assert!(
        admin_workers.body.contains(r#""total":4"#),
        "expected 4 workers in frontend summary: {}",
        admin_workers.body
    );
    for wid in &joined_wids {
        assert!(
            admin_workers
                .body
                .contains(&format!(r#""worker_id":"{}""#, format_worker_id(*wid))),
            "missing worker {wid} in {}",
            admin_workers.body
        );
    }

    let ta_workers = http_send(
        api_addr,
        "GET",
        "/v1/frontend/workers",
        &[("Authorization", &ta_auth)],
        "",
    );
    assert_eq!(ta_workers.status, 403, "Tenant A must get 403 on workers");
    let ta_workers_v1 = http_send(
        api_addr,
        "GET",
        "/v1/workers",
        &[("Authorization", &ta_auth), ("Accept", "application/json")],
        "",
    );
    assert_eq!(
        ta_workers_v1.status, 403,
        "Tenant A must get 403 on /v1/workers"
    );

    // 6. Verify Wasmtime pack.wasm behavior and live zero-downtime swap to spread.wasm while requests flow!
    let p1 = sched.place_batch(&[make_placement_req(1, JobTier::OnDemand, 1000, 1024)]);
    let w_pack_first = p1.decisions[0].worker_id.expect("first pack placement");
    // Record reservation on w_pack_first so it is now more utilized than the other on-demand worker.
    sched.record_reservation(w_pack_first, JobId::new(0, 1), 1000, 1024);
    let p2 = sched.place_batch(&[make_placement_req(2, JobTier::OnDemand, 1000, 1024)]);
    assert_eq!(
        p2.decisions[0].worker_id,
        Some(w_pack_first),
        "pack.wasm must pack onto the already-loaded on-demand worker"
    );

    // Submit pre-failover creates across Shard 0 & Shard 1 for Tenant A and Tenant B.
    let mut expected_ta_jobs: BTreeMap<String, String> = BTreeMap::new();
    let mut expected_tb_jobs: BTreeMap<String, String> = BTreeMap::new();

    for idx in 0..4u64 {
        let target_shard = (idx % 2) as ShardId;
        let (rid_hex, _) = find_request_id_for_shard(101, target_shard, 100 + idx * 100);
        let resp = http_send(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &ta_auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            &format!(
                r#"{{"request_id":"{rid_hex}","tier":"on-demand","cpu_millis":500,"memory_mib":256}}"#
            ),
        );
        assert_eq!(
            resp.status, 201,
            "pre-failover TA create {idx}: {}",
            resp.body
        );
        let jid = extract_json_str(&resp.body, "job_id").expect("job_id");
        assert!(
            jid.parse::<JobId>()
                .is_ok_and(|id| id.shard == target_shard),
            "expected shard {target_shard} job_id, got {jid}"
        );
        expected_ta_jobs.insert(rid_hex, jid);
    }

    for idx in 0..2u64 {
        let target_shard = (idx % 2) as ShardId;
        let (rid_hex, _) = find_request_id_for_shard(202, target_shard, 1_000 + idx * 100);
        let resp = http_send(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &tb_auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            &format!(
                r#"{{"request_id":"{rid_hex}","tier":"on-demand","cpu_millis":500,"memory_mib":256}}"#
            ),
        );
        assert_eq!(
            resp.status, 201,
            "pre-failover TB create {idx}: {}",
            resp.body
        );
        let jid = extract_json_str(&resp.body, "job_id").expect("job_id");
        assert!(
            jid.parse::<JobId>()
                .is_ok_and(|id| id.shard == target_shard)
        );
        expected_tb_jobs.insert(rid_hex, jid);
    }

    // Verify Tenant B's per-tenant memory quota is enforced (exceeding per-shard limit -> 403).
    let (over_quota_rid, _) = find_request_id_for_shard(202, 0, 2_500);
    let over_quota = http_send(
        api_addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &tb_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        &format!(
            r#"{{"request_id":"{over_quota_rid}","tier":"on-demand","cpu_millis":500,"memory_mib":8192}}"#
        ),
    );
    assert_eq!(
        over_quota.status, 403,
        "Tenant B exceeding memory quota must receive 403: {}",
        over_quota.body
    );

    // Live zero-downtime swap Wasmtime plugin from pack.wasm to spread.wasm while
    // concurrent placement requests flow through the scheduler!
    let sched = Arc::new(sched);
    struct FlowThreadGuard {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl FlowThreadGuard {
        fn join_checked(mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                h.join().expect("join placement flow thread");
            }
        }
    }

    impl Drop for FlowThreadGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    let flow_stop = Arc::new(AtomicBool::new(false));
    let flow_count = Arc::new(AtomicU64::new(0));
    let sched_bg = Arc::clone(&sched);
    let stop_bg = Arc::clone(&flow_stop);
    let count_bg = Arc::clone(&flow_count);
    let flow_guard = FlowThreadGuard {
        stop: Arc::clone(&flow_stop),
        handle: Some(thread::spawn(move || {
            let mut seq = 100u64;
            while !stop_bg.load(Ordering::Acquire) {
                let batch =
                    sched_bg.place_batch(&[make_placement_req(seq, JobTier::OnDemand, 500, 512)]);
                assert!(
                    batch.decisions[0].worker_id.is_some(),
                    "zero-downtime plugin swap must never drop a valid placement"
                );
                seq += 1;
                count_bg.fetch_add(1, Ordering::Relaxed);
            }
        })),
    };

    wait_until(
        Duration::from_secs(5),
        "concurrent placement flow active before live Wasm swap",
        || flow_count.load(Ordering::Relaxed) >= 5,
    );
    sched
        .swap_builtin_spread()
        .expect("live swap to spread.wasm");
    let count_at_swap = flow_count.load(Ordering::Relaxed);
    wait_until(
        Duration::from_secs(5),
        "concurrent placement flow continues cleanly after live Wasm swap",
        || flow_count.load(Ordering::Relaxed) >= count_at_swap + 5,
    );
    flow_guard.join_checked();

    let (swapped_name, _) = sched
        .active_plugin_info()
        .expect("active plugin after swap");
    assert!(
        swapped_name.contains("spread"),
        "expected spread plugin, got {swapped_name}"
    );
    let p3 = sched.place_batch(&[make_placement_req(3, JobTier::OnDemand, 1000, 1024)]);
    let w_spread = p3.decisions[0].worker_id.expect("spread placement");
    assert_ne!(
        w_spread, w_pack_first,
        "after live swap to spread.wasm, scheduler must choose the emptier on-demand worker"
    );

    // 7. Kill Shard 0's Raft leader mid-flight!
    let old_s0_leader = shard0.wait_for_leader(Duration::from_secs(5), None);
    let old_s0_leader_id = old_s0_leader.node_id();
    shard0.kill_node(old_s0_leader_id);

    // Immediately keep submitting creates (including retries with pre-kill AND new request_ids)
    // across Shard 0 & Shard 1 without waiting! API must auto-redirect & retry with 0 lost creates
    // and 0 duplicate JobIds!
    let retry_rids: Vec<(String, String)> = expected_ta_jobs
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (rid_hex, orig_jid) in &retry_rids {
        let resp = http_send(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &ta_auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            &format!(
                r#"{{"request_id":"{rid_hex}","tier":"on-demand","cpu_millis":500,"memory_mib":256}}"#
            ),
        );
        assert_eq!(
            resp.status, 200,
            "idempotent retry during failover must return 200: {}",
            resp.body
        );
        let jid = extract_json_str(&resp.body, "job_id").expect("retry job_id");
        assert_eq!(
            &jid, orig_jid,
            "idempotent retry MUST return exact original JobId (zero duplicates)"
        );
    }

    // Submit 8 brand-new creates (6 targeting Shard 0 + 2 targeting Shard 1) + immediate retry of each!
    for idx in 0..8u64 {
        let target_shard: ShardId = if idx < 6 { 0 } else { 1 };
        let (rid_hex, _) = find_request_id_for_shard(101, target_shard, 5_000 + idx * 100);
        let body = format!(
            r#"{{"request_id":"{rid_hex}","tier":"on-demand","cpu_millis":500,"memory_mib":256}}"#
        );
        let r1 = http_send(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &ta_auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            &body,
        );
        assert_eq!(
            r1.status, 201,
            "post-failover create {idx} (shard {target_shard}) must succeed: {}",
            r1.body
        );
        let jid1 = extract_json_str(&r1.body, "job_id").expect("post-failover job_id");
        assert!(
            jid1.parse::<JobId>()
                .is_ok_and(|id| id.shard == target_shard)
        );

        // Immediate retry with identical request_id -> must deduplicate to exact same JobId!
        let r2 = http_send(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &ta_auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            &body,
        );
        assert_eq!(
            r2.status, 200,
            "post-failover dedup retry {idx}: {}",
            r2.body
        );
        let jid2 = extract_json_str(&r2.body, "job_id").expect("dedup job_id");
        assert_eq!(jid1, jid2, "duplicate JobId detected on retry");
        expected_ta_jobs.insert(rid_hex, jid1);
    }

    // Verify a brand-new Shard 0 leader took over cleanly.
    let new_s0_leader = shard0.wait_for_leader(Duration::from_secs(5), Some(old_s0_leader_id));
    assert_ne!(new_s0_leader.node_id(), old_s0_leader_id);

    // Verify 0 lost creates & 0 duplicate JobIds across all Tenant A and Tenant B jobs.
    let unique_ta_jids: HashSet<&String> = expected_ta_jobs.values().collect();
    assert_eq!(
        unique_ta_jids.len(),
        12,
        "all 12 Tenant A JobIds must be unique"
    );

    let ta_list = http_send(
        api_addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", &ta_auth), ("Accept", "application/json")],
        "",
    );
    assert_eq!(ta_list.status, 200, "TA list: {}", ta_list.body);
    for jid in expected_ta_jobs.values() {
        assert!(
            ta_list.body.contains(&format!(r#""job_id":"{jid}""#)),
            "Tenant A job {jid} missing after failover: {}",
            ta_list.body
        );
    }
    for tb_jid in expected_tb_jobs.values() {
        assert!(
            !ta_list.body.contains(&format!(r#""job_id":"{tb_jid}""#)),
            "cross-tenant leak: Tenant B job {tb_jid} visible to Tenant A"
        );
        // Direct cross-tenant GET must return 404.
        let cross = http_send(
            api_addr,
            "GET",
            &format!("/v1/sandboxes/{tb_jid}"),
            &[("Authorization", &ta_auth), ("Accept", "application/json")],
            "",
        );
        assert_eq!(
            cross.status, 404,
            "Tenant A must get 404 for Tenant B sandbox {tb_jid}"
        );
    }

    let tb_list = http_send(
        api_addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", &tb_auth), ("Accept", "application/json")],
        "",
    );
    assert_eq!(tb_list.status, 200, "TB list: {}", tb_list.body);
    for tb_jid in expected_tb_jobs.values() {
        assert!(tb_list.body.contains(&format!(r#""job_id":"{tb_jid}""#)));
    }
    for ta_jid in expected_ta_jobs.values() {
        assert!(!tb_list.body.contains(&format!(r#""job_id":"{ta_jid}""#)));
    }

    api_proc.assert_still_running();
    Arc::try_unwrap(sched)
        .unwrap_or_else(|_| panic!("scheduler Arc still held"))
        .shutdown();
}

// ============================================================================
// Test 2: Spot reclaim -> C5 DrainOrchestrator -> C0 cordon -> C3 blocks -> fast cloud termination
// ============================================================================

#[derive(Default)]
struct E2eJobDrainExecutor {
    cordoned_workers: Vec<(WorkerId, LeaseTerm, u64)>,
    resumed_jobs: Vec<(JobId, WorkerId)>,
}

impl DrainBackend for E2eJobDrainExecutor {
    fn cordon_and_flush(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_unix_ms: u64,
    ) -> Result<CordonAck, AutoscalerError> {
        self.cordoned_workers
            .push((worker_id, lease_term, drain_until_unix_ms));
        Ok(CordonAck {
            accepted: true,
            flushed_exits: 1,
        })
    }

    fn apply_rebalance_cordon(
        &mut self,
        _worker_id: WorkerId,
        _new_pass_interval_ms: u64,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn notify_maintenance(
        &mut self,
        _worker_id: WorkerId,
        _job_id: JobId,
        _notice: &MaintenanceNotice,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn stop_and_upload_snapshot(
        &mut self,
        _source_worker: WorkerId,
        job: &HostedJob,
        _cutoff_unix_ms: u64,
        _now_unix_ms: u64,
    ) -> Result<SnapshotUploadOutcome, AutoscalerError> {
        Ok(SnapshotUploadOutcome::Committed {
            manifest: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x77; 32],
            ),
            duration_ms: 50,
            bytes_uploaded: job.dirty_bytes,
        })
    }

    fn commit_and_resume(
        &mut self,
        job: &HostedJob,
        target_worker: WorkerId,
        _new_epoch: PlacementEpoch,
        _manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.resumed_jobs.push((job.job_id, target_worker));
        Ok(())
    }

    fn record_stopped_with_snapshot(
        &mut self,
        _job: &HostedJob,
        _manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn terminate_job(
        &mut self,
        _source_worker: WorkerId,
        _job: &HostedJob,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }
}

#[test]
fn e2e_spot_reclaim_c5_drain_c0_cordon_c3_blocks_and_fast_termination() {
    // Long 60s lease TTL so fast cloud-confirmed termination is unmistakably faster than TTL!
    let c0_cfg = MembershipConfig {
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        ..MembershipConfig::default()
    };
    let c0 = MembershipClusterGuard::start_3node("t2-c0", c0_cfg);

    // Join 1 reclaimable spot worker + 1 non-reclaimable on-demand worker into C0.
    let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-prod");
    let spot_join = c0.join_worker(
        make_join_request("spot-worker-1", 46_001, true, 8_000, 16_384),
        loc.clone(),
    );
    let od_join = c0.join_worker(
        make_join_request("od-worker-1", 46_002, false, 8_000, 16_384),
        loc,
    );
    let spot_wid = spot_join.record.worker_id;
    let spot_lt = spot_join.record.lease_term;
    let od_wid = od_join.record.worker_id;

    // Wire C3/C4 SchedulerServer via live TCP MembershipWorkerBridge.
    let mut sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    sched
        .attach_membership_bridge(MembershipBridgeConfig::tcp(c0.all_rpc_addrs()))
        .expect("attach bridge");

    wait_until(
        Duration::from_secs(5),
        "C3/C4 WorkerTable observes both spot and on-demand workers",
        || sched.worker_table_len() == 2,
    );

    // Verify both workers eligible: spot job prefers spot worker; on-demand job ONLY on on-demand worker!
    let spot_place = sched.place_batch(&[make_placement_req(1, JobTier::Spot, 1000, 1024)]);
    assert_eq!(
        spot_place.decisions[0].worker_id,
        Some(spot_wid),
        "Spot job should prefer reclaimable spot worker before cordon"
    );
    let od_place = sched.place_batch(&[make_placement_req(2, JobTier::OnDemand, 1000, 1024)]);
    assert_eq!(
        od_place.decisions[0].worker_id,
        Some(od_wid),
        "OnDemand job MUST only place on non-reclaimable worker"
    );

    // Trigger spot reclaim notice through C5 DrainOrchestrator backed by real MembershipAutoscalerClient!
    let mb_client =
        MembershipAutoscalerClient::new(c0.all_rpc_addrs()).expect("create autoscaler client");
    let live_workers = mb_client.list_workers().expect("list live C0 workers");
    assert_eq!(live_workers.len(), 2);

    let targets: Vec<WorkerDrainTarget> = live_workers
        .iter()
        .map(|rec| {
            worker_record_to_drain_target(
                rec,
                DEFAULT_JOIN_SHAPE_CLASS,
                rec.probe.total_cpu_millis,
                rec.probe.total_memory_mib,
                0,
            )
        })
        .collect();

    let now_ms = now_unix_ms();
    let spot_source = SourceWorkerState {
        worker_id: spot_wid,
        instance_id: Some(CloudInstanceId::new("i-spot-e2e-01")),
        lease_term: spot_lt,
        shape_class: DEFAULT_JOIN_SHAPE_CLASS,
        locality: AutoscalerLocality::new("us-east-1", "us-east-1a", "vpc-prod"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * 1024 * 1024,
        pass_interval_ms: 10_000,
        pending_exits: 1,
        jobs: vec![HostedJob {
            job_id: JobId::new(0, 500),
            tenant_id: 10,
            shape_class: DEFAULT_JOIN_SHAPE_CLASS,
            hardware: None,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            epoch: PlacementEpoch(1),
            cpu_millis: 1000,
            memory_mib: 1024,
            dirty_bytes: 4 * 1024 * 1024,
            checkpointable: true,
            warden_build_digest: [0x42; 32],
            last_committed_pass: Some(CommittedPass {
                manifest: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    [0x10; 32],
                ),
                committed_at_unix_ms: now_ms.saturating_sub(2_000),
            }),
            pass_interval_ms: 10_000,
            region_pinned: false,
        }],
    };

    let mut drain_orchestrator = DrainOrchestrator::new(DrainConfig::default());
    let mut drain_backend =
        MembershipDrainBackend::new(mb_client.clone(), E2eJobDrainExecutor::default());

    let report = drain_orchestrator
        .drain_with_notice(
            &spot_source,
            &targets,
            DrainTrigger::SpotReclaimNotice {
                deadline_unix_ms: now_ms + 120_000,
                source: NoticeSource::ImdsV2,
            },
            now_ms,
            &mut drain_backend,
        )
        .expect("drain_with_notice succeeds");
    assert!(report.cordoned);
    assert!(report.is_complete());
    assert!(report.zero_rollback_and_loss());
    assert_eq!(report.continued_without_rollback, 1);
    assert_eq!(
        drain_backend.inner().resumed_jobs,
        vec![(JobId::new(0, 500), od_wid)],
        "drained spot job must migrate onto non-reclaimable on-demand worker"
    );

    // Wait for C3/C4 MembershipWorkerBridge to observe WorkerDraining from C0!
    wait_until(
        Duration::from_secs(5),
        "C3/C4 observes WorkerDraining for spot worker",
        || {
            sched
                .worker_table_row(spot_wid)
                .is_some_and(|row| row.is_draining())
        },
    );

    // Assert C3/C4 IMMEDIATELY refuses new placements on spot_wid (routing both Spot & OnDemand to od_wid!).
    let post_cordon_spot = sched.place_batch(&[make_placement_req(10, JobTier::Spot, 1000, 1024)]);
    assert_eq!(
        post_cordon_spot.decisions[0].worker_id,
        Some(od_wid),
        "cordoned spot worker MUST NOT receive new Spot placements"
    );
    let post_cordon_od =
        sched.place_batch(&[make_placement_req(11, JobTier::OnDemand, 1000, 1024)]);
    assert_eq!(post_cordon_od.decisions[0].worker_id, Some(od_wid));

    // Confirm cloud termination through cloud driver + C5 MembershipAutoscalerClient -> C0!
    let driver = StaticDriver::default();
    let _check = driver
        .confirm_terminated(&CloudInstanceId::new("i-spot-e2e-01"))
        .expect("static driver check");

    let term_started = Instant::now();
    drain_backend
        .confirm_worker_terminated(spot_wid, spot_lt)
        .expect("C5 confirms termination on C0");

    // Wait for C3/C4 MembershipWorkerBridge to observe WorkerDeparted and evict spot_wid immediately!
    wait_until(
        Duration::from_secs(15),
        "C3/C4 evicts terminated spot worker well before 60s lease TTL",
        || sched.worker_table_row(spot_wid).is_none() && sched.worker_table_len() == 1,
    );
    let eviction_elapsed = term_started.elapsed();
    assert!(
        eviction_elapsed < Duration::from_secs(15),
        "fast termination eviction took {eviction_elapsed:?}, expected well below 60s TTL"
    );
    assert!(sched.worker_table_row(od_wid).is_some());
    assert_eq!(mb_client.list_workers().expect("C0 list").len(), 1);

    sched.shutdown();
}

// ============================================================================
// Test 3: C0 short lease expiry evicts worker and clears pending reservations in C3
// ============================================================================

#[test]
fn e2e_c0_lease_expiry_evicts_worker_and_clears_reservations_in_c3() {
    let c0_cfg = MembershipConfig {
        lease_duration_ms: 1_000,
        fence_margin_ms: 100,
        sweep_interval: Duration::from_millis(25),
        ..MembershipConfig::default()
    };
    let c0 = MembershipClusterGuard::start_3node("t3-c0", c0_cfg);

    let mut sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    sched
        .attach_membership_bridge(MembershipBridgeConfig::tcp(c0.all_rpc_addrs()))
        .expect("attach bridge");

    // Wait for bridge initial sync before joining the short-leased worker so the worker
    // is observed with plenty of lease remaining.
    wait_until(Duration::from_secs(5), "bridge connected", || {
        sched
            .membership_bridge_stats()
            .is_some_and(|s| s.connected && s.snapshots_synced >= 1)
    });

    let join = c0.join_worker(
        make_join_request("ephemeral-w1", 47_001, false, 4_000, 8_192),
        MembershipLocality::new("us-west-2", "us-west-2a", "vpc-exp"),
    );
    let wid = join.record.worker_id;

    wait_until(
        Duration::from_secs(5),
        "C3/C4 observes ephemeral worker join",
        || sched.worker_table_row(wid).is_some(),
    );

    // Record an active pending reservation on the worker and confirm it is tracked.
    let seq = sched.record_reservation(wid, JobId::new(0, 77), 1_000, 1_024);
    assert!(seq >= 1);
    assert_eq!(sched.total_reservations(), 1);
    assert_eq!(sched.reservation_totals(wid).active_jobs, 1);

    // Do NOT renew the lease -> C0 monotonic lease sweep expires the worker and pushes WorkerDeparted!
    wait_until(
        Duration::from_secs(5),
        "C0 lease expiry evicts worker and clears reservations in C3",
        || sched.worker_table_row(wid).is_none() && sched.total_reservations() == 0,
    );

    assert_eq!(sched.worker_table_len(), 0);
    assert_eq!(sched.reservation_totals(wid).active_jobs, 0);
    assert_eq!(sched.reservation_totals(wid).cpu_millis, 0);
    assert_eq!(sched.reservation_totals(wid).memory_mib, 0);

    // New placement MUST be refused cleanly now that the worker is evicted.
    let res = sched.place_batch(&[make_placement_req(1, JobTier::OnDemand, 500, 512)]);
    assert_eq!(
        res.decisions[0].worker_id, None,
        "evicted worker must never receive placements"
    );
    let stats = sched.membership_bridge_stats().expect("bridge stats");
    assert!(stats.workers_departed >= 1);

    sched.shutdown();
}

// ============================================================================
// Test 4: MembershipWorkerBridge automatically reconnects & resyncs after C0 leader kill
// ============================================================================

#[test]
fn e2e_membership_bridge_reconnects_and_resyncs_after_c0_leader_kill() {
    let c0 = MembershipClusterGuard::start_3node("t4-c0", MembershipConfig::default());

    let mut sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let bridge_cfg = MembershipBridgeConfig::tcp(c0.all_rpc_addrs())
        .with_reconnect_backoff(Duration::from_millis(15), Duration::from_millis(100))
        .with_leader_probe_interval(Duration::from_millis(100));
    sched
        .attach_membership_bridge(bridge_cfg)
        .expect("attach bridge");

    wait_until(
        Duration::from_secs(5),
        "bridge connected to initial C0 leader",
        || {
            sched
                .membership_bridge_stats()
                .is_some_and(|s| s.connected && s.snapshots_synced >= 1)
        },
    );

    // Join Worker 1 on the initial C0 leader.
    let initial_leader = c0.wait_for_leader(Duration::from_secs(5), None);
    let initial_leader_id = initial_leader.node_id();
    let w1_join = c0.join_worker(
        make_join_request("failover-w1", 48_001, false, 4_000, 8_192),
        MembershipLocality::new("eu-west-1", "eu-west-1a", "vpc-eu"),
    );
    let w1_id = w1_join.record.worker_id;
    let w1_lt = w1_join.record.lease_term;

    wait_until(
        Duration::from_secs(5),
        "Worker 1 arrives in WorkerTable before C0 leader kill",
        || {
            sched
                .worker_table_row(w1_id)
                .is_some_and(|row| !row.is_draining())
        },
    );

    // Kill the C0 leader node (hard-kill Raft + shut down its MembershipServer).
    c0.kill_node(initial_leader_id);

    // Wait for a new C0 leader election among the remaining 2 voters.
    let new_leader = c0.wait_for_leader(Duration::from_secs(5), Some(initial_leader_id));
    assert_ne!(new_leader.node_id(), initial_leader_id);

    // On the new C0 leader: join Worker 2 and cordon Worker 1!
    let w2_join = c0.join_worker(
        make_join_request("failover-w2", 48_002, false, 4_000, 8_192),
        MembershipLocality::new("eu-west-1", "eu-west-1b", "vpc-eu"),
    );
    let w2_id = w2_join.record.worker_id;

    let mb_client = MembershipAutoscalerClient::new(c0.all_rpc_addrs()).expect("autoscaler client");
    mb_client
        .cordon_worker(w1_id, w1_lt, 60_000)
        .expect("cordon Worker 1 on new C0 leader");

    // Verify MembershipWorkerBridge automatically reconnects, resyncs, and converges
    // WorkerTable to {Worker 1: draining=true, Worker 2: eligible=true}!
    wait_until(
        Duration::from_secs(5),
        "MembershipWorkerBridge reconnects and converges {w1: draining, w2: eligible}",
        || {
            let r1_ok = sched
                .worker_table_row(w1_id)
                .is_some_and(|r| r.is_draining());
            let r2_ok = sched
                .worker_table_row(w2_id)
                .is_some_and(|r| !r.is_draining());
            let stats_ok = sched
                .membership_bridge_stats()
                .is_some_and(|s| s.connected && s.reconnects >= 1 && s.snapshots_synced >= 2);
            r1_ok && r2_ok && stats_ok
        },
    );

    // Verify placements route exclusively to eligible Worker 2 (never cordoned Worker 1).
    let placed = sched.place_batch(&[make_placement_req(1, JobTier::OnDemand, 1000, 1024)]);
    assert_eq!(
        placed.decisions[0].worker_id,
        Some(w2_id),
        "only newly joined eligible Worker 2 should receive placements"
    );

    sched.shutdown();
}

// ============================================================================
// Test 5: Live C0 lease renewals keep healthy worker schedulable past >2x TTL
//         while unrenewed worker expires and is evicted cleanly
// ============================================================================

#[test]
fn e2e_c0_lease_renewal_keeps_healthy_worker_schedulable_past_2x_ttl_while_unrenewed_expires() {
    let c0_cfg = MembershipConfig {
        lease_duration_ms: 400,
        fence_margin_ms: 50,
        sweep_interval: Duration::from_millis(25),
        ..MembershipConfig::default()
    };
    let c0 = MembershipClusterGuard::start_3node("t5-c0", c0_cfg);

    let mut sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    sched
        .attach_membership_bridge(MembershipBridgeConfig::tcp(c0.all_rpc_addrs()))
        .expect("attach bridge");

    wait_until(
        Duration::from_secs(5),
        "bridge connected before joining short-leased workers",
        || {
            sched
                .membership_bridge_stats()
                .is_some_and(|s| s.connected && s.snapshots_synced >= 1)
        },
    );

    let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-renew-e2e");
    let healthy_join = c0.join_worker(
        make_join_request("healthy-renew-w1", 49_101, false, 4_000, 8_192),
        loc.clone(),
    );
    let stale_join = c0.join_worker(
        make_join_request("unrenewed-expire-w2", 49_102, false, 4_000, 8_192),
        loc,
    );
    let healthy_wid = healthy_join.record.worker_id;
    let healthy_lt = healthy_join.record.lease_term;
    let stale_wid = stale_join.record.worker_id;

    wait_until(
        Duration::from_secs(5),
        "C3/C4 observes both short-leased workers",
        || {
            sched.worker_table_row(healthy_wid).is_some()
                && sched.worker_table_row(stale_wid).is_some()
        },
    );

    // Renew `healthy_wid` repeatedly over > 950ms (> 2.3x the 400ms lease TTL) while
    // `stale_wid` never renews. The live bridge MUST observe C0 renewals via periodic
    // snapshot reconciliation so `healthy_wid` stays continuously schedulable throughout!
    let renew_start = Instant::now();
    let mut seq = 1u64;
    while renew_start.elapsed() < Duration::from_millis(950) {
        let leader = c0.wait_for_leader(Duration::from_secs(5), None);
        leader
            .renew_lease(healthy_wid, healthy_lt, false, 0)
            .expect("renew healthy worker lease");

        let placed = sched.place_batch(&[make_placement_req(seq, JobTier::OnDemand, 500, 512)]);
        assert!(
            placed.decisions[0].worker_id.is_some(),
            "healthy renewing worker must remain continuously schedulable at {:?}",
            renew_start.elapsed()
        );
        seq += 1;
        thread::sleep(Duration::from_millis(80));
    }

    // Confirm `stale_wid` expired and was evicted while `healthy_wid` remains schedulable.
    wait_until(
        Duration::from_secs(5),
        "unrenewed worker expires while healthy worker remains schedulable",
        || {
            let leader = c0.wait_for_leader(Duration::from_secs(2), None);
            let _ = leader.renew_lease(healthy_wid, healthy_lt, false, 0);
            sched.worker_table_row(stale_wid).is_none()
                && sched.worker_table_row(healthy_wid).is_some()
        },
    );

    let final_place = sched.place_batch(&[make_placement_req(999, JobTier::OnDemand, 500, 512)]);
    assert_eq!(
        final_place.decisions[0].worker_id,
        Some(healthy_wid),
        "only the renewing worker must remain eligible past >2x TTL"
    );
    let stats = sched.membership_bridge_stats().expect("bridge stats");
    assert!(
        stats.workers_renewed >= 2,
        "bridge must observe live C0 lease renewals: {stats:?}"
    );
    assert!(stats.workers_departed >= 1);

    sched.shutdown();
}
