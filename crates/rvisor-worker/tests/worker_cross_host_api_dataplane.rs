#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end two-worker + live `rvisor-infra-api` + live `rvisor-infra-log` tests for
//! `#1421` Slice 3: `ResolvingLocationDirectory` (`ApiLocationFetch`) and
//! `ResolvingAliasDirectory` (`ApiAliasFetch`) wired into `rvisor-worker`.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{CWD, FileType, Mode, mknodat};
use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_kernel_net::abi::{AF_INET6, Errno, MsgFlags};
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::{CapturedFrame, NicFrameMeta as NetNicMeta, VecTxSink};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, HostArch,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm, LeaseTerm,
    MAX_MESH_MEMBERSHIPS, MESH_ID_BIT, PlacementEpoch, PlacementRecord, PreemptionOutcome,
    RECORD_VERSION, ShardId, TenantId, WorkerId, pack_shard_id,
};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker::net::{NetConfig, StandbyWorkerNet, WorkerNet};
use rvisor_worker_switch::{
    DNS_TYPE_AAAA, DnsMessage, MeshMemberships, RCODE_NOERROR, RCODE_NXDOMAIN, ShmNicError,
    WardenNicDriver, WardenNicPumpConfig, WardenShmNicHandle, WardenShmNicPump, build_dns_query,
};

const ADMIN_KEY: &str = "rvisor-worker-api-slice3-admin-key";
const REGION_ID: u8 = 3;
const TERM: LeaderTerm = LeaderTerm(1);
const TUNNEL_KEY: [u8; 32] = [0xA7; 32];

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-worker-api-dp-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[inline]
const fn ring_meta_to_net(m: RingNicMeta) -> NetNicMeta {
    NetNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

#[inline]
const fn net_meta_to_ring(m: NetNicMeta) -> RingNicMeta {
    RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

struct NetStackNicDriver {
    stack: Arc<NetStack>,
    epoch: Instant,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
}

impl NetStackNicDriver {
    fn new(stack: Arc<NetStack>) -> Self {
        Self {
            stack,
            epoch: Instant::now(),
            pending_tx: Mutex::new(VecDeque::new()),
        }
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

impl WardenNicDriver for NetStackNicDriver {
    fn process_rx_batch(&self, frames: &[(RingNicMeta, &[u8])]) {
        if frames.is_empty() {
            return;
        }
        let now_us = self.now_us();
        let batch: Vec<(NetNicMeta, &[u8])> = frames
            .iter()
            .map(|&(meta, bytes)| (ring_meta_to_net(meta), bytes))
            .collect();
        let _ = self.stack.process_rx_batch(&batch, now_us);
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingNicMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let now_us = self.now_us();
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, now_us);

        let mut pending = self.pending_tx.lock().unwrap_or_else(|e| e.into_inner());
        pending.extend(sink.frames);

        let mut emitted = 0usize;
        while let Some(frame) = pending.pop_front() {
            let meta = net_meta_to_ring(frame.meta);
            match emit(meta, &frame.bytes) {
                Ok(()) => emitted += 1,
                Err(_) => {
                    pending.push_front(frame);
                    break;
                }
            }
        }
        emitted
    }

    fn poll_timers(&self) {
        let now_us = self.now_us();
        let _ = self.stack.poll_timers(now_us);
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

struct AttachedSandbox {
    ipv6: Ipv6Addr,
    driver: Arc<NetStackNicDriver>,
    pump: WardenShmNicPump,
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    pred()
}

struct LiveApiFixture {
    _tmp: TempDirGuard,
    log: SharedShardLog,
    api: ApiServer,
    key_file: PathBuf,
    next_req: u8,
}

impl LiveApiFixture {
    fn new(label: &str) -> Self {
        let tmp = TempDirGuard::new(label);
        let key_file = tmp.path().join("admin.key");
        fs::write(&key_file, format!("{ADMIN_KEY}\n")).expect("write admin key file");

        let shard: ShardId = pack_shard_id(REGION_ID, 0).expect("pack shard id");
        let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
        let api = ApiServer::start(
            ApiConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                ApiBackend::EmbeddedLog(log.clone()),
            )
            .with_api_key(Some(ADMIN_KEY.to_owned())),
        )
        .expect("start live ApiServer");

        Self {
            _tmp: tmp,
            log,
            api,
            key_file,
            next_req: 1,
        }
    }

    fn dir(&self) -> &Path {
        self._tmp.path()
    }

    fn worker_net_config(&self, default_tenant: TenantId) -> NetConfig {
        NetConfig {
            tenant_id: default_tenant,
            api_addr: Some(self.api.local_addr()),
            api_key_file: Some(self.key_file.clone()),
            ..NetConfig::default()
        }
    }

    fn register_worker(&self, worker_id: WorkerId, tunnel_addr: SocketAddr) {
        self.log.register_worker(WorkerSummary {
            worker_id,
            identity: format!("worker-{worker_id}"),
            listen_addr: String::new(),
            tunnel_addr: tunnel_addr.to_string(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 16_000,
            free_cpu_millis: 16_000,
            total_memory_mib: 32_768,
            free_memory_mib: 32_768,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });
    }

    fn create_and_place(
        &mut self,
        tenant_id: TenantId,
        environment_id: u32,
        mesh_ids: [u64; MAX_MESH_MEMBERSHIPS],
        worker_id: WorkerId,
        epoch: u64,
    ) -> JobId {
        let req = self.next_req;
        self.next_req = self.next_req.checked_add(1).expect("request id overflow");
        let create = JobCreateRequest {
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id,
            request_id: [req; 16],
            manifest_digest: [0; 32],
            spec_digest: [req; 32],
            cpu_millis: 1000,
            memory_mib: 512,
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
            environment_id,
            mesh_ids,
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
        };
        let job_id = self
            .log
            .append_create(Some(TERM), create, 1_700_000_000_000)
            .expect("append_create")
            .job_id;
        let home_net = job_id.private_network_id().expect("private_network_id");
        self.log
            .append_placement(
                TERM,
                PlacementRecord::assigned(
                    job_id,
                    worker_id,
                    Attempt(1),
                    PlacementEpoch(epoch),
                    home_net,
                    0,
                    1_000,
                ),
            )
            .expect("append_placement");
        job_id
    }

    fn bind_and_start_worker(&self, worker_id: WorkerId, default_tenant: TenantId) -> WorkerNet {
        let cfg = self.worker_net_config(default_tenant);
        let bound = WorkerNet::bind(&cfg).expect("WorkerNet::bind");
        self.register_worker(worker_id, bound.tunnel_addr());
        bound
            .start(&cfg, worker_id, u16::from(REGION_ID), TUNNEL_KEY)
            .expect("BoundWorkerNet::start")
    }
}

fn attach_sandbox(
    net: &WorkerNet,
    dir: &Path,
    job_id: JobId,
    tenant_id: TenantId,
    environment_id: u32,
    meshes: &[(u64, &str)],
    epoch: PlacementEpoch,
) -> AttachedSandbox {
    let sock_path = dir.join(format!("warden-{}-{}.nic", job_id.shard, job_id.sequence));
    let listener = UnixListener::bind(&sock_path).expect("bind warden nic socket");
    let me = std::process::id();

    let accept_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept worker nic connection");
        WardenShmNicHandle::attach_from_peer_default(&stream).expect("attach shm nic handle")
    });

    let mut mesh_ids = [0u64; MAX_MESH_MEMBERSHIPS];
    for (slot, &(id, _)) in mesh_ids.iter_mut().zip(meshes.iter()) {
        *slot = id;
    }

    net.attach(
        job_id,
        Some(tenant_id),
        environment_id,
        mesh_ids,
        epoch,
        Instant::now() + Duration::from_secs(60),
        &sock_path,
        me,
        None,
    )
    .expect("WorkerNet::attach");

    if !meshes.is_empty() {
        let named = MeshMemberships::named(meshes).expect("MeshMemberships::named");
        net.switch()
            .set_mesh_memberships(job_id, environment_id, named)
            .expect("set named mesh memberships");
    }

    let handle = accept_thread.join().expect("join warden accept thread");
    let stack = Arc::new(NetStack::new_default(NetJobId::new(
        job_id.shard,
        job_id.sequence,
    )));
    let driver = Arc::new(NetStackNicDriver::new(Arc::clone(&stack)));
    let pump = WardenShmNicPump::spawn(
        handle,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .expect("spawn WardenShmNicPump");

    AttachedSandbox {
        ipv6: net.sandbox_ipv6(job_id),
        driver,
        pump,
    }
}

/// Send a single UDP/53 AAAA DNS query from `sb` to the switch DNS proxy and return the
/// parsed DNS reply. Panics if no reply arrives within 5 seconds.
fn query_dns_aaaa_once(
    sb: &AttachedSandbox,
    dns_ipv6: Ipv6Addr,
    txid: u16,
    qname: &str,
) -> DnsMessage {
    let sock = sb.driver.stack.udp_socket(AF_INET6).expect("udp_socket");
    let query = build_dns_query(txid, qname, DNS_TYPE_AAAA);
    let dns_dst = NetSocketAddr::v6(dns_ipv6.octets(), 53);
    sb.driver
        .stack
        .udp_sendto(sock, &query, Some(dns_dst), sb.driver.now_us())
        .expect("udp_sendto DNS query");
    sb.pump.wake_tx();

    let mut buf = [0u8; 1500];
    let mut reply_len = 0usize;
    let ok = wait_until(Duration::from_secs(5), || {
        match sb.driver.stack.udp_recvfrom(sock, &mut buf, MsgFlags(0)) {
            Ok((n, _, _)) if n > 0 => {
                reply_len = n;
                true
            }
            Ok(_) | Err(Errno::EAGAIN) => {
                sb.pump.wake_tx();
                false
            }
            Err(e) => panic!("unexpected udp_recvfrom error: {e:?}"),
        }
    });
    let _ = sb.driver.stack.udp_close(sock);
    assert!(ok, "timed out waiting for DNS reply to `{qname}`");
    let msg = DnsMessage::parse(&buf[..reply_len]).expect("parse DNS reply");
    assert_eq!(msg.id, txid, "DNS reply txid mismatch for `{qname}`");
    msg
}

fn extract_first_aaaa(msg: &DnsMessage) -> Option<Ipv6Addr> {
    msg.answers.iter().find_map(|rr| {
        if rr.rtype == DNS_TYPE_AAAA && rr.rdata.len() == 16 {
            let octets: [u8; 16] = rr.rdata.as_slice().try_into().ok()?;
            Some(Ipv6Addr::from(octets))
        } else {
            None
        }
    })
}

fn establish_tcp_to(
    client: &AttachedSandbox,
    server: &AttachedSandbox,
    dst_ipv6: Ipv6Addr,
    server_port: u16,
) -> (TcpSocketId, TcpSocketId) {
    let listen_sock = server.driver.stack.tcp_socket(AF_INET6).unwrap();
    let bind_addr = NetSocketAddr::v6(server.ipv6.octets(), server_port);
    server
        .driver
        .stack
        .tcp_bind(listen_sock, bind_addr)
        .unwrap();
    server.driver.stack.tcp_listen(listen_sock, 16).unwrap();

    let client_sock = client.driver.stack.tcp_socket(AF_INET6).unwrap();
    let connect_addr = NetSocketAddr::v6(dst_ipv6.octets(), server_port);
    let _ = client
        .driver
        .stack
        .tcp_connect(client_sock, connect_addr, client.driver.now_us())
        .unwrap();
    client.pump.wake_tx();

    let mut accepted = None;
    let ok = wait_until(Duration::from_secs(5), || {
        if accepted.is_none()
            && let Ok((sock, _)) = server.driver.stack.tcp_accept(listen_sock)
        {
            accepted = Some(sock);
        }
        client.pump.wake_tx();
        server.pump.wake_tx();
        accepted.is_some()
            && client.driver.stack.tcp_state(client_sock) == Some(TcpState::Established)
    });
    assert!(ok, "TCP handshake to {dst_ipv6}:{server_port} timed out");
    (client_sock, accepted.unwrap())
}

fn transfer_stream(
    tx: &AttachedSandbox,
    tx_sock: TcpSocketId,
    rx: &AttachedSandbox,
    rx_sock: TcpSocketId,
    payload: &[u8],
) -> Vec<u8> {
    let mut sent = 0usize;
    let mut received = Vec::with_capacity(payload.len());
    let mut tmp = vec![0u8; 16 * 1024];

    let ok = wait_until(Duration::from_secs(10), || {
        if sent < payload.len() {
            match tx
                .driver
                .stack
                .tcp_send(tx_sock, &payload[sent..], tx.driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    sent += n;
                    tx.pump.wake_tx();
                }
                Ok(_) | Err(Errno::EAGAIN) => {
                    tx.pump.wake_tx();
                }
                Err(e) => panic!("unexpected tcp_send error: {e:?}"),
            }
        }
        loop {
            match rx
                .driver
                .stack
                .tcp_recv(rx_sock, &mut tmp, false, rx.driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    received.extend_from_slice(&tmp[..n]);
                    rx.pump.wake_tx();
                }
                Ok(_) | Err(Errno::EAGAIN) => break,
                Err(e) => panic!("unexpected tcp_recv error: {e:?}"),
            }
        }
        sent == payload.len() && received.len() == payload.len()
    });
    assert!(
        ok,
        "stream transfer timed out: sent={sent}/{}, received={}/{}",
        payload.len(),
        received.len(),
        payload.len()
    );
    received
}

#[test]
fn two_workers_live_api_cold_alias_and_cross_worker_tcp_delivery() {
    let mut fx = LiveApiFixture::new("cold-alias-tcp");
    let tenant: TenantId = 100;
    let env_id: u32 = 1;
    let mesh_id: u64 = MESH_ID_BIT | 10;

    let worker_a = fx.bind_and_start_worker(1, tenant);
    let worker_b = fx.bind_and_start_worker(2, tenant);

    let job_a = fx.create_and_place(tenant, env_id, [mesh_id, 0, 0, 0], 1, 1);
    let job_b = fx.create_and_place(tenant, env_id, [mesh_id, 0, 0, 0], 2, 1);
    fx.api
        .aliases()
        .set(tenant, mesh_id, "db", job_b)
        .expect("register alias `db` on mesh");

    let sb_a = attach_sandbox(
        &worker_a,
        fx.dir(),
        job_a,
        tenant,
        env_id,
        &[(mesh_id, "backend")],
        PlacementEpoch(1),
    );
    let sb_b = attach_sandbox(
        &worker_b,
        fx.dir(),
        job_b,
        tenant,
        env_id,
        &[(mesh_id, "backend")],
        PlacementEpoch(1),
    );

    let dns_ipv6 = worker_a.switch().address_config().dns_ipv6;

    // 1. Cold mesh-qualified alias query: must resolve on the VERY FIRST query without retry.
    let reply_mesh =
        query_dns_aaaa_once(&sb_a, dns_ipv6, 0x1001, "db.backend.mesh.rvisor.internal");
    assert_eq!(
        reply_mesh.flags & 0x000f,
        RCODE_NOERROR,
        "cold mesh alias query must return NOERROR: {reply_mesh:?}"
    );
    let resolved_ip = extract_first_aaaa(&reply_mesh).expect("AAAA record for db.backend");
    assert_eq!(resolved_ip, sb_b.ipv6);

    // 2. Short alias query (`db.rvisor.internal`) must also resolve to sandbox B's IPv6.
    let reply_short = query_dns_aaaa_once(&sb_a, dns_ipv6, 0x1002, "db.rvisor.internal");
    assert_eq!(
        reply_short.flags & 0x000f,
        RCODE_NOERROR,
        "short alias query must return NOERROR: {reply_short:?}"
    );
    assert_eq!(extract_first_aaaa(&reply_short), Some(sb_b.ipv6));

    // 3. Establish a full cross-worker IPv6 TCP connection to the resolved IPv6 address and
    //    exchange payloads in both directions over the authenticated intra-region UDP tunnel.
    let (client_sock, server_sock) = establish_tcp_to(&sb_a, &sb_b, resolved_ip, 5432);
    let a_to_b = b"hello from worker A over live API location + alias resolution!";
    assert_eq!(
        transfer_stream(&sb_a, client_sock, &sb_b, server_sock, a_to_b),
        a_to_b
    );
    let b_to_a = b"ack from worker B across the authenticated intra-region tunnel!";
    assert_eq!(
        transfer_stream(&sb_b, server_sock, &sb_a, client_sock, b_to_a),
        b_to_a
    );

    let stats_a = worker_a.switch().stats();
    let stats_b = worker_b.switch().stats();
    assert!(stats_a.tunnel_tx_datagrams > 0, "{stats_a:?}");
    assert!(stats_a.tunnel_rx_datagrams > 0, "{stats_a:?}");
    assert!(stats_a.mesh_forwarded_frames > 0, "{stats_a:?}");
    assert_eq!(stats_a.crypto_auth_drops, 0, "{stats_a:?}");
    assert!(stats_a.dns_queries_handled >= 2, "{stats_a:?}");

    assert!(stats_b.tunnel_tx_datagrams > 0, "{stats_b:?}");
    assert!(stats_b.tunnel_rx_datagrams > 0, "{stats_b:?}");
    assert!(stats_b.mesh_forwarded_frames > 0, "{stats_b:?}");
    assert_eq!(stats_b.crypto_auth_drops, 0, "{stats_b:?}");

    drop(sb_a);
    drop(sb_b);
    worker_a.stop();
    worker_b.stop();
}

#[test]
fn two_workers_live_api_cross_tenant_and_unshared_mesh_isolated() {
    let mut fx = LiveApiFixture::new("isolation");
    let tenant_a: TenantId = 100;
    let tenant_c: TenantId = 200;
    let env_id: u32 = 1;
    let mesh_id: u64 = MESH_ID_BIT | 20;

    let worker_a = fx.bind_and_start_worker(1, tenant_a);
    let worker_b = fx.bind_and_start_worker(2, tenant_a);

    let job_a = fx.create_and_place(tenant_a, env_id, [mesh_id, 0, 0, 0], 1, 1);
    // Sandbox C: different tenant on worker B.
    let job_c = fx.create_and_place(tenant_c, env_id, [mesh_id, 0, 0, 0], 2, 1);
    // Sandbox D: same tenant and env on worker B, but NOT in any shared mesh.
    let job_d = fx.create_and_place(tenant_a, env_id, [0; MAX_MESH_MEMBERSHIPS], 2, 1);

    // Register alias `secret` on `mesh_id` owned by `tenant_c`.
    fx.api
        .aliases()
        .set(tenant_c, mesh_id, "secret", job_c)
        .expect("register cross-tenant alias");

    let sb_a = attach_sandbox(
        &worker_a,
        fx.dir(),
        job_a,
        tenant_a,
        env_id,
        &[(mesh_id, "backend")],
        PlacementEpoch(1),
    );
    let sb_c = attach_sandbox(
        &worker_b,
        fx.dir(),
        job_c,
        tenant_c,
        env_id,
        &[(mesh_id, "backend")],
        PlacementEpoch(1),
    );
    let sb_d = attach_sandbox(
        &worker_b,
        fx.dir(),
        job_d,
        tenant_a,
        env_id,
        &[],
        PlacementEpoch(1),
    );

    let dns_ipv6 = worker_a.switch().address_config().dns_ipv6;

    // Cold alias query from A for C's alias must return NXDOMAIN (not AAAA).
    let reply_c = query_dns_aaaa_once(
        &sb_a,
        dns_ipv6,
        0x2001,
        "secret.backend.mesh.rvisor.internal",
    );
    assert_eq!(
        reply_c.flags & 0x000f,
        RCODE_NXDOMAIN,
        "cross-tenant alias must return NXDOMAIN: {reply_c:?}"
    );
    assert_eq!(extract_first_aaaa(&reply_c), None);

    // Listen on C and D so any delivered SYN would be visible.
    let listen_c = sb_c.driver.stack.tcp_socket(AF_INET6).unwrap();
    sb_c.driver
        .stack
        .tcp_bind(listen_c, NetSocketAddr::v6(sb_c.ipv6.octets(), 9001))
        .unwrap();
    sb_c.driver.stack.tcp_listen(listen_c, 8).unwrap();

    let listen_d = sb_d.driver.stack.tcp_socket(AF_INET6).unwrap();
    sb_d.driver
        .stack
        .tcp_bind(listen_d, NetSocketAddr::v6(sb_d.ipv6.octets(), 9002))
        .unwrap();
    sb_d.driver.stack.tcp_listen(listen_d, 8).unwrap();

    let c_rx_before = sb_c.pump.stats().rx_frames;
    let d_rx_before = sb_d.pump.stats().rx_frames;

    // Direct TCP SYN from A to C (cross-tenant): must be dropped, never delivered to C.
    let sock_to_c = sb_a.driver.stack.tcp_socket(AF_INET6).unwrap();
    let _ = sb_a.driver.stack.tcp_connect(
        sock_to_c,
        NetSocketAddr::v6(sb_c.ipv6.octets(), 9001),
        sb_a.driver.now_us(),
    );
    sb_a.pump.wake_tx();

    assert!(
        wait_until(Duration::from_secs(5), || {
            worker_a.switch().stats().cross_tenant_drops > 0
        }),
        "expected cross_tenant_drops > 0 after SYN to cross-tenant job C: {:?}",
        worker_a.switch().stats()
    );
    let drops_after_c = worker_a.switch().stats().cross_tenant_drops;

    // Direct TCP SYN from A to D (same tenant, no shared mesh): must also be dropped.
    let sock_to_d = sb_a.driver.stack.tcp_socket(AF_INET6).unwrap();
    let _ = sb_a.driver.stack.tcp_connect(
        sock_to_d,
        NetSocketAddr::v6(sb_d.ipv6.octets(), 9002),
        sb_a.driver.now_us(),
    );
    sb_a.pump.wake_tx();

    assert!(
        wait_until(Duration::from_secs(5), || {
            worker_a.switch().stats().cross_tenant_drops > drops_after_c
        }),
        "expected cross_tenant_drops to increase after SYN to unshared-mesh job D: {:?}",
        worker_a.switch().stats()
    );

    // Give a brief window to confirm nothing leaked to C or D.
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        sb_c.pump.stats().rx_frames,
        c_rx_before,
        "sandbox C must receive zero frames from cross-tenant A"
    );
    assert_eq!(
        sb_d.pump.stats().rx_frames,
        d_rx_before,
        "sandbox D must receive zero frames from unshared-mesh A"
    );
    assert!(sb_c.driver.stack.tcp_accept(listen_c).is_err());
    assert!(sb_d.driver.stack.tcp_accept(listen_d).is_err());

    drop(sb_a);
    drop(sb_c);
    drop(sb_d);
    worker_a.stop();
    worker_b.stop();
}

#[test]
fn worker_net_rejects_bad_api_key_file_before_start() {
    let tmp = TempDirGuard::new("bad-key-file");
    let valid_api_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

    // 1. Missing file.
    let missing = tmp.path().join("does-not-exist.key");
    let cfg = NetConfig {
        api_addr: Some(valid_api_addr),
        api_key_file: Some(missing),
        ..NetConfig::default()
    };
    let err = WorkerNet::bind(&cfg)
        .err()
        .expect("missing key file must fail");
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");

    // 2. Directory path.
    let cfg = NetConfig {
        api_addr: Some(valid_api_addr),
        api_key_file: Some(tmp.path().to_path_buf()),
        ..NetConfig::default()
    };
    let err = WorkerNet::bind(&cfg)
        .err()
        .expect("directory key file must fail");
    assert!(
        err.to_string().contains("regular file"),
        "expected regular file error, got: {err}"
    );

    // 3. FIFO (named pipe) — must fail promptly without hanging!
    let fifo = tmp.path().join("key.fifo");
    mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).expect("create FIFO");
    let cfg = NetConfig {
        api_addr: Some(valid_api_addr),
        api_key_file: Some(fifo),
        ..NetConfig::default()
    };
    let start = Instant::now();
    let err = WorkerNet::bind(&cfg)
        .err()
        .expect("FIFO key file must fail");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "FIFO rejection took too long: {:?}",
        start.elapsed()
    );
    assert!(
        err.to_string().contains("regular file"),
        "expected regular file error for FIFO, got: {err}"
    );

    // 4. Empty file and newline-only files.
    for (name, content) in [
        ("empty.key", ""),
        ("lf-only.key", "\n"),
        ("crlf-only.key", "\r\n"),
    ] {
        let p = tmp.path().join(name);
        fs::write(&p, content).unwrap();
        let cfg = NetConfig {
            api_addr: Some(valid_api_addr),
            api_key_file: Some(p),
            ..NetConfig::default()
        };
        let err = WorkerNet::bind(&cfg)
            .err()
            .unwrap_or_else(|| panic!("{name} must fail"));
        assert!(
            err.to_string().contains("empty"),
            "{name}: expected empty error, got: {err}"
        );
    }

    // 5. Oversized file (> 8 KiB) — must fail without echoing secret bytes.
    let secret_sentinel = "SUPER_SECRET_OVERFLOW_SENTINEL_987654321";
    let oversized = tmp.path().join("oversized.key");
    let mut big = String::from(secret_sentinel);
    big.push_str(&"x".repeat(8 * 1024));
    fs::write(&oversized, &big).unwrap();
    let cfg = NetConfig {
        api_addr: Some(valid_api_addr),
        api_key_file: Some(oversized),
        ..NetConfig::default()
    };
    let err = WorkerNet::bind(&cfg)
        .err()
        .expect("oversized key file must fail");
    let msg = err.to_string();
    assert!(!msg.contains(secret_sentinel), "error leaked secret: {msg}");

    // 6. Control character in bearer token — must fail without echoing secret bytes.
    let ctrl_sentinel = "SUPER_SECRET_CTRL_SENTINEL_123456789";
    let ctrl_file = tmp.path().join("ctrl.key");
    fs::write(&ctrl_file, format!("{ctrl_sentinel}\x07bad\n")).unwrap();
    let cfg = NetConfig {
        api_addr: Some(valid_api_addr),
        api_key_file: Some(ctrl_file),
        ..NetConfig::default()
    };
    let err = WorkerNet::bind(&cfg)
        .err()
        .expect("control-char key file must fail");
    let msg = err.to_string();
    assert!(!msg.contains(ctrl_sentinel), "error leaked secret: {msg}");

    // 7. `--net-api-key-file` without `--net-api` — fail closed with InvalidInput.
    let ok_file = tmp.path().join("ok.key");
    fs::write(&ok_file, "valid-token\n").unwrap();
    let cfg = NetConfig {
        api_addr: None,
        api_key_file: Some(ok_file),
        ..NetConfig::default()
    };
    let err = WorkerNet::bind(&cfg)
        .err()
        .expect("api_key_file without api_addr must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
}

#[test]
fn standby_worker_net_preserves_api_location_and_alias_resolution_after_u5_handover() {
    let mut fx = LiveApiFixture::new("u5-handover");
    let tenant: TenantId = 100;
    let env_id: u32 = 1;
    let mesh_id: u64 = MESH_ID_BIT | 30;

    let active_a = fx.bind_and_start_worker(1, tenant);
    let worker_b = fx.bind_and_start_worker(2, tenant);
    let tunnel_a_addr = active_a.tunnel_addr();

    let job_a = fx.create_and_place(tenant, env_id, [mesh_id, 0, 0, 0], 1, 1);
    let sb_a = attach_sandbox(
        &active_a,
        fx.dir(),
        job_a,
        tenant,
        env_id,
        &[(mesh_id, "backend")],
        PlacementEpoch(1),
    );

    // Perform full U5 two-phase switch handover on worker A with `api_addr` + `api_key_file`.
    let (active_sock, standby_sock) = UnixStream::pair().expect("UnixStream::pair");
    let mut standby_cfg = fx.worker_net_config(tenant);
    standby_cfg.tunnel_bind = tunnel_a_addr;
    // Also exercise an egress block to keep parity with realistic configs.
    standby_cfg.egress_blocks = vec![(Ipv4Addr::new(198, 51, 100, 10), 10_000, 64)];

    let standby_thread = thread::spawn(move || {
        let standby = StandbyWorkerNet::prepare_from_peer(
            &standby_cfg,
            1,
            u16::from(REGION_ID),
            TUNNEL_KEY,
            &standby_sock,
        )
        .expect("StandbyWorkerNet::prepare_from_peer");
        assert_eq!(standby.sandbox_count(), 1);
        let anchor = standby.import_anchor();
        standby
            .commit_from_peer(&standby_sock, anchor)
            .expect("StandbyWorkerNet::commit_from_peer")
    });

    active_a
        .prepare_live_upgrade(&active_sock)
        .expect("prepare_live_upgrade");
    active_a
        .commit_live_upgrade(&active_sock)
        .expect("commit_live_upgrade");
    let (new_worker_a, left_out) = standby_thread.join().expect("join standby thread");
    assert!(
        left_out.is_empty(),
        "unexpected left_out jobs: {left_out:?}"
    );

    // Stop and drop the old worker A completely (verifying clean resolver shutdown too).
    active_a.stop();
    drop(active_a);
    assert_eq!(new_worker_a.tunnel_addr(), tunnel_a_addr);

    // AFTER handover, create and place a brand-new job B2 on worker B and register a brand-new
    // alias `fresh` in the live API. Neither worker A nor standby had ever seen `fresh` or `job_b2`.
    let job_b2 = fx.create_and_place(tenant, env_id, [mesh_id, 0, 0, 0], 2, 1);
    fx.api
        .aliases()
        .set(tenant, mesh_id, "fresh", job_b2)
        .expect("register post-handover alias `fresh`");
    let sb_b2 = attach_sandbox(
        &worker_b,
        fx.dir(),
        job_b2,
        tenant,
        env_id,
        &[(mesh_id, "backend")],
        PlacementEpoch(1),
    );

    // Cold DNS query from sandbox A (now served by `new_worker_a`) must resolve `fresh` on the
    // very first query via `ResolvingAliasDirectory` + `ResolvingLocationDirectory` + wake hooks!
    let dns_ipv6 = new_worker_a.switch().address_config().dns_ipv6;
    let reply = query_dns_aaaa_once(
        &sb_a,
        dns_ipv6,
        0x3001,
        "fresh.backend.mesh.rvisor.internal",
    );
    assert_eq!(
        reply.flags & 0x000f,
        RCODE_NOERROR,
        "post-handover cold alias query must return NOERROR: {reply:?}"
    );
    let resolved_ip = extract_first_aaaa(&reply).expect("AAAA for fresh.backend");
    assert_eq!(resolved_ip, sb_b2.ipv6);

    // Full bidirectional TCP delivery across the inherited tunnel socket to the brand-new peer.
    let (client_sock, server_sock) = establish_tcp_to(&sb_a, &sb_b2, resolved_ip, 6379);
    let msg_ab = b"post-U5 handover request via live API resolvers";
    assert_eq!(
        transfer_stream(&sb_a, client_sock, &sb_b2, server_sock, msg_ab),
        msg_ab
    );
    let msg_ba = b"post-U5 handover response from fresh peer on worker B";
    assert_eq!(
        transfer_stream(&sb_b2, server_sock, &sb_a, client_sock, msg_ba),
        msg_ba
    );

    let stats_a = new_worker_a.switch().stats();
    assert!(stats_a.tunnel_tx_datagrams > 0, "{stats_a:?}");
    assert!(stats_a.tunnel_rx_datagrams > 0, "{stats_a:?}");
    assert!(stats_a.mesh_forwarded_frames > 0, "{stats_a:?}");
    assert_eq!(stats_a.crypto_auth_drops, 0, "{stats_a:?}");

    drop(sb_a);
    drop(sb_b2);
    new_worker_a.stop();
    worker_b.stop();
}
