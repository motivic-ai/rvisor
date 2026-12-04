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

mod budgets_and_framing;
mod hybrid_and_faults;
