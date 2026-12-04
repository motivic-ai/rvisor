#![forbid(unsafe_code)]

//! End-to-end integration tests for [`WorkerRelayDataFile`]'s transparent upstream fallback:
//! local ephemeral `Ring`/`Queue` stay on the zero-hop `rvisor-ring` shared-memory fast path
//! while regional/stateful primitives (`Dict`, `Counter`, `Lock`, `Future`), sessions, and
//! durable `Ring`/`Queue` transparently forward through `WorkerDataDaemon` ->
//! `SocketDataUpstreamRelay` (mTLS 1.3 + Raft leader failover) -> 3-node mTLS 1.3
//! `rvisor-infra-data` Raft cluster, with full `DataScope` multi-tenant isolation and
//! `LeaseGuardian` tracking.

use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinReader, BinWriter, BoundAddress, Consistency, CreateOrOpenReq, CreateOrOpenResp,
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, DataRaftPeerMtlsConfig, DataRaftStateMachine, DataServer,
    DataServerHandle, DataService, DataServiceConfig, FRAME_HEADER_LEN, LockMode, ObjectKind,
    Opcode, RaftDataLog, RawFrameHeader, StatusCode, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_server_config, now_unix_secs,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::init_host;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, Vfs};
use rvisor_kernel_platform::LinuxHost;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::JobId;
use rvisor_warden_data::{
    DATA_FILE_DIR, DATA_FILE_PATH, DataScope, LeaseGuardian, WorkerRelayDataFile,
};
use rvisor_worker_data::{
    DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME, SocketDataUpstreamRelay,
    UpstreamDataRelay, UpstreamEndpoint, WorkerDataConfig, WorkerDataDaemon, WorkerDataError,
    build_data_upstream_client_tls, parse_server_name,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-relay-upstream-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ensure_host() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = init_host(Box::leak(Box::new(LinuxHost::new())));
    });
}

fn new_authority(trust_domain: &str) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        trust_domain,
        now_unix_secs(),
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create TwoLoopAuthority")
}

fn issue_leaf(authority: &TwoLoopAuthority, trust_domain: &str, role: &SvidRole) -> LeafSvid {
    let svid_id = SvidId::from_role(trust_domain, role).expect("SvidId::from_role");
    authority
        .issue_leaf(&svid_id, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .expect("issue_leaf")
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(addr) => *addr,
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

struct RaftNodeSlot {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
}

struct MtlsRaftCluster {
    authority: TwoLoopAuthority,
    nodes: HashMap<NodeId, RaftNodeSlot>,
}

impl MtlsRaftCluster {
    fn relay(&self) -> Arc<SocketDataUpstreamRelay> {
        let initial_leader = self
            .wait_for_leader(Duration::from_secs(10), None)
            .expect("initial leader");

        // Put a follower first to also exercise NotLeader redirect on the first upstream RPC.
        let mut ordered_ids: Vec<NodeId> = self
            .nodes
            .keys()
            .copied()
            .filter(|&id| id != initial_leader)
            .collect();
        ordered_ids.sort_unstable();
        ordered_ids.push(initial_leader);

        let endpoints: Vec<UpstreamEndpoint> = ordered_ids
            .iter()
            .map(|id| UpstreamEndpoint::Tcp(self.nodes[id].client_addr.to_string()))
            .collect();

        let worker_leaf = issue_leaf(
            &self.authority,
            TRUST_DOMAIN,
            &SvidRole::worker(REGION, "worker-hybrid-1"),
        );
        let worker_resolver =
            Arc::new(RotatingSvidStore::new(&worker_leaf).expect("worker resolver"));
        let client_tls = build_data_upstream_client_tls(
            worker_resolver,
            self.authority.trust_bundle_store(),
            TRUST_DOMAIN,
            REGION,
            Some(DEFAULT_DATA_SVID_SHARD),
        )
        .expect("build_data_upstream_client_tls");

        Arc::new(
            SocketDataUpstreamRelay::new_cluster(endpoints)
                .expect("new_cluster")
                .with_failover_timeout(Duration::from_secs(10))
                .with_max_redirect_hops(24)
                .with_tls_config(
                    client_tls,
                    parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap(),
                )
                .expect("with_tls_config"),
        )
    }

    fn start_3node() -> Self {
        let authority = new_authority(TRUST_DOMAIN);
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds = Vec::with_capacity(3);
        let mut raft_addrs = Vec::with_capacity(3);
        let mut server_cfgs = HashMap::new();

        for &id in &ids {
            let role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, format!("node-{id}"));
            let leaf = issue_leaf(&authority, TRUST_DOMAIN, &role);
            let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));

            let raft_mtls = DataRaftPeerMtlsConfig::new(
                TRUST_DOMAIN,
                REGION,
                Arc::clone(&resolver),
                authority.trust_bundle_store(),
            )
            .build()
            .expect("build DataRaftPeerMtlsConfig");

            let rvdt_server_cfg = build_mtls_server_config(
                resolver,
                authority.trust_bundle_store(),
                PeerPolicy::roles_in_region(
                    TRUST_DOMAIN,
                    REGION,
                    [SvidRoleKind::Worker, SvidRoleKind::Log],
                ),
            )
            .expect("build RVDT server mTLS config");

            let bound = BoundRaftNode::bind_ephemeral_with_mtls(raft_mtls.clone())
                .expect("bind_ephemeral_with_mtls");
            raft_addrs.push((id, bound.addr));
            bounds.push((id, bound, raft_mtls));
            server_cfgs.insert(id, rvdt_server_cfg);
        }

        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);
        let mut spawned = Vec::with_capacity(3);
        for (id, bound, raft_mtls) in bounds {
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            rcfg.heartbeat_interval_ms = 50;
            rcfg.election_timeout_min_ms = 150;
            rcfg.election_timeout_max_ms = 300;
            rcfg.check_quorum_timeout_ms = 400;
            rcfg.default_timeout = Duration::from_secs(10);
            rcfg.lease_reads = true;
            rcfg = rcfg.with_peer_mtls(raft_mtls);

            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                    .expect("spawn RaftNode"),
            );
            spawned.push((id, node));
        }

        let mut nodes = HashMap::new();
        let mut peer_client_addrs: HashMap<NodeId, String> = HashMap::new();
        for (id, raft) in spawned {
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
            let svc_cfg = DataServiceConfig {
                region_name: REGION.into(),
                region_id: 1,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("DataService::with_raft_log"),
            );
            let server =
                DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::clone(&server_cfgs[&id]))
                    .expect("DataServer::bind_tcp_tls")
                    .spawn();
            let client_addr = tcp_addr(server.bound_addr());
            peer_client_addrs.insert(id, client_addr.to_string());
            nodes.insert(
                id,
                RaftNodeSlot {
                    raft,
                    raft_log,
                    server: Some(server),
                    client_addr,
                },
            );
        }

        for slot in nodes.values() {
            for (&pid, addr) in &peer_client_addrs {
                slot.raft_log.set_peer_addr(pid, addr.clone());
            }
        }

        let cluster = Self { authority, nodes };
        cluster
            .wait_for_leader(Duration::from_secs(20), None)
            .expect("initial 3-node mTLS Raft leader elected");
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration, exclude: Option<NodeId>) -> Option<NodeId> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .nodes
                .iter()
                .filter(|&(&id, n)| {
                    Some(id) != exclude && !n.raft.is_stopped() && n.raft.is_leader()
                })
                .max_by_key(|(_, n)| n.raft.leader_term())
                .map(|(&id, _)| id);
            if let Some(lid) = best
                && self.nodes[&lid].raft.read_index().is_ok()
            {
                return Some(lid);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn stop_node(&mut self, id: NodeId) {
        if let Some(slot) = self.nodes.get_mut(&id) {
            if let Some(server) = slot.server.take() {
                server.shutdown();
            }
            slot.raft.kill();
        }
    }
}

impl Drop for MtlsRaftCluster {
    fn drop(&mut self) {
        for slot in self.nodes.values_mut() {
            if let Some(server) = slot.server.take() {
                server.shutdown();
            }
            slot.raft.shutdown();
        }
    }
}

struct RelaySandbox {
    _domain: Arc<QuiescenceDomain>,
    thread: RegisteredThread,
    vfs: Arc<Vfs>,
    _root: MemFs,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    file: Arc<WorkerRelayDataFile>,
}

impl RelaySandbox {
    fn new(relay_sock: &Path, job_id: JobId, namespace: Option<&str>) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
        let vfs = Vfs::with_tasks(tasks).expect("vfs");
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        let fds = FdTable::with_default_limit();
        let file = WorkerRelayDataFile::install(
            &vfs,
            &thread,
            ctx,
            DATA_FILE_DIR,
            relay_sock,
            job_id,
            namespace.map(str::to_owned),
        )
        .expect("install WorkerRelayDataFile");
        Self {
            _domain: domain,
            thread,
            vfs,
            _root: root,
            ctx,
            fds,
            file,
        }
    }

    fn new_scoped(relay_sock: &Path, job_id: JobId, scope: DataScope) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
        let vfs = Vfs::with_tasks(tasks).expect("vfs");
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        let fds = FdTable::with_default_limit();
        let file = WorkerRelayDataFile::install_scoped(
            &vfs,
            &thread,
            ctx,
            DATA_FILE_DIR,
            relay_sock,
            job_id,
            scope,
        )
        .expect("install_scoped WorkerRelayDataFile");
        Self {
            _domain: domain,
            thread,
            vfs,
            _root: root,
            ctx,
            fds,
            file,
        }
    }

    fn open(&self) -> u32 {
        self.vfs
            .open(
                &self.thread,
                self.ctx,
                &self.fds,
                DATA_FILE_PATH,
                OpenFlags::RDWR | OpenFlags::NONBLOCK,
                0,
            )
            .expect("open /run/rvisor/data")
    }

    fn close(&self, fd: u32) {
        self.vfs.close(&self.thread, &self.fds, fd).expect("close");
    }

    fn write_all(&self, fd: u32, mut bytes: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !bytes.is_empty() {
            match self.vfs.write(&self.thread, &self.fds, fd, bytes) {
                Ok(n) => bytes = &bytes[n..],
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "write_all timed out");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("write_all failed: {e:?}"),
            }
        }
    }

    fn read_exact(&self, fd: u32, out: &mut [u8]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut off = 0;
        while off < out.len() {
            match self.vfs.read(&self.thread, &self.fds, fd, &mut out[off..]) {
                Ok(0) => panic!("unexpected EOF after {off}/{} bytes", out.len()),
                Ok(n) => off += n,
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "read_exact timed out");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("read_exact failed: {e:?}"),
            }
        }
    }

    fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
        let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
        self.read_exact(fd, &mut hdr_bytes);
        let hdr = RawFrameHeader::decode(&hdr_bytes);
        let mut body = vec![0u8; hdr.payload_len as usize];
        if !body.is_empty() {
            self.read_exact(fd, &mut body);
        }
        (hdr, body)
    }

    fn call(
        &self,
        fd: u32,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
    ) -> (StatusCode, Vec<u8>) {
        let hdr = RawFrameHeader {
            magic: DATA_FRAME_MAGIC,
            version: DATA_PROTO_VERSION,
            flags,
            opcode: opcode as u16,
            status: 0,
            stream_id,
            payload_len: payload.len() as u32,
        };
        let mut wire = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        wire.extend_from_slice(&hdr.encode());
        wire.extend_from_slice(payload);
        self.write_all(fd, &wire);
        let (rhdr, body) = self.read_frame(fd);
        let validated = rhdr.validate(true).expect("valid RVDT reply header");
        assert_eq!(validated.stream_id, stream_id);
        (validated.status, body)
    }
}

impl Drop for RelaySandbox {
    fn drop(&mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
    }
}

fn encode_create(req: &CreateOrOpenReq) -> Vec<u8> {
    let mut w = BinWriter::new();
    req.encode(&mut w);
    w.into_vec()
}

fn decode_create(body: &[u8]) -> CreateOrOpenResp {
    let mut r = BinReader::new(body);
    let resp = CreateOrOpenResp::decode(&mut r).expect("decode CreateOrOpenResp");
    assert_eq!(r.remaining(), 0);
    resp
}

fn encode_ring_append(object_id: u64, items: &[&[u8]]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(items.len() as u32);
    for item in items {
        w.write_bytes(item);
    }
    w.into_vec()
}

fn encode_ring_fetch(object_id: u64, reader_id: &str, from_seq: u64, max_items: u32) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(reader_id);
    w.write_u64(from_seq);
    w.write_u32(max_items);
    w.write_u32(0);
    w.write_u32(0);
    w.into_vec()
}

fn encode_queue_put(object_id: u64, items: &[&[u8]]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u64(0); // max_wait_ms
    w.write_u32(items.len() as u32);
    for item in items {
        w.write_bytes(item);
    }
    w.into_vec()
}

fn encode_dict_put(object_id: u64, entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(entries.len() as u32);
    for (k, v) in entries {
        w.write_bytes(k);
        w.write_bytes(v);
    }
    w.into_vec()
}

fn encode_dict_get(object_id: u64, keys: &[&[u8]]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(keys.len() as u32);
    for k in keys {
        w.write_bytes(k);
    }
    w.into_vec()
}

fn decode_dict_get_single(body: &[u8]) -> Option<Vec<u8>> {
    let mut r = BinReader::new(body);
    let count = r.read_u32().expect("count");
    assert_eq!(count, 1);
    let present = r.read_u8().expect("present");
    if present == 0 {
        assert_eq!(r.remaining(), 0);
        return None;
    }
    let _ver = r.read_u64().expect("version");
    let val = r.read_bytes_vec().expect("val");
    assert_eq!(r.remaining(), 0);
    Some(val)
}

fn encode_dict_cas(
    object_id: u64,
    key: &[u8],
    expected_tag: u8,
    expected_val: Option<&[u8]>,
    new_val: Option<&[u8]>,
) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_bytes(key);
    w.write_u8(expected_tag);
    if let Some(v) = expected_val {
        w.write_bytes(v);
    }
    match new_val {
        Some(v) => {
            w.write_u8(1);
            w.write_bytes(v);
        }
        None => w.write_u8(0),
    }
    w.into_vec()
}

fn encode_counter_add(object_id: u64, delta: i64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_i64(delta);
    w.into_vec()
}

fn encode_counter_get(object_id: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.into_vec()
}

fn encode_lock_acquire(
    object_id: u64,
    holder_id: &str,
    mode: LockMode,
    ttl_ms: u64,
    wait_ms: u32,
) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder_id);
    w.write_u8(mode as u8);
    w.write_u64(ttl_ms);
    w.write_u32(wait_ms);
    w.into_vec()
}

fn encode_lock_renew(object_id: u64, holder_id: &str, token: u64, ttl_ms: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder_id);
    w.write_u64(token);
    w.write_u64(ttl_ms);
    w.into_vec()
}

fn encode_lock_release(object_id: u64, holder_id: &str, token: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder_id);
    w.write_u64(token);
    w.into_vec()
}

fn encode_future_resolve(
    object_id: u64,
    write_token: u128,
    is_error: bool,
    error_code: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u128(write_token);
    w.write_u8(u8::from(is_error));
    w.write_u32(error_code);
    w.write_bytes(payload);
    w.into_vec()
}

fn encode_future_await(object_id: u64, read_token: u128, wait_ms: u32) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u128(read_token);
    w.write_u32(wait_ms);
    w.into_vec()
}

#[test]
fn worker_relay_hybrid_local_shm_and_upstream_mtls_raft() {
    let dir = TempDir::new("hybrid-mtls-raft");
    let mut cluster = MtlsRaftCluster::start_3node();
    let relay = cluster.relay();

    let relay_sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("WorkerDataDaemon::new")
        .with_upstream_relay(relay as Arc<dyn UpstreamDataRelay>);
    let daemon_handle = daemon.start_unix(&relay_sock).expect("start_unix");

    let guardian_a = Arc::new(LeaseGuardian::new());
    let scope_a = DataScope::new("tenant-a").with_guardian(Arc::clone(&guardian_a));
    let sbx_a = RelaySandbox::new_scoped(&relay_sock, JobId::new(0, 101), scope_a);
    let sbx_b = RelaySandbox::new(&relay_sock, JobId::new(0, 102), Some("tenant-b"));

    let fd_a = sbx_a.open();
    let fd_b = sbx_b.open();

    // -----------------------------------------------------------------------
    // 1. Local ephemeral Ring & Queue execute on zero-hop WorkerDataDaemon shm
    // -----------------------------------------------------------------------
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "tenant-a",
            "local-ring",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let local_ring = decode_create(&body);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        2,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "tenant-a",
            "local-queue",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let local_queue = decode_create(&body);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::RingAppend,
        0,
        3,
        &encode_ring_append(local_ring.object_id, &[b"shm-msg-0", b"shm-msg-1"]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::QueuePut,
        0,
        4,
        &encode_queue_put(local_queue.object_id, &[b"shm-job-0"]),
    );
    assert_eq!(st, StatusCode::Ok);

    let dstats = daemon_handle.stats();
    assert_eq!(
        dstats.local_rings, 1,
        "ephemeral named Ring must stay on local shm fast path"
    );
    assert_eq!(
        dstats.local_queues, 1,
        "ephemeral named Queue must stay on local shm fast path"
    );

    // -----------------------------------------------------------------------
    // 2. Regional Dict (Put/Get/Cas), Counter, Lock (+LeaseGuardian), Future,
    //    Session, and durable Ring all route transparently to mTLS 1.3 Raft!
    // -----------------------------------------------------------------------
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        10,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-a",
            "regional-dict",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let dict_a = decode_create(&body);
    assert_ne!(
        dict_a.object_id, local_ring.object_id,
        "upstream ID must never collide with local shm ID"
    );
    assert_ne!(dict_a.object_id, local_queue.object_id);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::DictPut,
        0,
        11,
        &encode_dict_put(dict_a.object_id, &[(b"alpha", b"v1")]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictGet,
        0,
        12,
        &encode_dict_get(dict_a.object_id, &[b"alpha"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(decode_dict_get_single(&body), Some(b"v1".to_vec()));

    // DictCas: Absent (tag=0) -> "cas-v1", then Equal (tag=1) "cas-v1" -> "cas-v2".
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictCas,
        0,
        13,
        &encode_dict_cas(dict_a.object_id, b"cas-k", 0, None, Some(b"cas-v1")),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(body[0], 1, "DictCas Absent->cas-v1 must swap");

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictCas,
        0,
        14,
        &encode_dict_cas(
            dict_a.object_id,
            b"cas-k",
            1,
            Some(b"cas-v1"),
            Some(b"cas-v2"),
        ),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(body[0], 1, "DictCas cas-v1->cas-v2 must swap");

    // Counter: Add + Get
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        20,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "tenant-a",
            "regional-ctr",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let ctr_a = decode_create(&body);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CounterAdd,
        0,
        21,
        &encode_counter_add(ctr_a.object_id, 17),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(i64::from_le_bytes(body[0..8].try_into().unwrap()), 17);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CounterGet,
        0,
        22,
        &encode_counter_get(ctr_a.object_id),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(i64::from_le_bytes(body[0..8].try_into().unwrap()), 17);

    // Lock: Acquire -> verify LeaseGuardian tracked -> Renew -> Release -> verify cleared
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        30,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "tenant-a",
            "regional-lock",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let lock_a = decode_create(&body);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::LockAcquire,
        0,
        31,
        &encode_lock_acquire(lock_a.object_id, "holder-a", LockMode::Exclusive, 10_000, 0),
    );
    assert_eq!(st, StatusCode::Ok);
    let token = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert!(token > 0);
    assert_eq!(
        guardian_a.held_leases().len(),
        1,
        "LeaseGuardian must track lock acquired over WorkerRelayDataFile upstream path"
    );

    // Waiting LockAcquire that expires while held MUST forward status 7 (LockContended) unchanged
    // through WorkerRelayDataFile -> WorkerDataDaemon -> SocketDataUpstreamRelay -> Raft without
    // retrying or modifying LeaseGuardian's tracked lease for holder-a.
    let (st_wait, wait_body) = sbx_a.call(
        fd_a,
        Opcode::LockAcquire,
        0,
        310,
        &encode_lock_acquire(
            lock_a.object_id,
            "holder-waiter",
            LockMode::Exclusive,
            10_000,
            25,
        ),
    );
    assert_eq!(
        st_wait,
        StatusCode::LockContended,
        "expected LockContended (7) forwarded unchanged on wait expiry"
    );
    let wait_cur_tok = u64::from_le_bytes(wait_body[0..8].try_into().unwrap());
    assert_eq!(wait_cur_tok, token);
    assert_eq!(
        guardian_a.held_leases().len(),
        1,
        "LeaseGuardian must not record or drop leases on wait-expired LockContended"
    );

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::LockRenew,
        0,
        32,
        &encode_lock_renew(lock_a.object_id, "holder-a", token, 15_000),
    );
    assert_eq!(st, StatusCode::Ok);
    let renewed_token = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_eq!(renewed_token, token);
    assert_eq!(guardian_a.held_leases().len(), 1);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::LockRelease,
        0,
        33,
        &encode_lock_release(lock_a.object_id, "holder-a", token),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(
        guardian_a.held_leases().len(),
        0,
        "LeaseGuardian must clear lease after LockRelease"
    );

    // Future: Resolve + Await
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        40,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Future,
            "tenant-a",
            "regional-future",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let fut_a = decode_create(&body);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::FutureResolve,
        0,
        41,
        &encode_future_resolve(
            fut_a.object_id,
            fut_a.write_token,
            false,
            0,
            b"future-ok-value",
        ),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::FutureAwait,
        0,
        42,
        &encode_future_await(fut_a.object_id, fut_a.read_token, 0),
    );
    assert_eq!(st, StatusCode::Ok);
    let mut r = BinReader::new(&body);
    assert_eq!(r.read_u8().unwrap(), 1); // Resolved
    assert_eq!(r.read_u8().unwrap(), 0); // is_error = false
    assert_eq!(r.read_u32().unwrap(), 0); // error_code = 0
    assert_eq!(r.read_bytes_vec().unwrap(), b"future-ok-value");

    // SessionOpen + SessionHeartbeat + SessionClose
    let mut sess_w = BinWriter::new();
    sess_w.write_u64(10_000);
    sess_w.write_str("tenant-a-sess");
    let (st, body) = sbx_a.call(fd_a, Opcode::OpenSession, 0, 50, sess_w.as_slice());
    assert_eq!(st, StatusCode::Ok);
    let session_id = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert!(session_id > 0);

    let mut hb_w = BinWriter::new();
    hb_w.write_u64(session_id);
    hb_w.write_u64(10_000);
    let (st, _) = sbx_a.call(fd_a, Opcode::HeartbeatSession, 0, 51, hb_w.as_slice());
    assert_eq!(st, StatusCode::Ok);

    let mut close_w = BinWriter::new();
    close_w.write_u64(session_id);
    let (st, _) = sbx_a.call(fd_a, Opcode::CloseSession, 0, 52, close_w.as_slice());
    assert_eq!(st, StatusCode::Ok);

    // Durable Ring (durable_default=true) MUST route to upstream Raft, NOT local shm!
    let mut dur_ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "tenant-a", "durable-ring");
    dur_ring_req.durable_default = true;
    dur_ring_req.consistency = Consistency::Regional;
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        60,
        &encode_create(&dur_ring_req),
    );
    assert_eq!(st, StatusCode::Ok);
    let dur_ring = decode_create(&body);
    assert_eq!(
        daemon_handle.stats().local_rings,
        1,
        "durable_default=true Ring must route upstream, not create a local shm ring"
    );

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::RingAppend,
        0,
        61,
        &encode_ring_append(dur_ring.object_id, &[b"dur-0", b"dur-1"]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::RingFetch,
        0,
        62,
        &encode_ring_fetch(dur_ring.object_id, "r-dur", 0, 8),
    );
    assert_eq!(st, StatusCode::Ok);
    let mut r = BinReader::new(&body);
    let _next_seq = r.read_u64().unwrap();
    let _tail_seq = r.read_u64().unwrap();
    let count = r.read_u32().unwrap();
    assert_eq!(count, 2);

    // -----------------------------------------------------------------------
    // 3. Multi-tenant DataScope isolation & admin opcode rejection
    // -----------------------------------------------------------------------
    // tenant-b creates its own Dict
    let (st, body) = sbx_b.call(
        fd_b,
        Opcode::CreateOrOpenObject,
        0,
        70,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-b",
            "secret-dict",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let dict_b = decode_create(&body);

    // tenant-a cannot open tenant-b's namespace -> Unauthorized
    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        71,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-b",
            "secret-dict",
        )),
    );
    assert_eq!(st, StatusCode::Unauthorized);

    // tenant-a cannot access tenant-b's upstream object_id -> Unauthorized
    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::DictPut,
        0,
        72,
        &encode_dict_put(dict_b.object_id, &[(b"stolen", b"no")]),
    );
    assert_eq!(st, StatusCode::Unauthorized);

    // Disallowed admin opcode BlobRoots (0x000A) -> Unauthorized
    let (st, _) = sbx_a.call(fd_a, Opcode::BlobRoots, 0, 73, &[]);
    assert_eq!(st, StatusCode::Unauthorized);

    // -----------------------------------------------------------------------
    // 4. Raft leader failover: kill leader, verify DictGet/DictPut survive!
    // -----------------------------------------------------------------------
    let leader_before = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader before kill");
    cluster.stop_node(leader_before);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(15), Some(leader_before))
        .expect("new mTLS Raft leader elected after kill");
    assert_ne!(new_leader, leader_before);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictGet,
        0,
        80,
        &encode_dict_get(dict_a.object_id, &[b"cas-k"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(
        decode_dict_get_single(&body),
        Some(b"cas-v2".to_vec()),
        "DictGet must survive mTLS 1.3 Raft leader failover with zero data loss"
    );

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::DictPut,
        0,
        81,
        &encode_dict_put(dict_a.object_id, &[(b"after-failover", b"ok")]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictGet,
        0,
        82,
        &encode_dict_get(dict_a.object_id, &[b"after-failover"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(decode_dict_get_single(&body), Some(b"ok".to_vec()));

    // -----------------------------------------------------------------------
    // 5. M3 clone detachment clears upstream DataScope grants too!
    // -----------------------------------------------------------------------
    assert!(sbx_a.file.scope_grant_counts().0 >= 4);
    let detached = sbx_a.file.detach_for_clone();
    assert_eq!(detached, 1);
    assert_eq!(sbx_a.file.scope_grant_counts(), (0, 0));
    sbx_a.close(fd_a);

    let fd_a_fresh = sbx_a.open();
    let (st, _) = sbx_a.call(
        fd_a_fresh,
        Opcode::DictGet,
        0,
        90,
        &encode_dict_get(dict_a.object_id, &[b"alpha"]),
    );
    assert_eq!(
        st,
        StatusCode::Unauthorized,
        "after detach_for_clone, parent upstream object_id must be unauthorized"
    );

    sbx_a.close(fd_a_fresh);
    sbx_b.close(fd_b);
    daemon_handle.shutdown();
}

#[test]
fn worker_relay_without_upstream_preserves_local_shm_connection() {
    let dir = TempDir::new("no-upstream-graceful");
    let relay_sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let handle = daemon.start_unix(&relay_sock).expect("start_unix");

    let sbx = RelaySandbox::new(&relay_sock, JobId::new(0, 201), Some("local-only"));
    let fd = sbx.open();

    // 1. Local shm Ring works.
    let (st, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "local-only",
            "r1",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let ring = decode_create(&body);

    // 2. Dict (requires upstream) returns InvalidArgument WITHOUT breaking RingPair!
    let (st, _) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        2,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "local-only",
            "d1",
        )),
    );
    assert_eq!(st, StatusCode::InvalidArgument);

    // 3. Subsequent local shm RingAppend on the exact same fd still succeeds!
    let (st, _) = sbx.call(
        fd,
        Opcode::RingAppend,
        0,
        3,
        &encode_ring_append(ring.object_id, &[b"still-alive"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(sbx.file.open_count(), 1);

    sbx.close(fd);
    handle.shutdown();
}

/// A data service for one connection that reads one request and closes without answering.
/// Joins to whether a whole request arrived.
fn spawn_upstream_that_drops_the_answer() -> (SocketAddr, thread::JoinHandle<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
    let addr = listener.local_addr().unwrap();
    let upstream = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("primary accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut hdr = [0u8; FRAME_HEADER_LEN];
        if stream.read_exact(&mut hdr).is_err() {
            return false;
        }
        let len = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]) as usize;
        stream.read_exact(&mut vec![0u8; len]).is_ok()
    });
    (addr, upstream)
}

/// One guest `CounterAdd` through a relay daemon whose upstream is `endpoint`.
fn guest_counter_add_through(dir: &TempDir, tag: &str, endpoint: UpstreamEndpoint) -> StatusCode {
    let relay = SocketDataUpstreamRelay::new_cluster(vec![endpoint]).expect("relay");
    let sock = dir.0.join(format!("{tag}.sock"));
    let handle = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("daemon")
        .with_upstream_relay(Arc::new(relay) as Arc<dyn UpstreamDataRelay>)
        .start_unix(&sock)
        .expect("start_unix");
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 301), None);
    let fd = sbx.open();
    let (status, _) = sbx.call(fd, Opcode::CounterAdd, 0, 1, &encode_counter_add(7, 1));
    sbx.close(fd);
    handle.shutdown();
    status
}

#[test]
fn a_guest_write_whose_answer_is_lost_upstream_is_timeout_and_one_never_sent_is_not() {
    let dir = TempDir::new("answer-lost");

    let (addr, upstream) = spawn_upstream_that_drops_the_answer();
    let status = guest_counter_add_through(&dir, "lost", UpstreamEndpoint::Tcp(addr.to_string()));
    assert!(
        upstream.join().unwrap(),
        "the request reached the data service"
    );
    assert_eq!(status, StatusCode::Timeout);

    let absent = UpstreamEndpoint::Unix(dir.0.join("no-data-service.sock"));
    let status = guest_counter_add_through(&dir, "unsent", absent);
    assert_eq!(status, StatusCode::InternalError);
}

struct DiesHoldingTheRequest;

impl UpstreamDataRelay for DiesHoldingTheRequest {
    fn forward(&self, _: JobId, _: u64, _: &[u8]) -> Result<Vec<u8>, WorkerDataError> {
        panic!("the relay's session dies holding the request (expected by the test)");
    }
}

#[test]
fn a_guest_write_is_timeout_when_the_relay_dies_holding_it() {
    let dir = TempDir::new("relay-dies");
    let sock = dir.0.join("worker-data.sock");
    let handle = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("daemon")
        .with_upstream_relay(Arc::new(DiesHoldingTheRequest))
        .start_unix(&sock)
        .expect("start_unix");
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 302), None);
    let fd = sbx.open();
    let add = encode_counter_add(7, 1);

    let (status, _) = sbx.call(fd, Opcode::CounterAdd, 0, 1, &add);
    assert_eq!(
        status,
        StatusCode::Timeout,
        "the relay had the request when its session died"
    );

    // With the relay gone the next request is handed to nobody.
    handle.shutdown();
    let (status, _) = sbx.call(fd, Opcode::CounterAdd, 0, 2, &add);
    assert_eq!(status, StatusCode::InternalError);
    sbx.close(fd);
}

fn auto_ack_get(id: u64, max_items: u32) -> Vec<u8> {
    auto_ack_get_with_budget(id, max_items, None)
}

fn auto_ack_get_with_budget(id: u64, max_items: u32, max_bytes: Option<u32>) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(id);
    w.write_str("reader");
    w.write_u32(max_items);
    w.write_u32(0);
    w.write_u64(0);
    w.write_u8(1);
    if let Some(budget) = max_bytes {
        w.write_u32(budget);
    }
    w.into_vec()
}

fn decode_queue_get_deliveries(body: &[u8]) -> Vec<(u64, u64, u32, Vec<u8>)> {
    let mut r = rvisor_infra_data::BinReader::new(body);
    let count = r.read_u32().unwrap() as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let delivery_id = r.read_u64().unwrap();
        let seq = r.read_u64().unwrap();
        let attempts = r.read_u32().unwrap();
        let payload = r.read_bytes_vec().unwrap();
        out.push((delivery_id, seq, attempts, payload));
    }
    r.finish().unwrap();
    out
}

#[test]
fn relayed_queue_get_honors_ring_budget_and_preserves_oversized_head() {
    let dir = TempDir::new("oversize-queue");
    let cluster = MtlsRaftCluster::start_3node();
    let relay = cluster.relay();
    let sock = dir.0.join("consumer.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(relay.clone())
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 303), None);
    let fd = sbx.open();
    let mut create = CreateOrOpenReq::named(ObjectKind::Queue, "ns", "queue");
    create.durable_default = true;
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&create),
    );
    assert_eq!(status, StatusCode::Ok);
    let id = decode_create(&body).object_id;

    // A producer on a larger ring puts a 600,000-byte item that exceeds the default 512 KiB ring.
    let producer_sock = dir.0.join("producer.sock");
    let config = WorkerDataConfig {
        ring_config: rvisor_ring::RingPairConfig::symmetric(
            rvisor_ring::RingConfig::new(4 << 20, 1 << 20).unwrap(),
        ),
        ..Default::default()
    };
    let producer = WorkerDataDaemon::new(config)
        .unwrap()
        .with_upstream_relay(relay)
        .start_unix(&producer_sock)
        .unwrap();
    let writer = RelaySandbox::new(&producer_sock, JobId::new(0, 304), None);
    let wfd = writer.open();
    let oversized = vec![7u8; 600_000];
    assert_eq!(
        writer
            .call(
                wfd,
                Opcode::QueuePut,
                0,
                2,
                &encode_queue_put(id, &[oversized.as_slice()])
            )
            .0,
        StatusCode::Ok
    );

    // Small-ring consumer must get InvalidFrame (definite refusal, NOT Timeout) and leave the
    // oversized auto-acked item intact in the queue.
    let get = auto_ack_get(id, 80);
    assert_eq!(
        sbx.call(fd, Opcode::QueueGet, 0, 3, &get).0,
        StatusCode::InvalidFrame
    );

    // Larger-ring consumer recovers the exact oversized item intact with attempts == 1.
    let (status, body) = writer.call(wfd, Opcode::QueueGet, 0, 4, &get);
    assert_eq!(status, StatusCode::Ok);
    let recovered = decode_queue_get_deliveries(&body);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].2, 1, "refused get must not increment attempts");
    assert_eq!(recovered[0].3, oversized);

    // 80 x 8 KiB items: a batch QueueGet(max_items=80) over the 512 KiB ring packs as many
    // items as fit per call (63 then 17, not clamped to 1) with zero loss and exact ordering.
    let payloads: Vec<Vec<u8>> = (0u8..80)
        .map(|i| {
            let mut v = vec![42u8; 8192];
            v[0] = i;
            v
        })
        .collect();
    let first_half: Vec<&[u8]> = payloads[..40].iter().map(|v| v.as_slice()).collect();
    let second_half: Vec<&[u8]> = payloads[40..].iter().map(|v| v.as_slice()).collect();
    for (stream, batch) in [
        (5u64, first_half.as_slice()),
        (6u64, second_half.as_slice()),
    ] {
        assert_eq!(
            sbx.call(
                fd,
                Opcode::QueuePut,
                0,
                stream,
                &encode_queue_put(id, batch)
            )
            .0,
            StatusCode::Ok
        );
    }

    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 7, &get);
    assert_eq!(status, StatusCode::Ok);
    let first = decode_queue_get_deliveries(&body);
    assert_eq!(
        first.len(),
        63,
        "default 512 KiB ring fits 63 x 8 KiB items (4 + 63*8216 = 517612 <= 524240)"
    );

    // Also verify a tighter guest-supplied max_bytes is preserved (not widened to ring budget).
    let tight = auto_ack_get_with_budget(id, 80, Some(20_000));
    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 8, &tight);
    assert_eq!(status, StatusCode::Ok);
    let middle = decode_queue_get_deliveries(&body);
    assert_eq!(middle.len(), 2, "20,000-byte budget fits 2 x 8 KiB items");

    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 9, &get);
    assert_eq!(status, StatusCode::Ok);
    let rest = decode_queue_get_deliveries(&body);
    assert_eq!(rest.len(), 15);

    let drained: Vec<u8> = first
        .into_iter()
        .chain(middle)
        .chain(rest)
        .map(|(_, _, _, p)| p[0])
        .collect();
    let expected: Vec<u8> = (0u8..80).collect();
    assert_eq!(drained, expected);

    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 10, &get);
    assert_eq!(status, StatusCode::Ok);
    assert_eq!(body, 0u32.to_le_bytes());

    writer.close(wfd);
    sbx.close(fd);
    producer.shutdown();
    daemon.shutdown();
}

#[test]
fn oversized_executed_upstream_reply_still_reports_timeout() {
    struct OversizedReplyRelay;
    impl UpstreamDataRelay for OversizedReplyRelay {
        fn forward(
            &self,
            _job_id: JobId,
            _object_id: u64,
            request: &[u8],
        ) -> Result<Vec<u8>, WorkerDataError> {
            let opcode = u16::from_le_bytes([request[8], request[9]]);
            let stream_id = u64::from_le_bytes(request[12..20].try_into().unwrap());
            let body = vec![0x5Au8; 600_000];
            let hdr = rvisor_infra_data::FrameHeader::response(
                Opcode::from_u16(opcode).unwrap(),
                StatusCode::Ok,
                stream_id,
                body.len() as u32,
            );
            let mut reply = Vec::with_capacity(FRAME_HEADER_LEN + body.len());
            reply.extend_from_slice(&hdr.encode());
            reply.extend_from_slice(&body);
            Ok(reply)
        }
    }

    let dir = TempDir::new("oversize-reply-timeout");
    let sock = dir.0.join("daemon.sock");
    let handle = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(Arc::new(OversizedReplyRelay))
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 310), None);
    let fd = sbx.open();
    let (status, _) = sbx.call(fd, Opcode::QueueGet, 0, 1, &auto_ack_get(9, 1));
    assert_eq!(
        status,
        StatusCode::Timeout,
        "defense-in-depth: an already-executed reply larger than the ring is outcome-unknown"
    );
    sbx.close(fd);
    handle.shutdown();
}

#[test]
fn an_unfetchable_ring_entry_is_refused_before_append_and_a_failed_explicit_fetch_preserves_the_cursor()
 {
    let dir = TempDir::new("atomic-fetch");
    let sock = dir.0.join("relay.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_unix(&sock).unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 305), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Ring, "ns", "ring")),
    );
    assert_eq!(status, StatusCode::Ok);
    let id = decode_create(&body).object_id;
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingAppend,
            0,
            2,
            &encode_ring_append(id, &[b"small"])
        )
        .0,
        StatusCode::Ok
    );
    let oversized = vec![7; 524_248];
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingAppend,
            0,
            3,
            &encode_ring_append(id, &[&oversized])
        )
        .0,
        StatusCode::InvalidArgument
    );
    let mut snapshot = daemon.export_state();
    let ring = &mut snapshot.rings[0].state;
    assert_eq!(ring.tail_seq, 1);
    // A ring restored from a worker with a larger frame already holds the entry.
    ring.entries.push(rvisor_worker_data::RingEntry {
        seq: 1,
        payload: oversized,
    });
    ring.tail_seq = 2;
    daemon.import_state(snapshot).unwrap();
    let before = handle.stats().requests_handled;
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingFetch,
            0,
            4,
            &encode_ring_fetch(id, "r", 1, 1)
        )
        .0,
        StatusCode::InvalidArgument
    );
    assert_eq!(handle.stats().requests_handled - before, 1);
    let (status, body) = sbx.call(
        fd,
        Opcode::RingFetch,
        0,
        5,
        &encode_ring_fetch(id, "r", u64::MAX, 1),
    );
    assert_eq!(status, StatusCode::Ok);
    assert_eq!(&body[32..], b"small");
    sbx.close(fd);
    handle.shutdown();
}

/// A live RVDR peer. It holds the session open after the last answer so only
/// the warden can initiate teardown before the test checks its connection count.
fn scripted_daemon(
    socket: &Path,
    mut answer: impl FnMut(rvisor_worker_data::RequestView<'_>, u64, &mut Vec<u8>) + Send + 'static,
) -> (std::sync::mpsc::Sender<()>, thread::JoinHandle<()>) {
    use rvisor_worker_data::proto::*;
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (done, stop) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(err) => panic!("daemon accept: {err}"),
            }
        };
        let mut endpoint =
            rvisor_ring::RingPair::send_to_peer(&stream, default_data_ring_pair_config()).unwrap();
        let mut request = Vec::new();
        let mut response = Vec::new();
        while endpoint
            .recv_blocking(&mut request, Some(Duration::from_secs(10)))
            .is_ok()
        {
            let frame = decode_request_view(&request).unwrap();
            let id = frame.header.req_id;
            if matches!(frame.request, RequestView::Hello { .. }) {
                encode_hello_ack_into(
                    &mut response,
                    WORKER_DATA_PROTO_VERSION,
                    id,
                    WORKER_DATA_PROTO_VERSION,
                    endpoint.tx().max_msg_len(),
                )
                .unwrap();
            } else {
                answer(frame.request, id, &mut response);
            }
            endpoint
                .send_blocking(&response, Some(Duration::from_secs(10)))
                .unwrap();
        }
        let _ = stop.recv();
    });
    (done, server)
}

#[test]
fn local_append_with_a_lost_answer_is_timeout_and_tears_down_a_live_malformed_peer() {
    use rvisor_worker_data::proto::*;
    let dir = TempDir::new("append-ack");
    let sock = dir.0.join("daemon.sock");
    let ring = Arc::new(rvisor_worker_data::LocalRing::new(64).unwrap());
    let writer = Arc::clone(&ring);
    let (done, server) = scripted_daemon(&sock, move |req, id, out| match req {
        RequestView::RingCreateOrOpen { .. } => {
            encode_ring_opened_into(out, WORKER_DATA_PROTO_VERSION, id, 7, 0, 0, 64).unwrap()
        }
        RequestView::RingAppendBatch { items, .. } => {
            writer.append_batch_slices(items);
            out.clear();
            out.extend_from_slice(b"malformed append acknowledgement");
        }
        other => panic!("unexpected call {other:?}"),
    });
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 306), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Ring, "ns", "r")),
    );
    assert_eq!(status, StatusCode::Ok);
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingAppend,
            0,
            2,
            &encode_ring_append(decode_create(&body).object_id, &[b"append"])
        )
        .0,
        StatusCode::Timeout
    );
    assert_eq!(
        sbx.file.open_count(),
        0,
        "immediate teardown before another guest call"
    );
    let saved = ring.export_snapshot();
    assert_eq!(saved.tail_seq, 1);
    assert_eq!(saved.entries[0].payload, b"append");
    sbx.close(fd);
    done.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn a_refused_ack_after_a_successful_claim_is_timeout() {
    use rvisor_worker_data::proto::*;
    let dir = TempDir::new("claim-ack");
    let sock = dir.0.join("daemon.sock");
    let mut acknowledgements = 0;
    let (done, server) = scripted_daemon(&sock, move |req, id, out| match req {
        RequestView::QueueCreateOrOpen { .. } => {
            encode_queue_opened_into(out, WORKER_DATA_PROTO_VERSION, id, 7, 1).unwrap()
        }
        RequestView::QueueGet { .. } => encode_queue_deliveries_into(
            out,
            WORKER_DATA_PROTO_VERSION,
            id,
            &[QueueDelivery {
                seq: 0,
                delivery_id: 41,
                attempts: 1,
                payload: vec![17],
            }],
        )
        .unwrap(),
        RequestView::QueueAck { .. } => {
            acknowledgements += 1;
            if acknowledgements == 1 {
                encode_error_into(
                    out,
                    WORKER_DATA_PROTO_VERSION,
                    id,
                    rvisor_worker_data::StatusCode::NotFound,
                    "refused ack",
                )
                .unwrap();
            } else {
                encode_queue_acked_into(out, WORKER_DATA_PROTO_VERSION, id, 0).unwrap();
            }
        }
        other => panic!("unexpected call {other:?}"),
    });
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 307), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q")),
    );
    assert_eq!(status, StatusCode::Ok);
    for stream in [2, 3] {
        assert_eq!(
            sbx.call(
                fd,
                Opcode::QueueGet,
                0,
                stream,
                &auto_ack_get(decode_create(&body).object_id, 1)
            )
            .0,
            StatusCode::Timeout
        );
    }
    assert_eq!(
        sbx.file.open_count(),
        1,
        "an attributed refusal leaves the ring usable"
    );
    sbx.close(fd);
    done.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn local_queue_get_caps_a_large_ring_claim_at_the_guest_frame_limit() {
    let dir = TempDir::new("guest-queue-cap");
    let sock = dir.0.join("daemon.sock");
    let config = WorkerDataConfig {
        ring_config: rvisor_ring::RingPairConfig::symmetric(
            rvisor_ring::RingConfig::new(64 << 20, 32 << 20).unwrap(),
        ),
        ..Default::default()
    };
    let daemon = WorkerDataDaemon::new(config)
        .unwrap()
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 308), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q")),
    );
    assert_eq!(status, StatusCode::Ok);
    let id = decode_create(&body).object_id;
    let item = vec![3; 8 << 20];
    for stream in [2, 3] {
        assert_eq!(
            sbx.call(
                fd,
                Opcode::QueuePut,
                0,
                stream,
                &encode_queue_put(id, &[&item])
            )
            .0,
            StatusCode::Ok
        );
    }
    for stream in [4, 5] {
        let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, stream, &auto_ack_get(id, 2));
        assert_eq!(status, StatusCode::Ok);
        assert_eq!(&body[..4], &1u32.to_le_bytes());
        assert_eq!(&body[28..], &item);
    }
    sbx.close(fd);
    daemon.shutdown();
}

#[test]
fn warden_checks_the_unary_header_before_using_an_upstream_status() {
    struct BadReply;
    impl UpstreamDataRelay for BadReply {
        fn forward(&self, _: JobId, _: u64, request: &[u8]) -> Result<Vec<u8>, WorkerDataError> {
            let mut header =
                RawFrameHeader::decode(request[..FRAME_HEADER_LEN].try_into().unwrap());
            header.flags = rvisor_infra_data::FLAG_RESPONSE | rvisor_infra_data::FLAG_STREAM_END;
            header.payload_len = 0;
            match header.stream_id {
                1 | 2 => header.flags |= 0x8000,
                3 => header.flags &= !rvisor_infra_data::FLAG_STREAM_END,
                4 => header.status = 22,
                5 => header.stream_id = 7,
                6 => header.payload_len = 524_288,
                _ => unreachable!(),
            }
            let mut frame = header.encode().to_vec();
            frame.resize(FRAME_HEADER_LEN + header.payload_len as usize, 0);
            Ok(frame)
        }
    }

    let dir = TempDir::new("inner-header");
    let sock = dir.0.join("daemon.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(Arc::new(BadReply))
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 309), None);
    let fd = sbx.open();
    for stream in [1, 3, 4, 5] {
        assert_eq!(
            sbx.call(fd, Opcode::CounterAdd, 0, stream, &encode_counter_add(7, 1))
                .0,
            StatusCode::Timeout
        );
    }
    for stream in [2, 6] {
        assert_eq!(
            sbx.call(fd, Opcode::CounterGet, 0, stream, &encode_counter_get(7))
                .0,
            StatusCode::InvalidArgument
        );
    }
    sbx.close(fd);
    daemon.shutdown();
}

#[test]
fn a_live_daemons_malformed_rvdr_frame_immediately_releases_the_session() {
    use rvisor_worker_data::proto::*;
    let dir = TempDir::new("live-bad-frame");
    let sock = dir.0.join("daemon.sock");
    let (done, server) = scripted_daemon(&sock, |req, id, out| {
        assert!(matches!(req, RequestView::Ping));
        encode_pong_into(out, WORKER_DATA_PROTO_VERSION, id).unwrap();
        out.push(0); // The frame is longer than the declared pong body.
    });
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 310), None);
    let fd = sbx.open();
    let (status, _) = sbx.call(fd, Opcode::Ping, 0, 1, &17u64.to_le_bytes());
    assert_eq!(status, StatusCode::Timeout);
    assert_eq!(
        sbx.file.open_count(),
        0,
        "the next guest call has not started"
    );
    assert!(!server.is_finished());
    sbx.close(fd);
    done.send(()).unwrap();
    server.join().unwrap();
}
