#![forbid(unsafe_code)]

//! M6 Integration Suite:
//! 1. T10 Replicated Egress Port-Block Owning Group backed by `rvisor-infra-log`'s real
//!    Multi-Raft consensus engine (`RaftNode<PortBlockStateMachine>`):
//!    - Shared regional pools & tenant-reserved static egress IPs usable from any worker (B:F1.3)
//!    - Decision 7 `Leased-Chunk+Detach`, worker eviction without stranding or double-lending
//!      (B:F1.1 / B:F1.2)
//!    - Growth blocks on port exhaustion
//!    - `TIME_WAIT` quarantine surviving Raft leader kill/failover
//!    - Raft log compaction, binary snapshot restore, and `InstallSnapshot` to a fresh learner
//!    - `Switch` public-source spoof drop (B:F1.5) & `EdgeRouter` return-path lookup via
//!      `ReplicatedPortBlockLookup`
//! 2. Live cross-process `rvisor-infra-edge` <-> `rvisor-infra-api` end-to-end integration
//!    (Issue #105 + PR #197) exercising all 5 ingress/internal endpoints against a real
//!    spawned `rvisor-infra-api` binary over loopback HTTP plus cryptographic TLS 1.3
//!    `CertificateVerify` signature verification with `ring`.
//!
//! Shared-machine isolation: binds `127.0.0.1:0` only, uses unique PID+counter temporary
//! directories cleaned on drop, and manages spawned processes with RAII `ChildGuard`.

#[path = "support/temp_dir.rs"]
mod temp_dir;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use temp_dir::TempDir;

use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA256_ASN1_SIGNING, ED25519, EcdsaKeyPair, Ed25519KeyPair,
    KeyPair, UnparsedPublicKey,
};

use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiClientError, ApiIngressDirectory, ApiIngressDirectoryConfig,
    ApiReplicaWakeup, AsyncRemoteSignerConfig, AsyncRemoteSignerPool, HttpCertFetchClient,
    HttpRemoteSignBackend, RemoteSignBackend, RemoteSignScheme, SignPoolError, SignRequest,
    base64_decode, base64_encode, build_tls13_server_cert_verify_payload,
    validate_tls13_server_cert_verify_payload,
};
use rvisor_infra_edge::packet::{
    build_ipv4_tcp_packet as edge_build_ipv4_tcp, build_ipv4_udp_packet as edge_build_ipv4_udp,
};
use rvisor_infra_edge::port_blocks::{
    AllocatorCommand, AllocatorError, PoolConfig, PoolId, PortBlockAllocator,
    PortBlockStateMachine, ReplicatedAllocatorError, ReplicatedPortBlockGroup, SlotOwner,
};
use rvisor_infra_edge::proxy_tier::{
    AcmeChallengeLookup, AcmeHttp01Server, BalancingPolicy, ExposureMode, HashKeySource,
    IngressDirectory, IngressResolveError, ProxyTierConfig, ProxyTierServer, ReplicaState,
    RequestContext, ScaleFromZeroConfig, ScaleFromZeroCoordinator,
};
use rvisor_infra_edge::router::{
    EdgeRouter, EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LookupResult, SandboxLocation,
};
use rvisor_infra_edge::sni_proxy::{ProxyV2Header, build_tls_client_hello};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftError, WalDurability,
};
use rvisor_protocol::{JobId, PlacementEpoch, ProjectId, RequestId};
use rvisor_worker_switch::{
    AliasDirectory, DNS_TYPE_AAAA, DnsMessage, EgressBlock as SwitchEgressBlock, EgressPolicy,
    InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort, IpCidr, MESH_ID_BIT,
    ManualClock, MeshSet, MockUpstreamResolver, NicFrame, RCODE_NOERROR, RCODE_NXDOMAIN,
    RateLimits, SandboxRegistration, Switch, SwitchConfig, TransportMeta, UdpTunnelTransport,
    build_dns_query, build_ipv4_tcp_packet as switch_build_ipv4_tcp, build_ipv6_udp_packet,
    parse_ip_packet, tcp_flags,
};

// ===========================================================================
// Shared-Machine Isolation Helpers (TempDirGuard, ChildGuard, Loopback IO)
// ===========================================================================

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child process");
        Self { child: Some(child) }
    }

    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
    }

    fn take_stderr_text(&mut self) -> String {
        let Some(ref mut c) = self.child else {
            return String::new();
        };
        let mut s = String::new();
        if let Some(ref mut stderr) = c.stderr {
            let _ = stderr.read_to_string(&mut s);
        }
        s
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn bind_udp_loopback() -> UdpSocket {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    sock.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set_read_timeout");
    sock
}

fn recv_udp(sock: &UdpSocket) -> Vec<u8> {
    let mut buf = [0u8; 65_536];
    let (n, _) = sock.recv_from(&mut buf).expect("recv_from udp");
    buf[..n].to_vec()
}

fn expect_no_udp(sock: &UdpSocket, wait: Duration) {
    sock.set_read_timeout(Some(wait)).unwrap();
    let mut buf = [0u8; 2048];
    let res = sock.recv_from(&mut buf);
    assert!(
        res.is_err(),
        "expected no UDP packet within {wait:?}, but received {:?}",
        res.map(|(n, _)| n)
    );
    sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
}

fn poll_until(switches: &[&Switch], timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        let mut work = 0usize;
        for sw in switches {
            work += sw.poll_once();
        }
        if pred() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for switch condition after {timeout:?}"
        );
        if work == 0 {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

// ===========================================================================
// Part 1 Helpers: 3-Node Real Raft PortBlockCluster
// ===========================================================================

struct PortBlockCluster {
    durability: WalDurability,
    nodes: HashMap<NodeId, Arc<ReplicatedPortBlockGroup>>,
    temp_dir: TempDir,
}

impl PortBlockCluster {
    fn start_3node(_label: &str, pool_cfg: PoolConfig, durability: WalDurability) -> Self {
        let temp_dir = TempDir::new();
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<PortBlockStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = ReplicatedPortBlockGroup::bind_ephemeral().expect("bind raft ephemeral");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(addrs);
        let mut nodes = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = if durability == WalDurability::InMemory {
                None
            } else {
                Some(temp_dir.0.join(format!("node-{id}")))
            };
            let raft_cfg = RaftConfig::new(id, cluster_cfg.clone(), durability, state_dir);
            let group = ReplicatedPortBlockGroup::spawn(pool_cfg, raft_cfg, Some(b))
                .expect("spawn ReplicatedPortBlockGroup replica");
            nodes.insert(id, Arc::new(group));
        }
        let cluster = Self {
            durability,
            nodes,
            temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(10), None)
            .expect("initial 3-node Raft leader elected");
        cluster
    }

    fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<Arc<ReplicatedPortBlockGroup>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let candidate = self
                .nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(l) = candidate {
                return Some(l);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn wait_all_applied(&self, node_ids: &[NodeId], min_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if node_ids
                .iter()
                .all(|id| self.nodes[id].applied_index() >= min_index)
            {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("nodes {node_ids:?} did not apply up to index {min_index}");
    }

    fn spawn_blank_learner(
        &mut self,
        new_id: NodeId,
        voter_ids: &[NodeId],
    ) -> (SocketAddr, Arc<ReplicatedPortBlockGroup>) {
        let b = ReplicatedPortBlockGroup::bind_ephemeral().expect("bind learner ephemeral");
        let addr = b.addr;
        let mut addrs: Vec<(NodeId, SocketAddr)> = voter_ids
            .iter()
            .map(|id| (*id, self.nodes[id].local_addr()))
            .collect();
        addrs.push((new_id, addr));
        let cfg = ClusterConfig {
            voters: voter_ids.to_vec(),
            learners: vec![new_id],
            addrs,
        };
        let state_dir = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(self.temp_dir.0.join(format!("node-{new_id}")))
        };
        let raft_cfg = RaftConfig::new(new_id, cfg, self.durability, state_dir);
        // Deliberately initialize learner with default PoolConfig to prove InstallSnapshot
        // replaces config & full state atomically!
        let learner = Arc::new(
            ReplicatedPortBlockGroup::spawn(PoolConfig::default(), raft_cfg, Some(b))
                .expect("spawn learner replica"),
        );
        self.nodes.insert(new_id, Arc::clone(&learner));
        (addr, learner)
    }

    /// Run `f` on the leader, retrying with the same request id: a proposal that timed out
    /// or lost its leader may still commit, so a retry must not apply it twice.
    fn with_leader<T>(
        &self,
        mut f: impl FnMut(&ReplicatedPortBlockGroup, RequestId) -> Result<T, ReplicatedAllocatorError>,
    ) -> Result<T, AllocatorError> {
        static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
        let mut request_id: RequestId = [0; 16];
        request_id[..8]
            .copy_from_slice(&NEXT_REQUEST.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(leader) = self.wait_for_leader(Duration::from_secs(2), None) {
                match f(&leader, request_id) {
                    Ok(val) => return Ok(val),
                    Err(ReplicatedAllocatorError::Allocator(err)) => return Err(err),
                    Err(ReplicatedAllocatorError::Raft(
                        RaftError::NotLeader { .. }
                        | RaftError::OutcomeUnknown { .. }
                        | RaftError::Timeout,
                    )) => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(other) => panic!("unexpected replicated allocator error: {other}"),
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("with_leader timed out");
    }
}

impl Drop for PortBlockCluster {
    fn drop(&mut self) {
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

// ===========================================================================
// TEST 1: Replicated Port-Block Owning Group (Multi-Raft) + Egress Dataplane
// ===========================================================================

#[test]
fn replicated_port_block_raft_failover_move_eviction_tenant_reserved_and_spoof_drop() {
    let region_id = 1u16;
    let pool_cfg = PoolConfig {
        port_start: 1024,
        port_end: 1536, // exactly 8 blocks of 64 ports per IP
        block_size: 64,
        quarantine_ms: 60_000,
    };

    let mut cluster = PortBlockCluster::start_3node("t10-raft", pool_cfg, WalDurability::Fdatasync);

    let shared_ip = Ipv4Addr::new(198, 51, 100, 10);
    let tenant_7_ip = Ipv4Addr::new(198, 51, 100, 77);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 88);

    // 1. Add BOTH a SharedRegion pool and a TenantReserved(7) static egress IP pool via Raft.
    let shared_added = cluster
        .with_leader(|l, rid| l.add_pool(rid, PoolId::shared_region(), &[shared_ip], region_id))
        .expect("add shared pool");
    assert_eq!(shared_added, 8);

    let t7_added = cluster
        .with_leader(|l, rid| {
            l.add_pool(rid, PoolId::tenant_reserved(7), &[tenant_7_ip], region_id)
        })
        .expect("add tenant 7 reserved pool");
    assert_eq!(t7_added, 8);

    // 2. Decision 7 Leased-Chunk + Detach-on-Move + Worker Eviction (Hazards B:F1.1 & B:F1.2).
    const WORKER_A: u64 = 101;
    const WORKER_B: u64 = 102;
    let s_move = JobId::new(1, 10);

    // Lease a 4-block chunk to Worker A at t = 1_000.
    let chunk = cluster
        .with_leader(|l, rid| l.allocate_chunk(rid, WORKER_A, PoolId::shared_region(), 4, 1_000))
        .expect("lease chunk to Worker A");
    assert_eq!(chunk.len(), 4);
    let moved_block = chunk[1];

    // Confirm chunk slots are tracked as WorkerChunk(WORKER_A) and NOT yet Assigned.
    {
        let leader = cluster
            .wait_for_leader(Duration::from_secs(2), None)
            .unwrap();
        assert_eq!(
            leader.lookup_slot(moved_block.public_ip, moved_block.first_port()),
            SlotOwner::WorkerChunk(WORKER_A)
        );
        assert_eq!(
            leader.lookup_owner(moved_block.public_ip, moved_block.first_port()),
            LookupResult::NotFound
        );
        let st = leader.pool_stats(PoolId::Shared).unwrap();
        assert_eq!(st.total_blocks, 8);
        assert_eq!(st.free_blocks, 4);
        assert_eq!(st.leased_chunk_blocks, 4);
        assert_eq!(st.assigned_blocks, 0);
        assert_eq!(st.quarantined_blocks, 0);
    }

    // S_move moves from Worker A -> Worker B at t = 2_000: detach moved_block into owning group!
    let detached = cluster
        .with_leader(|l, rid| l.detach_block(rid, s_move, moved_block, WORKER_A, 2_000))
        .expect("detach moving sandbox block");
    assert_eq!(detached, moved_block);

    // Verify all 3 Raft replicas converged and see S_move owning moved_block!
    let detached_idx = cluster
        .wait_for_leader(Duration::from_secs(2), None)
        .unwrap()
        .applied_index();
    cluster.wait_all_applied(&[1, 2, 3], detached_idx, Duration::from_secs(5));
    for id in [1, 2, 3] {
        assert_eq!(
            cluster.nodes[&id].lookup_owner(shared_ip, moved_block.first_port()),
            LookupResult::Found(s_move),
            "replica {id} must reflect detached ownership of moved_block"
        );
    }

    // Evict Worker A at t = 3_000 passing the full original 4-block chunk list:
    // ONLY the 3 non-detached blocks [0, 2, 3] are reclaimed into quarantine (expires at 63_000);
    // moved_block (chunk[1], detached to S_move) MUST stay intact and never be double-lent!
    let chunk_refs: Vec<(Ipv4Addr, u16)> =
        chunk.iter().map(|b| (b.public_ip, b.block_index)).collect();
    let evicted = cluster
        .with_leader(|l, rid| {
            l.release_worker_chunk(
                rid,
                WORKER_A,
                PoolId::shared_region(),
                &chunk_refs,
                true,
                3_000,
            )
        })
        .expect("evict Worker A chunk");
    assert_eq!(
        evicted.len(),
        3,
        "only the 3 non-detached blocks of Worker A's chunk may be reclaimed"
    );
    assert!(
        !evicted
            .iter()
            .any(|b| b.block_index == moved_block.block_index),
        "detached moved_block must NOT be reclaimed on Worker A eviction"
    );

    // Prove no double-lending on Shared pool: allocate all 4 remaining free blocks -> none collides
    // with moved_block or quarantined blocks; 5th allocation fails with PoolExhausted!
    let mut shared_fillers = Vec::new();
    for seq in 100..104u64 {
        let jid = JobId::new(1, seq);
        let b = cluster
            .with_leader(|l, rid| l.assign_placement(rid, jid, PoolId::shared_region(), 3_500))
            .expect("allocate remaining shared free block");
        assert_ne!(b.block_index, moved_block.block_index);
        assert!(!evicted.iter().any(|q| q.block_index == b.block_index));
        shared_fillers.push((jid, b));
    }
    assert_eq!(
        cluster.with_leader(|l, rid| l.assign_placement(
            rid,
            JobId::new(1, 199),
            PoolId::shared_region(),
            3_501
        )),
        Err(AllocatorError::PoolExhausted(PoolId::Shared))
    );

    // 3. Tenant-reserved static egress IP usable from BOTH Worker A and Worker B (B:F1.3)
    //    + growth block on port exhaustion.
    let s_t7_a = JobId::new(2, 1); // originally on Worker A
    let s_t7_b = JobId::new(2, 2); // on Worker B

    let t7_b_a = cluster
        .with_leader(|l, rid| l.assign_placement(rid, s_t7_a, PoolId::tenant_reserved(7), 4_000))
        .expect("tenant 7 block on Worker A");
    let t7_b_b1 = cluster
        .with_leader(|l, rid| l.assign_placement(rid, s_t7_b, PoolId::tenant_reserved(7), 4_001))
        .expect("tenant 7 block on Worker B");
    let t7_b_b2 = cluster
        .with_leader(|l, rid| l.grow_block(rid, s_t7_b, PoolId::tenant_reserved(7), 4_002))
        .expect("tenant 7 growth block for s_t7_b");

    assert_eq!(t7_b_a.public_ip, tenant_7_ip);
    assert_eq!(t7_b_b1.public_ip, tenant_7_ip);
    assert_eq!(t7_b_b2.public_ip, tenant_7_ip);
    assert_ne!(t7_b_a.block_index, t7_b_b1.block_index);
    assert_ne!(t7_b_b1.block_index, t7_b_b2.block_index);

    // Release s_t7_a with was_used = true at t = 5_000 -> enters 60s TIME_WAIT quarantine (expires 65_000).
    let rel_t7_a = cluster
        .with_leader(|l, rid| l.release_sandbox(rid, s_t7_a, true, 5_000))
        .expect("release s_t7_a into quarantine");
    assert_eq!(rel_t7_a, vec![t7_b_a]);

    // Exhaust the remaining 5 free blocks of Tenant(7) so ONLY t7_b_a's quarantined block remains.
    for seq in 200..205u64 {
        let b = cluster
            .with_leader(|l, rid| {
                l.assign_placement(rid, JobId::new(2, seq), PoolId::tenant_reserved(7), 5_100)
            })
            .expect("fill remaining tenant 7 free block");
        assert_ne!(b.block_index, t7_b_a.block_index);
    }

    // 4. KILL THE RAFT LEADER and verify failover preserves assignments & TIME_WAIT quarantine!
    let old_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("current leader before kill");
    let old_leader_id = old_leader.node_id();
    let old_term = old_leader.leader_term();
    let pre_kill_snap = old_leader.snapshot_state();
    let pre_kill_applied = old_leader.applied_index();
    let survivors: Vec<NodeId> = [1, 2, 3]
        .into_iter()
        .filter(|&id| id != old_leader_id)
        .collect();
    cluster.wait_all_applied(&survivors, pre_kill_applied, Duration::from_secs(5));

    // Hard kill old leader (cuts TCP immediately and stops actor).
    old_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(10), Some(old_leader_id))
        .expect("surviving 2 nodes must elect a new Raft leader");
    assert_ne!(new_leader.node_id(), old_leader_id);
    assert!(
        new_leader.leader_term() > old_term,
        "new leader term {:?} must exceed old term {:?}",
        new_leader.leader_term(),
        old_term
    );
    assert_eq!(
        new_leader.snapshot_state(),
        pre_kill_snap,
        "surviving leader must hold identical committed state after leader kill"
    );

    // Linearizable read confirms S_move & S_t7_b ownership survived leader failover.
    assert_eq!(
        new_leader
            .linearizable_lookup_owner(shared_ip, moved_block.first_port())
            .expect("linearizable read"),
        LookupResult::Found(s_move)
    );
    assert_eq!(
        new_leader
            .linearizable_lookup_owner(tenant_7_ip, t7_b_b2.first_port())
            .expect("linearizable read"),
        LookupResult::Found(s_t7_b)
    );

    // Quarantined block t7_b_a MUST NOT be assignable at t = 64_999 (1 ms before expiry)!
    assert_eq!(
        cluster.with_leader(|l, rid| l.assign_placement(
            rid,
            JobId::new(2, 999),
            PoolId::tenant_reserved(7),
            64_999
        )),
        Err(AllocatorError::PoolExhausted(PoolId::Tenant(7)))
    );

    // advance_time(64_999) reclaims Worker A's 3 expired chunk blocks (expired at 63_000 ->
    // proves zero stranding of evicted worker chunks!) while keeping t7_b_a quarantined!
    let reaped_at_64999 = cluster
        .with_leader(|l, rid| l.advance_time(rid, 64_999))
        .expect("advance_time 64_999");
    assert_eq!(reaped_at_64999, 3);
    let shared_stats = new_leader.pool_stats(PoolId::Shared).unwrap();
    assert_eq!(shared_stats.free_blocks, 3);
    assert_eq!(shared_stats.quarantined_blocks, 0);
    assert_eq!(shared_stats.leased_chunk_blocks, 0);
    assert_eq!(shared_stats.assigned_blocks, 5); // s_move + 4 fillers

    // At t = 65_000, t7_b_a's quarantine expires cleanly!
    let reaped_at_65000 = cluster
        .with_leader(|l, rid| l.advance_time(rid, 65_000))
        .expect("advance_time 65_000");
    assert_eq!(reaped_at_65000, 1);

    let s_t7_c = JobId::new(2, 99);
    let reused_t7 = cluster
        .with_leader(|l, rid| l.assign_placement(rid, s_t7_c, PoolId::tenant_reserved(7), 65_000))
        .expect("assign after quarantine expiry");
    assert_eq!(
        reused_t7.block_index, t7_b_a.block_index,
        "expired quarantined block must be reclaimed and reused cleanly"
    );

    // Also put one filler sandbox into fresh quarantine so snapshot & InstallSnapshot prove
    // BOTH active assignments AND active quarantines survive compaction & restore!
    let (filler_jid, filler_block) = shared_fillers[0];
    let filler_rel = cluster
        .with_leader(|l, rid| l.release_sandbox(rid, filler_jid, true, 66_000))
        .expect("quarantine filler_jid");
    assert_eq!(filler_rel, vec![filler_block]);

    // 5. Raft Snapshot + Log Compaction + InstallSnapshot to a fresh 4th learner node!
    let active_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
        .expect("active leader");
    let snap_bytes = active_leader
        .encode_snapshot()
        .expect("encode snapshot bytes");
    let direct_restored =
        PortBlockAllocator::from_snapshot(&snap_bytes).expect("restore direct snapshot");
    assert_eq!(
        direct_restored.snapshot_state(),
        active_leader.snapshot_state(),
        "direct snapshot round-trip must preserve exact assignments & quarantines"
    );

    let compact_idx = active_leader.applied_index();
    active_leader
        .compact_up_to(compact_idx)
        .expect("compact leader Raft log into snapshot");
    assert!(active_leader.snapshot_index() >= compact_idx);

    // Spawn a brand-new 4th learner with empty state and add it to the compacted leader:
    // Raft ships InstallSnapshot over real TCP!
    let (learner_addr, learner) = cluster.spawn_blank_learner(4, &survivors);
    let conf_idx = active_leader
        .add_learner(4, learner_addr)
        .expect("add_learner 4");
    active_leader
        .wait_learner_caught_up(4, conf_idx, Duration::from_secs(10))
        .expect("learner caught up via InstallSnapshot");
    cluster.wait_all_applied(&[4], conf_idx, Duration::from_secs(5));
    assert_eq!(
        learner.snapshot_state(),
        active_leader.snapshot_state(),
        "fresh learner restored via Raft InstallSnapshot must match leader state bit-for-bit"
    );
    assert_eq!(
        learner.lookup_slot(filler_block.public_ip, filler_block.first_port()),
        SlotOwner::Quarantined {
            expires_at_ms: 66_000 + pool_cfg.quarantine_ms
        }
    );

    // 6. Dataplane Proof: Switch public-source spoof drop (B:F1.5) + EdgeRouter return-path
    //    lookup backed directly by `ReplicatedPortBlockLookup`!
    let internet_peer = bind_udp_loopback();
    let internet_peer_addr = internet_peer.local_addr().unwrap();

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    shared_ips.insert(tenant_7_ip);

    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        // Wire EdgeRouter directly onto the Raft learner's committed ReplicatedPortBlockLookup!
        Arc::new(learner.lookup()),
        edge_dir.clone(),
    );
    let edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_peer_addr),
    )
    .expect("spawn EdgeUdpNode");

    let sw_locations = Arc::new(InMemoryLocationDirectory::new());
    let sw_clock = Arc::new(ManualClock::new(66_000));
    let mut sw_cfg = SwitchConfig::new(WORKER_B, region_id, [0x44u8; 32], [0x88u8; 32]);
    sw_cfg.edge_addrs.insert(region_id, edge.tunnel_addr());
    sw_cfg.default_edge_addr = Some(edge.tunnel_addr());
    sw_cfg.authenticated_edges.insert(edge.tunnel_addr());
    let sw_transport = Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
    );
    let sw_b = Switch::new(
        sw_cfg,
        sw_transport,
        sw_locations,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        sw_clock,
        None,
    )
    .expect("spawn Worker B Switch");

    let egress_policy = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]);

    // Register S_move (holding detached shared block `moved_block`) on Worker B.
    let (nic_move, warden_move) = InMemoryNicPort::pair(256);
    sw_b.register_sandbox(SandboxRegistration {
        job_id: s_move,
        tenant_id: 1,
        network_id: 10,
        epoch: PlacementEpoch(2),
        lease_deadline_ms: 200_000,
        egress_blocks: vec![SwitchEgressBlock {
            region_id,
            public_ipv4: moved_block.public_ip,
            port_base: moved_block.first_port(),
            port_len: moved_block.port_count,
        }],
        dedicated_ingress_ips: vec![],
        egress_policy: egress_policy.clone(),
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::new(nic_move),
        imported_state: None,
    })
    .expect("register s_move on Worker B");

    // Register S_t7_b (holding tenant-7 initial + growth blocks) on Worker B.
    let (nic_t7, warden_t7) = InMemoryNicPort::pair(256);
    sw_b.register_sandbox(SandboxRegistration {
        job_id: s_t7_b,
        tenant_id: 7,
        network_id: 70,
        epoch: PlacementEpoch(1),
        lease_deadline_ms: 200_000,
        egress_blocks: vec![
            SwitchEgressBlock {
                region_id,
                public_ipv4: t7_b_b1.public_ip,
                port_base: t7_b_b1.first_port(),
                port_len: t7_b_b1.port_count,
            },
            SwitchEgressBlock {
                region_id,
                public_ipv4: t7_b_b2.public_ip,
                port_base: t7_b_b2.first_port(),
                port_len: t7_b_b2.port_count,
            },
        ],
        dedicated_ingress_ips: vec![],
        egress_policy,
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::new(nic_t7),
        imported_state: None,
    })
    .expect("register s_t7_b on Worker B");

    for (jid, net, ep) in [(s_move, 10, 2), (s_t7_b, 70, 1)] {
        edge_dir.set_location(
            jid,
            LookupResult::Found(SandboxLocation {
                job_id: jid,
                worker_id: WORKER_B,
                worker_addr: sw_b.local_tunnel_addr(),
                epoch: PlacementEpoch(ep),
                network_id: net,
                region_id,
            }),
        );
    }

    // B:F1.5 Spoof 1: Compromised S_move warden forges another sandbox's port on shared_ip -> DROPPED!
    let forged_shared_port = switch_build_ipv4_tcp(
        shared_ip,
        remote_ip,
        moved_block.last_port() + 1,
        443,
        1,
        0,
        tcp_flags::SYN,
        65535,
        b"spoof-port",
    );
    warden_move
        .tx_send(NicFrame::new_ip(forged_shared_port))
        .unwrap();

    // B:F1.5 Spoof 2: Compromised S_move warden forges Tenant 7's static IP + S_t7_b's port -> DROPPED!
    let forged_tenant_ip = switch_build_ipv4_tcp(
        tenant_7_ip,
        remote_ip,
        t7_b_b1.first_port() + 1,
        443,
        2,
        0,
        tcp_flags::SYN,
        65535,
        b"spoof-tenant7",
    );
    warden_move
        .tx_send(NicFrame::new_ip(forged_tenant_ip))
        .unwrap();

    sw_b.poll_once();
    assert_eq!(sw_b.stats().spoofed_egress_drops, 2);
    assert_eq!(sw_b.stats().egress_forwarded_datagrams, 0);
    expect_no_udp(&internet_peer, Duration::from_millis(40));

    // Legitimate outbound + return path for S_move (detached shared block) AND S_t7_b (tenant-7 growth block)!
    let move_sport = moved_block.first_port() + 7;
    let move_out = switch_build_ipv4_tcp(
        shared_ip,
        remote_ip,
        move_sport,
        443,
        100,
        0,
        tcp_flags::SYN | tcp_flags::PSH,
        65535,
        b"moved-sandbox-outbound",
    );
    warden_move
        .tx_send(NicFrame::new_ip(move_out.clone()))
        .unwrap();
    sw_b.poll_once();
    assert_eq!(recv_udp(&internet_peer), move_out);

    let t7_growth_sport = t7_b_b2.first_port() + 3;
    let t7_out = switch_build_ipv4_tcp(
        tenant_7_ip,
        remote_ip,
        t7_growth_sport,
        443,
        200,
        0,
        tcp_flags::SYN | tcp_flags::PSH,
        65535,
        b"tenant7-growth-outbound",
    );
    warden_t7.tx_send(NicFrame::new_ip(t7_out.clone())).unwrap();
    sw_b.poll_once();
    assert_eq!(recv_udp(&internet_peer), t7_out);

    // Return packets from Internet -> EdgeRouter (backed by ReplicatedPortBlockLookup) -> Worker B -> exact sandbox!
    let move_ret = edge_build_ipv4_tcp(
        remote_ip,
        shared_ip,
        443,
        move_sport,
        500,
        101,
        0x18,
        b"moved-sandbox-return",
    );
    internet_peer
        .send_to(&move_ret, edge.internet_addr())
        .unwrap();

    let t7_ret = edge_build_ipv4_udp(
        remote_ip,
        tenant_7_ip,
        5353,
        t7_growth_sport,
        b"tenant7-growth-return",
    );
    internet_peer
        .send_to(&t7_ret, edge.internet_addr())
        .unwrap();

    let mut rx_move = Vec::new();
    let mut rx_t7 = Vec::new();
    poll_until(&[&sw_b], Duration::from_secs(3), || {
        warden_move.rx_recv_batch(&mut rx_move, 8);
        warden_t7.rx_recv_batch(&mut rx_t7, 8);
        !rx_move.is_empty() && !rx_t7.is_empty()
    });
    assert_eq!(rx_move.len(), 1);
    assert_eq!(rx_move[0].payload, move_ret);
    assert_eq!(rx_t7.len(), 1);
    assert_eq!(rx_t7[0].payload, t7_ret);
    assert_eq!(edge.metrics().egress_returns_routed, 2);
}

#[test]
fn replicated_port_block_retry_after_timeout_applies_once() {
    let cluster = PortBlockCluster::start_3node(
        "t10-retry",
        PoolConfig {
            port_start: 1024,
            port_end: 1536,
            block_size: 64,
            quarantine_ms: 60_000,
        },
        WalDurability::Fdatasync,
    );
    let ip = Ipv4Addr::new(198, 51, 100, 10);
    let worker = 101;
    cluster
        .with_leader(|l, rid| l.add_pool(rid, PoolId::shared_region(), &[ip], 1))
        .expect("add shared pool");

    // Give up on the proposal before it can commit, as a caller under load would.
    let request_id: RequestId = [0xC5; 16];
    let cmd = AllocatorCommand::AllocateChunk {
        worker_id: worker,
        pool: PoolId::Shared,
        chunk_size: 4,
    };
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let first = leader.node().propose_with_timeout(
        cmd.encode_request(1_000, request_id).unwrap(),
        None,
        Duration::ZERO,
    );
    assert!(
        matches!(first, Err(RaftError::Timeout) | Ok(_)),
        "unexpected propose result {first:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while leader.worker_chunk_blocks(worker).len() < 4 {
        assert!(
            Instant::now() < deadline,
            "timed-out proposal never committed"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let committed = leader.worker_chunk_blocks(worker);

    // The retry carries the same request id and gets the original chunk back.
    let retried = cluster
        .with_leader(|l, _| l.allocate_chunk(request_id, worker, PoolId::Shared, 4, 1_000))
        .expect("retry allocate_chunk");
    let mut retried_sorted = retried.clone();
    retried_sorted.sort_by_key(|b| b.block_index);
    let mut committed_sorted = committed;
    committed_sorted.sort_by_key(|b| b.block_index);
    assert_eq!(retried_sorted, committed_sorted);
    let stats = leader.pool_stats(PoolId::Shared).unwrap();
    assert_eq!(stats.leased_chunk_blocks, 4, "the chunk was leased twice");
    assert_eq!(stats.free_blocks, 4);
}

// ===========================================================================
// Part 2 Helpers: Locate/Spawn Real `rvisor-infra-api`, HTTP Admin Client,
// Switch Alias Adapter, Mock PROXY v2 Backend, & Real Ring TLS 1.3 Signer
// ===========================================================================

fn locate_or_build_rvisor_infra_api() -> PathBuf {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));

    // Detect profile directory cleanly across both classic (`target/<profile>/deps/...`)
    // and fine-grained (`target/<profile>/build/<crate>/<hash>/out/...`) Cargo layouts.
    let exe = std::env::current_exe().expect("current_exe");
    let is_release = exe
        .ancestors()
        .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("release"));
    let profile = if is_release { "release" } else { "debug" };
    let bin_name = format!("rvisor-infra-api{}", std::env::consts::EXE_SUFFIX);
    let candidate = target_dir.join(profile).join(&bin_name);
    if candidate.is_file() {
        return candidate;
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(workspace_root).args([
        "build",
        "--quiet",
        "-p",
        "rvisor-infra-api",
        "--bin",
        "rvisor-infra-api",
    ]);
    if is_release {
        cmd.arg("--release");
    }
    let status = cmd
        .status()
        .expect("invoke cargo build for rvisor-infra-api");
    assert!(
        status.success(),
        "cargo build -p rvisor-infra-api --bin rvisor-infra-api failed with {status}"
    );
    assert!(
        candidate.is_file(),
        "expected built binary at {}",
        candidate.display()
    );
    candidate
}

fn wait_for_addr_file(child: &mut ChildGuard, path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && let Ok(addr) = content.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        if let Some(status) = child.try_wait() {
            let stderr = child.take_stderr_text();
            panic!(
                "rvisor-infra-api exited prematurely with {status} before writing {}:\n{stderr}",
                path.display()
            );
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!(
        "rvisor-infra-api did not write bound address to {} within {timeout:?}",
        path.display()
    );
}

struct RawHttpResp {
    status: u16,
    body: String,
}

fn raw_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> RawHttpResp {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect to HTTP server");
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    for &(k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || method == "POST" || method == "PUT" {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).expect("write headers");
    if !body.is_empty() {
        stream.write_all(body.as_bytes()).expect("write body");
    }
    stream.flush().expect("flush request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read HTTP response");
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header terminator");
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid HTTP status line: {head}"));
    let body = String::from_utf8_lossy(&raw[header_end + 4..]).into_owned();
    RawHttpResp { status, body }
}

fn extract_json_str(json_text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json_text.find(&needle)? + needle.len();
    let end = json_text[start..].find('"')? + start;
    Some(json_text[start..end].to_owned())
}

/// Bridges `rvisor-infra-edge::api_client::ApiIngressDirectory` (`GET /internal/v1/aliases`)
/// straight into `rvisor-worker-switch::AliasDirectory` for live Switch DNS proxy resolution!
struct LiveApiSwitchAliasDirectory {
    api_dir: Arc<ApiIngressDirectory>,
}

impl AliasDirectory for LiveApiSwitchAliasDirectory {
    fn resolve_alias(
        &self,
        tenant_id: ProjectId,
        _environment_id: u32,
        network_id: u64,
        alias: &str,
    ) -> Option<JobId> {
        let (owner_tid, job_id) = self
            .api_dir
            .lookup_network_alias_with_owner(network_id, alias)
            .ok()??;
        if let Some(tid) = owner_tid
            && tid != tenant_id
        {
            return None;
        }
        Some(job_id)
    }
}

/// Lightweight RAII loopback PROXY v2 backend for live scale-from-zero ClientHello replay.
struct LiveMockProxyV2Backend {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl LiveMockProxyV2Backend {
    fn start(reply_tag: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind backend 127.0.0.1:0");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let hits_bg = Arc::clone(&hits);

        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let hits_c = Arc::clone(&hits_bg);
                        thread::spawn(move || {
                            let Ok(hdr) = ProxyV2Header::read_from(&mut stream) else {
                                return;
                            };
                            assert!(hdr.authority().is_some());
                            let mut buf = [0u8; 4096];
                            let Ok(n) = stream.read(&mut buf) else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            hits_c.fetch_add(1, Ordering::AcqRel);
                            let _ = stream.write_all(reply_tag.as_bytes());
                            let _ = stream.flush();
                            let _ = stream.shutdown(Shutdown::Both);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            hits,
            thread: Some(thread),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Acquire)
    }
}

impl Drop for LiveMockProxyV2Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// Real cryptographic HTTP remote-signer sidecar speaking `rvisor-infra-api`'s exact
/// `POST /internal/v1/ingress/sign` wire contract, fetching private keys live from the
/// running `rvisor-infra-api` process via `HttpCertFetchClient` and signing with `ring`.
const MAX_SIDECAR_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_SIDECAR_HTTP_BODY_BYTES: usize = 1024 * 1024;

struct LiveCryptoSignSidecar {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    active_streams: Arc<Mutex<HashMap<u64, TcpStream>>>,
}

impl LiveCryptoSignSidecar {
    fn start(signer_token: String, cert_fetcher: Arc<HttpCertFetchClient>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind crypto sign sidecar");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let rng = Arc::new(SystemRandom::new());
        let expected_auth = Arc::new(format!("Bearer {signer_token}"));
        let conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let conn_threads_bg = Arc::clone(&conn_threads);
        let active_streams: Arc<Mutex<HashMap<u64, TcpStream>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let active_streams_bg = Arc::clone(&active_streams);
        let next_conn_id = Arc::new(AtomicU64::new(1));

        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop_bg.load(Ordering::Acquire) {
                            let _ = stream.shutdown(Shutdown::Both);
                            break;
                        }
                        let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                        if let Ok(clone) = stream.try_clone() {
                            active_streams_bg.lock().unwrap().insert(conn_id, clone);
                        }
                        let auth = Arc::clone(&expected_auth);
                        let fetcher = Arc::clone(&cert_fetcher);
                        let rng_c = Arc::clone(&rng);
                        let stop_conn = Arc::clone(&stop_bg);
                        let streams_conn = Arc::clone(&active_streams_bg);
                        let jh = thread::spawn(move || {
                            handle_crypto_sign_conn(
                                stream,
                                &auth,
                                &fetcher,
                                &rng_c,
                                stop_conn.as_ref(),
                                conn_id,
                                &streams_conn,
                            );
                        });
                        let mut conns = conn_threads_bg.lock().unwrap();
                        conns.retain(|t| !t.is_finished());
                        conns.push(jh);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            thread: Some(thread),
            conn_threads,
            active_streams,
        }
    }
}

impl Drop for LiveCryptoSignSidecar {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        let streams: Vec<TcpStream> = std::mem::take(&mut *self.active_streams.lock().unwrap())
            .into_values()
            .collect();
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.conn_threads.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

struct RemoveSidecarStream<'a> {
    conn_id: u64,
    active_streams: &'a Mutex<HashMap<u64, TcpStream>>,
}

impl Drop for RemoveSidecarStream<'_> {
    fn drop(&mut self) {
        self.active_streams.lock().unwrap().remove(&self.conn_id);
    }
}

fn handle_crypto_sign_conn(
    mut stream: TcpStream,
    expected_auth: &str,
    cert_fetcher: &HttpCertFetchClient,
    rng: &SystemRandom,
    stop: &AtomicBool,
    conn_id: u64,
    active_streams: &Mutex<HashMap<u64, TcpStream>>,
) {
    let _remove_guard = RemoveSidecarStream {
        conn_id,
        active_streams,
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if stop.load(Ordering::Acquire) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let prev_len = raw.len();
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                let search_start = prev_len.saturating_sub(3);
                if let Some(rel) = raw[search_start..]
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                {
                    let pos = search_start + rel;
                    if pos > MAX_SIDECAR_HTTP_HEADER_BYTES {
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                    break pos;
                }
                if raw.len() > MAX_SIDECAR_HTTP_HEADER_BYTES {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut auth_hdr: Option<String> = None;
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("authorization") {
                auth_hdr = Some(v.trim().to_owned());
            } else if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }

    if content_len > MAX_SIDECAR_HTTP_BODY_BYTES {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_len {
        if stop.load(Ordering::Acquire) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let to_read = (content_len - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => return,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    body.truncate(content_len);

    let write_json = |stream: &mut TcpStream, status: u16, reason: &str, json_body: &str| {
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
            json_body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Both);
    };

    if auth_hdr.as_deref() != Some(expected_auth) {
        write_json(
            &mut stream,
            401,
            "Unauthorized",
            r#"{"error":"unauthorized"}"#,
        );
        return;
    }
    if method != "POST" || path != "/internal/v1/ingress/sign" {
        write_json(&mut stream, 404, "Not Found", r#"{"error":"not_found"}"#);
        return;
    }

    let body_str = String::from_utf8_lossy(&body);
    let Some(hostname) = extract_json_str(&body_str, "hostname") else {
        write_json(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"invalid_request"}"#,
        );
        return;
    };
    let Some(scheme) = extract_json_str(&body_str, "scheme") else {
        write_json(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"invalid_scheme"}"#,
        );
        return;
    };
    let Some(payload_b64) = extract_json_str(&body_str, "payload_b64") else {
        write_json(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"invalid_signing_payload"}"#,
        );
        return;
    };
    let tenant_id = extract_json_u64(&body_str, "tenant_id").unwrap_or(0);
    let cert_id = extract_json_u64(&body_str, "cert_id").unwrap_or(0);

    let Ok(payload) = base64_decode(&payload_b64) else {
        write_json(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"invalid_signing_payload"}"#,
        );
        return;
    };
    if validate_tls13_server_cert_verify_payload(&payload).is_err() {
        write_json(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"invalid_signing_payload"}"#,
        );
        return;
    }

    // Fetch live private key material from the real `rvisor-infra-api` process!
    let material = match cert_fetcher.fetch_cert(&hostname, tenant_id, cert_id) {
        Ok(m) => m,
        Err(ApiClientError::ApiError { status, code, .. }) => {
            write_json(
                &mut stream,
                status,
                "Error",
                &format!(r#"{{"error":"{code}"}}"#),
            );
            return;
        }
        Err(_) => {
            write_json(
                &mut stream,
                502,
                "Bad Gateway",
                r#"{"error":"cert_fetch_failed"}"#,
            );
            return;
        }
    };

    // Stored `private_key` in `rvisor-infra-api` is base64-encoded PKCS#8 DER UTF-8 text.
    let pkcs8_str = String::from_utf8_lossy(material.private_key_bytes());
    let Ok(pkcs8_der) = base64_decode(pkcs8_str.trim()) else {
        write_json(
            &mut stream,
            500,
            "Internal Server Error",
            r#"{"error":"bad_key_encoding"}"#,
        );
        return;
    };

    let sig_bytes = match scheme.as_str() {
        "ecdsa_p256_sha256" => {
            let Ok(kp) = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8_der, rng)
            else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    r#"{"error":"unsupported_scheme"}"#,
                );
                return;
            };
            kp.sign(rng, &payload).expect("p256 sign").as_ref().to_vec()
        }
        "ed25519" => {
            let Ok(kp) = Ed25519KeyPair::from_pkcs8(&pkcs8_der) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    r#"{"error":"unsupported_scheme"}"#,
                );
                return;
            };
            kp.sign(&payload).as_ref().to_vec()
        }
        _ => {
            write_json(
                &mut stream,
                400,
                "Bad Request",
                r#"{"error":"invalid_scheme"}"#,
            );
            return;
        }
    };

    let sig_b64 = base64_encode(&sig_bytes);
    let resp_json = format!(
        r#"{{"hostname":"{}","tenant_id":{},"cert_id":{},"scheme":"{}","signature_b64":"{}"}}"#,
        material.hostname, material.tenant_id, material.cert_id, scheme, sig_b64
    );
    write_json(&mut stream, 200, "OK", &resp_json);
}

fn extract_json_u64(json_text: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\":");
    let start = json_text.find(&needle)? + needle.len();
    let rest = json_text[start..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

// ===========================================================================
// TEST 2: Live Cross-Process `rvisor-infra-api` <-> `rvisor-infra-edge` E2E
// ===========================================================================

#[test]
fn live_rvisor_infra_api_to_edge_client_all_five_endpoints_and_tls13_sign() {
    const ADMIN_TOKEN: &str = "edge-e2e-admin-secret-01";
    const SIGNER_TOKEN: &str = "edge-e2e-signer-secret-02";

    let api_bin = locate_or_build_rvisor_infra_api();
    let tmp = TempDir::new();
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("api.addr");
    let internal_addr_file = tmp.0.join("api.internal.addr");

    let mut cmd = Command::new(&api_bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--addr-file",
        addr_file.to_str().unwrap(),
        "--internal-addr-file",
        internal_addr_file.to_str().unwrap(),
        "--api-key",
        ADMIN_TOKEN,
        "--ingress-signer-token",
        SIGNER_TOKEN,
        "--apps-domain",
        "apps.rvisor.local",
    ]);
    let mut api_child = ChildGuard::spawn(&mut cmd);
    let api_addr = wait_for_addr_file(&mut api_child, &addr_file, Duration::from_secs(20));
    let internal_api_addr =
        wait_for_addr_file(&mut api_child, &internal_addr_file, Duration::from_secs(20));

    let admin_auth = format!("Bearer {ADMIN_TOKEN}");
    let signer_auth = format!("Bearer {SIGNER_TOKEN}");
    let admin_hdrs = [("Authorization", admin_auth.as_str())];

    // Health check sanity on the live spawned `rvisor-infra-api` process.
    let health = raw_http_request(api_addr, "GET", "/healthz", &[], "");
    assert_eq!(health.status, 200, "healthz body={}", health.body);

    // Seed Tenant 10 with a real issued tenant API key (to prove tenant RBAC rejections too).
    let t_resp = raw_http_request(
        internal_api_addr,
        "POST",
        "/internal/v1/tenants",
        &admin_hdrs,
        r#"{"tenant_id":10,"name":"tenant-live-e2e","issue_key":true}"#,
    );
    assert_eq!(t_resp.status, 201, "create tenant body={}", t_resp.body);
    let tenant_key = extract_json_str(&t_resp.body, "api_key").expect("issued tenant api_key");
    let tenant_auth = format!("Bearer {tenant_key}");

    // Seed Custom Domain `live.custom.example` -> starts in PendingOwnership.
    let dom_resp = raw_http_request(
        api_addr,
        "POST",
        "/v1/ingress/domains",
        &admin_hdrs,
        r#"{"tenant_id":10,"hostname":"live.custom.example"}"#,
    );
    assert_eq!(
        dom_resp.status, 201,
        "register domain body={}",
        dom_resp.body
    );
    let txt_token = extract_json_str(&dom_resp.body, "txt_token").expect("domain txt_token");

    let create_live_sandbox = |addr: SocketAddr, hdrs: &[(&str, &str)]| -> String {
        let resp = raw_http_request(
            addr,
            "POST",
            "/v1/sandboxes",
            hdrs,
            r#"{"tenant_id":10,"wait":false}"#,
        );
        assert_eq!(resp.status, 201, "create sandbox body={}", resp.body);
        extract_json_str(&resp.body, "job_id").expect("created sandbox job_id")
    };
    let r10_id = create_live_sandbox(api_addr, &admin_hdrs);
    let r11_id = create_live_sandbox(api_addr, &admin_hdrs);
    let r12_id = create_live_sandbox(api_addr, &admin_hdrs);

    // Pre-stage a route on `live.custom.example` BEFORE DNS TXT verification.
    let route_v1 = format!(
        r#"{{
        "tenant_id": 10,
        "hostname": "live.custom.example",
        "exposure_mode": "dedicated_url",
        "target": {{
            "kind": "replica_pool",
            "service_id": "svc-live-custom",
            "tenant_id": 10,
            "network_id": 100,
            "balancing_policy": {{ "kind": "bounded_consistent_hash", "key": "default", "load_bound": 125 }},
            "scale_from_zero": false,
            "drain_timeout_ms": 5000,
            "replicas": [
                {{ "job_id": "{r10_id}", "endpoint": "127.0.0.1:28010", "state": "ready", "reported_load_score": 10 }},
                {{ "job_id": "{r11_id}", "endpoint": "127.0.0.1:28011", "state": "ready", "reported_load_score": 50 }}
            ]
        }}
    }}"#
    );
    let r1_resp = raw_http_request(
        api_addr,
        "POST",
        "/v1/ingress/routes",
        &admin_hdrs,
        &route_v1,
    );
    assert_eq!(r1_resp.status, 201, "upsert route v1 body={}", r1_resp.body);

    // Construct real `ApiIngressDirectory` pointing at the live `rvisor-infra-api` internal listener!
    let api_client_cfg = ApiClientConfig::new(internal_api_addr)
        .with_bearer_token(ADMIN_TOKEN)
        .with_ingress_signer_token(SIGNER_TOKEN);
    let api_dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_client_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(5)),
    ));

    // =========================================================================
    // Endpoint 1: `GET /internal/v1/ingress/lookup` + Live `ServicePool` Reconciliation
    // =========================================================================

    // Unverified custom domain MUST fail closed with CustomDomainUnverified!
    assert_eq!(
        api_dir.resolve_hostname("live.custom.example").err(),
        Some(IngressResolveError::CustomDomainUnverified)
    );
    // Reserved platform control domain MUST fail closed with ReservedPlatformDomain!
    assert_eq!(
        api_dir.resolve_hostname("api.apps.rvisor.local").err(),
        Some(IngressResolveError::ReservedPlatformDomain)
    );
    // Dedicated ingress_signer_token MUST be rejected (403) on /internal/v1/ingress/lookup!
    let signer_only_dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(internal_api_addr).with_bearer_token(SIGNER_TOKEN),
    ));
    assert!(matches!(
        signer_only_dir.lookup_raw("live.custom.example"),
        Err(ApiClientError::ApiError { status: 403, .. })
    ));

    // Now verify `live.custom.example` via Admin DNS TXT attestation!
    let ver_resp = raw_http_request(
        internal_api_addr,
        "POST",
        "/internal/v1/ingress/domains/live.custom.example/verify",
        &admin_hdrs,
        &format!(r#"{{"txt_token":"{txt_token}"}}"#),
    );
    assert_eq!(ver_resp.status, 200, "verify domain body={}", ver_resp.body);

    api_dir.invalidate_hostname("live.custom.example");
    let resolved_v1 = api_dir
        .resolve_hostname("LIVE.CUSTOM.EXAMPLE.")
        .expect("verified custom domain resolves live from rvisor-infra-api");
    assert!(resolved_v1.is_custom_domain);
    assert_eq!(resolved_v1.exposure, ExposureMode::DedicatedUrl);
    assert_eq!(resolved_v1.service_id, "svc-live-custom");
    assert_eq!(
        resolved_v1.pool.policy(),
        BalancingPolicy::BoundedConsistentHash {
            key_source: HashKeySource::ClientAddr,
            load_bound_pct: 125,
        }
    );
    assert_eq!(resolved_v1.pool.eligible_replica_count(), 2);

    // Acquire an active `InFlightLease` on whichever replica is selected, then transition it to
    // `draining` via live `POST /v1/ingress/routes` and prove in-place `ServicePool` reconciliation
    // preserves the active `InFlightLease` counter!
    let req_ctx = RequestContext::from_client_addr("198.51.100.5:41234".parse().unwrap());
    let active_lease = resolved_v1
        .pool
        .acquire_replica(&req_ctx)
        .expect("acquire replica from live pool");
    let draining_job = active_lease.replica_id();
    let (r10_state, r11_state) = if draining_job.to_string() == r10_id {
        ("draining", "ready")
    } else {
        ("ready", "draining")
    };
    let route_v2 = format!(
        r#"{{
            "tenant_id": 10,
            "hostname": "live.custom.example",
            "exposure_mode": "dedicated_url",
            "target": {{
                "kind": "replica_pool",
                "service_id": "svc-live-custom",
                "tenant_id": 10,
                "network_id": 100,
                "balancing_policy": "least_in_flight",
                "scale_from_zero": false,
                "drain_timeout_ms": 5000,
                "replicas": [
                    {{ "job_id": "{r10_id}", "endpoint": "127.0.0.1:28010", "state": "{r10_state}", "reported_load_score": 10 }},
                    {{ "job_id": "{r11_id}", "endpoint": "127.0.0.1:28011", "state": "{r11_state}", "reported_load_score": 20 }},
                    {{ "job_id": "{r12_id}", "endpoint": "127.0.0.1:28012", "state": "ready", "reported_load_score": 5 }}
                ]
            }}
        }}"#
    );
    let r2_resp = raw_http_request(
        api_addr,
        "POST",
        "/v1/ingress/routes",
        &admin_hdrs,
        &route_v2,
    );
    assert_eq!(r2_resp.status, 201, "upsert route v2 body={}", r2_resp.body);

    api_dir.invalidate_hostname("live.custom.example");
    let resolved_v2 = api_dir
        .resolve_hostname("live.custom.example")
        .expect("re-resolve updated route");
    assert!(
        Arc::ptr_eq(&resolved_v1.pool, &resolved_v2.pool),
        "live reconciliation must preserve exact Arc<ServicePool>"
    );
    assert_eq!(resolved_v2.pool.eligible_replica_count(), 2);
    let snap = resolved_v2.pool.replica_snapshot();
    let drained_entry = snap
        .iter()
        .find(|(id, _, _)| *id == draining_job)
        .expect("draining replica still present");
    assert_eq!(
        drained_entry.1, 1,
        "in-flight lease counter must be preserved across live API reconciliation"
    );
    assert!(matches!(drained_entry.2, ReplicaState::Draining { .. }));
    drop(active_lease);

    // =========================================================================
    // Endpoint 2: `GET /internal/v1/ingress/acme/{host}/{token}` via live AcmeHttp01Server
    // =========================================================================

    let acme_set = raw_http_request(
        api_addr,
        "PUT",
        "/v1/ingress/acme/live.custom.example/tok_live_e2e_01",
        &admin_hdrs,
        r#"{"key_authorization":"tok_live_e2e_01.live_api_thumbprint_99"}"#,
    );
    assert_eq!(acme_set.status, 200, "set acme body={}", acme_set.body);

    let mut acme_srv = AcmeHttp01Server::start_with_lookup(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&api_dir) as Arc<dyn AcmeChallengeLookup>,
    )
    .expect("start AcmeHttp01Server");
    let acme_addr = acme_srv.local_addr();

    let send_acme = |host_hdr: &str, path: &str| -> String {
        let mut s = TcpStream::connect(acme_addr).expect("connect acme server");
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };

    let acme_ok = send_acme(
        "LIVE.CUSTOM.EXAMPLE:80",
        "/.well-known/acme-challenge/tok_live_e2e_01",
    );
    assert!(
        acme_ok.starts_with("HTTP/1.1 200 OK\r\n")
            && acme_ok.ends_with("\r\n\r\ntok_live_e2e_01.live_api_thumbprint_99"),
        "unexpected ACME 200 response: {acme_ok}"
    );
    let acme_miss = send_acme(
        "live.custom.example",
        "/.well-known/acme-challenge/nonexistent_tok",
    );
    assert!(
        acme_miss.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "unexpected ACME 404 response: {acme_miss}"
    );
    acme_srv.shutdown();

    // =========================================================================
    // Endpoint 3: `GET /internal/v1/aliases` wired into real Switch DNS Proxy!
    // =========================================================================

    let create = || {
        let resp = raw_http_request(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[("Authorization", &tenant_auth)],
            "{}",
        );
        assert_eq!(resp.status, 201, "{}", resp.body);
        extract_json_str(&resp.body, "job_id")
            .unwrap()
            .parse::<JobId>()
            .unwrap()
    };
    let target_alias_job = create();
    let other_job = create();
    let alias_network = target_alias_job.private_network_id().unwrap();
    let alias_put = raw_http_request(
        api_addr,
        "PUT",
        "/v1/aliases/db-primary",
        &admin_hdrs,
        &format!(r#"{{"job_id":"{target_alias_job}"}}"#),
    );
    assert_eq!(alias_put.status, 200, "put alias body={}", alias_put.body);

    // Direct `ApiIngressDirectory::lookup_alias` check against live `rvisor-infra-api`.
    assert_eq!(
        api_dir.lookup_alias(alias_network, "db-primary").unwrap(),
        Some(target_alias_job)
    );
    assert_eq!(
        api_dir
            .lookup_alias(alias_network, "no-such-alias")
            .unwrap(),
        None
    );

    // Wire `ApiIngressDirectory` directly into a real `rvisor-worker-switch::Switch` DNS proxy
    // and verify a real IPv6 UDP/53 `AAAA` query resolves `db-primary.rvisor.internal`!
    let live_alias_adapter = Arc::new(LiveApiSwitchAliasDirectory {
        api_dir: Arc::clone(&api_dir),
    });
    let sw_dns_transport = Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind dns switch"),
    );
    let sw_dns = Switch::new(
        SwitchConfig::new(501, 1, [0x11u8; 32], [0x22u8; 32]),
        sw_dns_transport,
        Arc::new(InMemoryLocationDirectory::new()),
        live_alias_adapter,
        Arc::new(MockUpstreamResolver::new()),
        Arc::new(ManualClock::new(1_000)),
        None,
    )
    .expect("spawn DNS switch");

    let register = |job: JobId| {
        let (nic, warden) = InMemoryNicPort::pair(64);
        let ip = sw_dns
            .register_sandbox(SandboxRegistration {
                job_id: job,
                tenant_id: 10,
                network_id: job.private_network_id().unwrap(),
                epoch: PlacementEpoch(1),
                lease_deadline_ms: 100_000,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(nic),
                imported_state: None,
            })
            .expect("register sandbox on DNS switch");
        (ip, warden)
    };
    let (target_ip, target_nic) = register(target_alias_job);
    let (other_ip, other_nic) = register(other_job);
    let query = |ip, nic: &rvisor_worker_switch::WardenNicHandle, id, name| {
        let wire = build_dns_query(id, name, DNS_TYPE_AAAA);
        let packet = build_ipv6_udp_packet(ip, sw_dns.address_config().dns_ipv6, 53001, 53, &wire);
        nic.tx_send(NicFrame::new_ip(packet)).unwrap();
        let mut rx = Vec::new();
        poll_until(&[&sw_dns], Duration::from_secs(3), || {
            nic.rx_recv_batch(&mut rx, 8);
            !rx.is_empty()
        });
        let parsed = parse_ip_packet(&rx[0].payload).expect("valid IPv6 DNS reply");
        let TransportMeta::Udp {
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        else {
            panic!("expected UDP DNS reply");
        };
        let msg = DnsMessage::parse(&rx[0].payload[payload_offset..payload_offset + payload_len])
            .unwrap();
        assert_eq!(msg.id, id);
        msg
    };
    let names_the_target = |answer: DnsMessage| {
        assert_eq!(answer.flags & 0x000F, RCODE_NOERROR);
        assert_eq!(answer.answers.len(), 1);
        assert_eq!(answer.answers[0].rtype, DNS_TYPE_AAAA);
        assert_eq!(
            answer.answers[0].rdata.as_slice(),
            sw_dns
                .address_config()
                .sandbox_ipv6(target_alias_job)
                .octets()
        );
    };
    let name = "db-primary.rvisor.internal";
    names_the_target(query(target_ip, &target_nic, 0xBEEF, name));
    for (ip, nic, name) in [
        (other_ip, &other_nic, name),
        (target_ip, &target_nic, "missing.rvisor.internal"),
        (other_ip, &other_nic, "db-mesh.rvisor.internal"),
    ] {
        let miss = query(ip, nic, 0xCAFE, name);
        assert_eq!(miss.flags & 0x000F, RCODE_NXDOMAIN);
    }

    // A name one sandbox uses for another lives on a mesh both hold.
    let mesh_id = MESH_ID_BIT | 7;
    let mesh_put = raw_http_request(
        internal_api_addr,
        "PUT",
        "/internal/v1/aliases/db-mesh",
        &admin_hdrs,
        &format!(r#"{{"job_id":"{target_alias_job}","network_id":{mesh_id}}}"#),
    );
    assert_eq!(
        mesh_put.status, 200,
        "put mesh alias body={}",
        mesh_put.body
    );
    assert_eq!(
        api_dir.lookup_alias(mesh_id, "db-mesh").unwrap(),
        Some(target_alias_job)
    );
    let mesh = MeshSet::new(&[mesh_id]).unwrap();
    for job in [target_alias_job, other_job] {
        sw_dns.set_mesh_memberships(job, 0, mesh).unwrap();
    }
    names_the_target(query(
        other_ip,
        &other_nic,
        0xF00D,
        "db-mesh.rvisor.internal",
    ));
    assert_eq!(
        query(other_ip, &other_nic, 0xCAFE, name).flags & 0x000F,
        RCODE_NXDOMAIN,
        "a mesh does not open the target's home network"
    );

    // =========================================================================
    // Endpoint 4: `POST /internal/v1/ingress/wakeup` + ScaleFromZeroCoordinator
    // =========================================================================

    let cold_backend = LiveMockProxyV2Backend::start("LIVE_API_WAKEUP_OK");
    let cold_backend_addr = cold_backend.addr;

    // Seed a cold `scale_from_zero: true` replica-pool route with ZERO replicas on live API.
    let cold_route_empty = r#"{
        "tenant_id": 10,
        "hostname": "cold-e2e.apps.rvisor.local",
        "exposure_mode": "shared_proxy",
        "target": {
            "kind": "replica_pool",
            "service_id": "svc-cold-e2e",
            "tenant_id": 10,
            "network_id": 100,
            "balancing_policy": "least_in_flight",
            "scale_from_zero": true,
            "drain_timeout_ms": 5000,
            "replicas": []
        }
    }"#;
    let cold_seed = raw_http_request(
        api_addr,
        "POST",
        "/v1/ingress/routes",
        &admin_hdrs,
        cold_route_empty,
    );
    assert_eq!(
        cold_seed.status, 201,
        "seed cold route body={}",
        cold_seed.body
    );

    let wakeup = Arc::new(ApiReplicaWakeup::new(
        api_client_cfg.clone(),
        Arc::clone(&api_dir),
    ));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(5),
            max_held_connections_per_service: 16,
            max_held_connections_global: 64,
            max_held_bytes_global: 1024 * 1024,
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&api_dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start ProxyTierServer");
    let proxy_addr = proxy.local_addr();

    // Background scaler thread waits 80ms (while clients are held after the non-blocking
    // `/internal/v1/ingress/wakeup` post and the watcher is long-polling
    // `/internal/v1/ingress/version`), then registers a ready replica via `POST /v1/ingress/routes`
    // on the live `rvisor-infra-api`.
    let scaler_auth = admin_auth.clone();
    let scaler_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        let create_resp = raw_http_request(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[("Authorization", scaler_auth.as_str())],
            r#"{"tenant_id":10,"wait":false}"#,
        );
        assert_eq!(
            create_resp.status, 201,
            "create cold replica sandbox failed: {}",
            create_resp.body
        );
        let cold_job_id =
            extract_json_str(&create_resp.body, "job_id").expect("cold replica job_id");
        let warm_route = format!(
            r#"{{
                "tenant_id": 10,
                "hostname": "cold-e2e.apps.rvisor.local",
                "exposure_mode": "shared_proxy",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-cold-e2e",
                    "tenant_id": 10,
                    "network_id": 100,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        {{ "job_id": "{cold_job_id}", "endpoint": "{cold_backend_addr}", "state": "ready", "reported_load_score": 5 }}
                    ]
                }}
            }}"#
        );
        let resp = raw_http_request(
            api_addr,
            "POST",
            "/v1/ingress/routes",
            &[("Authorization", scaler_auth.as_str())],
            &warm_route,
        );
        assert_eq!(resp.status, 201, "warm route update failed: {}", resp.body);
    });

    // Launch 2 concurrent real TLS ClientHellos against the cold service!
    let client_handles: Vec<_> = (0..2)
        .map(|_| {
            thread::spawn(move || {
                let mut stream = TcpStream::connect(proxy_addr).expect("connect proxy");
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let hello = build_tls_client_hello("cold-e2e.apps.rvisor.local", 1800, 0);
                stream.write_all(&hello).expect("write ClientHello");
                let mut reply = Vec::new();
                let _ = stream.read_to_end(&mut reply);
                reply
            })
        })
        .collect();

    for h in client_handles {
        let reply = h.join().unwrap();
        assert_eq!(reply, b"LIVE_API_WAKEUP_OK");
    }
    scaler_thread.join().unwrap();
    assert_eq!(cold_backend.hits(), 2);
    let _ = proxy.begin_node_drain(Duration::from_secs(2));

    // =========================================================================
    // Endpoint 5: `POST /internal/v1/ingress/certs/fetch` +
    //             `POST /internal/v1/ingress/sign` + Real `ring` TLS 1.3 Verify
    // =========================================================================

    let rng = SystemRandom::new();

    // Generate REAL ECDSA P-256 keypair (custom domain) and Ed25519 keypair (platform wildcard).
    let p256_pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).expect("gen p256");
    let p256_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, p256_pkcs8.as_ref(), &rng)
            .expect("parse p256");
    let p256_pub_bytes = p256_kp.public_key().as_ref().to_vec();
    let p256_key_b64 = base64_encode(p256_pkcs8.as_ref());

    let ed25519_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("gen ed25519");
    let ed25519_kp = Ed25519KeyPair::from_pkcs8(ed25519_pkcs8.as_ref()).expect("parse ed25519");
    let ed25519_pub_bytes = ed25519_kp.public_key().as_ref().to_vec();
    let ed25519_key_b64 = base64_encode(ed25519_pkcs8.as_ref());

    // Upload custom cert via `POST /v1/ingress/certs` and platform wildcard cert via
    // `POST /internal/v1/ingress/wildcard-certs` (server assigns opaque `cert-*` IDs).
    let store_p256 = raw_http_request(
        api_addr,
        "POST",
        "/v1/ingress/certs",
        &admin_hdrs,
        &format!(
            r#"{{
                "tenant_id": 10,
                "hostname": "live.custom.example",
                "cert_chain_pem": "-----BEGIN CERTIFICATE-----\nP256CUSTOM\n-----END CERTIFICATE-----\n",
                "private_key": "{p256_key_b64}"
            }}"#
        ),
    );
    assert_eq!(
        store_p256.status, 201,
        "store p256 cert: {}",
        store_p256.body
    );
    let p256_cert_id_str =
        extract_json_str(&store_p256.body, "cert_id").expect("p256 opaque cert_id");
    let p256_cert_id = rvisor_common::id::parse_opaque_id_u64(
        rvisor_common::id::ID_PREFIX_CERT,
        &p256_cert_id_str,
    )
    .expect("parse p256 cert_id");

    let store_ed25519 = raw_http_request(
        internal_api_addr,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        &admin_hdrs,
        &format!(
            r#"{{
                "cert_chain_pem": "-----BEGIN CERTIFICATE-----\nED25519WILDCARD\n-----END CERTIFICATE-----\n",
                "private_key": "{ed25519_key_b64}"
            }}"#
        ),
    );
    assert_eq!(
        store_ed25519.status, 201,
        "store wildcard cert: {}",
        store_ed25519.body
    );
    let ed_cert_id_str =
        extract_json_str(&store_ed25519.body, "cert_id").expect("wildcard opaque cert_id");
    let ed_cert_id =
        rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CERT, &ed_cert_id_str)
            .expect("parse wildcard cert_id");

    // 5a. Live `HttpCertFetchClient` against spawned `rvisor-infra-api`:
    // Wrong token -> 401; Tenant API key -> 403!
    let bad_tok_fetcher = HttpCertFetchClient::new(
        ApiClientConfig::new(internal_api_addr).with_ingress_signer_token("wrong-signer-tok"),
    );
    assert!(matches!(
        bad_tok_fetcher.fetch_cert("live.custom.example", 10, p256_cert_id),
        Err(ApiClientError::ApiError { status: 401, .. })
    ));

    let tenant_tok_fetcher = HttpCertFetchClient::new(
        ApiClientConfig::new(internal_api_addr).with_ingress_signer_token(&tenant_key),
    );
    assert!(matches!(
        tenant_tok_fetcher.fetch_cert("live.custom.example", 10, p256_cert_id),
        Err(ApiClientError::ApiError { status: 403, .. })
    ));

    // Authorized fetch using ONLY `--ingress-signer-token` (no admin token!):
    let live_cert_fetcher = Arc::new(HttpCertFetchClient::new(
        ApiClientConfig::new(internal_api_addr).with_ingress_signer_token(SIGNER_TOKEN),
    ));

    // Passing `cert_id: 0` verifies `HttpCertFetchClient` honors the server-returned `cert_id`!
    let fetched_p256 = live_cert_fetcher
        .fetch_cert("LIVE.CUSTOM.EXAMPLE.", 10, 0)
        .expect("fetch P-256 cert from live rvisor-infra-api");
    assert_eq!(fetched_p256.hostname, "live.custom.example");
    assert_eq!(fetched_p256.tenant_id, 10);
    assert_eq!(fetched_p256.cert_id, p256_cert_id);
    assert!(fetched_p256.cert_chain_pem.contains("P256CUSTOM"));
    assert_eq!(fetched_p256.private_key_bytes(), p256_key_b64.as_bytes());
    let dbg_p256 = format!("{fetched_p256:?}");
    assert!(dbg_p256.contains("REDACTED"));
    assert!(!dbg_p256.contains(&p256_key_b64));

    // Wildcard cert fetch honors server-returned `tenant_id == 0` (`PLATFORM_WILDCARD_TENANT_ID`)!
    let fetched_ed = live_cert_fetcher
        .fetch_cert("cold-e2e.apps.rvisor.local", 10, ed_cert_id)
        .expect("fetch Ed25519 wildcard cert from live rvisor-infra-api");
    assert_eq!(fetched_ed.tenant_id, 0);
    assert_eq!(fetched_ed.cert_id, ed_cert_id);
    assert_eq!(fetched_ed.private_key_bytes(), ed25519_key_b64.as_bytes());

    // 5b. Live `rvisor-infra-api` `POST /internal/v1/ingress/sign` auth & RFC 8446 prefix enforcement:
    let valid_sha256_payload = build_tls13_server_cert_verify_payload(&[0x5A; 32]).unwrap();
    let valid_sha256_b64 = base64_encode(&valid_sha256_payload);
    let valid_sign_body = format!(
        r#"{{"hostname":"live.custom.example","tenant_id":10,"cert_id":{p256_cert_id},"scheme":"ecdsa_p256_sha256","payload_b64":"{valid_sha256_b64}"}}"#
    );

    // Wrong token -> 401 Unauthorized on live rvisor-infra-api.
    let live_sign_401 = raw_http_request(
        internal_api_addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[("Authorization", "Bearer bad-token")],
        &valid_sign_body,
    );
    assert_eq!(live_sign_401.status, 401, "body={}", live_sign_401.body);

    // Tenant API key -> 403 Forbidden on live rvisor-infra-api.
    let live_sign_403 = raw_http_request(
        internal_api_addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[("Authorization", tenant_auth.as_str())],
        &valid_sign_body,
    );
    assert_eq!(live_sign_403.status, 403, "body={}", live_sign_403.body);

    // Forged non-TLS-1.3 prefix -> 400 Bad Request (`invalid_signing_payload`) on live rvisor-infra-api!
    let mut forged_client_ctx = Vec::with_capacity(130);
    forged_client_ctx.extend_from_slice(&[0x20; 64]);
    forged_client_ctx.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
    forged_client_ctx.extend_from_slice(&[0x99; 32]);
    let forged_b64 = base64_encode(&forged_client_ctx);
    let live_sign_400 = raw_http_request(
        internal_api_addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[("Authorization", signer_auth.as_str())],
        &format!(
            r#"{{"hostname":"live.custom.example","tenant_id":10,"cert_id":{p256_cert_id},"scheme":"ecdsa_p256_sha256","payload_b64":"{forged_b64}"}}"#
        ),
    );
    assert_eq!(live_sign_400.status, 400, "body={}", live_sign_400.body);
    assert_eq!(
        extract_json_str(&live_sign_400.body, "error").as_deref(),
        Some("invalid_signing_payload")
    );

    // Valid token + valid RFC 8446 prefix: the standalone binary signs in-process with `ring`.
    let live_sign_200 = raw_http_request(
        internal_api_addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[("Authorization", signer_auth.as_str())],
        &valid_sign_body,
    );
    assert_eq!(live_sign_200.status, 200, "body={}", live_sign_200.body);
    let live_sig = base64_decode(&extract_json_str(&live_sign_200.body, "signature_b64").unwrap())
        .expect("signature_b64");
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &p256_pub_bytes)
        .verify(&valid_sha256_payload, &live_sig)
        .expect("in-process API signature MUST verify");

    // 5c. End-to-End Real Cryptographic TLS 1.3 `CertificateVerify` Signing via
    //     `AsyncRemoteSignerPool` + `HttpRemoteSignBackend` + Live Key Fetch from `rvisor-infra-api`
    //     + Cryptographic Verification via `ring::signature::UnparsedPublicKey`!
    let sign_sidecar =
        LiveCryptoSignSidecar::start(SIGNER_TOKEN.to_owned(), Arc::clone(&live_cert_fetcher));

    let signer_http_cfg =
        ApiClientConfig::new(sign_sidecar.addr).with_ingress_signer_token(SIGNER_TOKEN);
    let mut signer_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 2,
            max_queue_depth: 16,
            per_tenant_rate_per_sec: 100.0,
            per_tenant_burst: 16,
        },
        Arc::new(HttpRemoteSignBackend::new(signer_http_cfg)) as Arc<dyn RemoteSignBackend>,
    )
    .expect("start AsyncRemoteSignerPool");

    // Local defense-in-depth rejects forged non-TLS-1.3 prefix before hitting the wire.
    assert!(matches!(
        signer_pool.submit(SignRequest {
            hostname: "live.custom.example".into(),
            tenant_id: 10,
            cert_id: p256_cert_id,
            scheme: RemoteSignScheme::EcdsaP256Sha256,
            payload: forged_client_ctx.clone(),
        }),
        Err(SignPoolError::InvalidTls13ContextPrefix { .. })
    ));

    // Real ECDSA P-256 TLS 1.3 CertificateVerify signature over HTTP -> verified with `ring`!
    let p256_payload = build_tls13_server_cert_verify_payload(&[0x3C; 32]).unwrap();
    let p256_ticket = signer_pool
        .submit(SignRequest {
            hostname: "live.custom.example".into(),
            tenant_id: 10,
            cert_id: p256_cert_id,
            scheme: RemoteSignScheme::EcdsaP256Sha256,
            payload: p256_payload.clone(),
        })
        .expect("submit P-256 sign");
    let p256_sig = p256_ticket
        .recv_timeout(Duration::from_secs(5))
        .expect("receive P-256 signature");
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &p256_pub_bytes)
        .verify(&p256_payload, &p256_sig)
        .expect("ECDSA P-256 TLS 1.3 CertificateVerify signature MUST verify cryptographically");

    // Real Ed25519 TLS 1.3 CertificateVerify signature (SHA-384 transcript hash) -> verified with `ring`!
    let ed_payload = build_tls13_server_cert_verify_payload(&[0x7E; 48]).unwrap();
    let ed_ticket = signer_pool
        .submit(SignRequest {
            hostname: "cold-e2e.apps.rvisor.local".into(),
            tenant_id: 10,
            cert_id: ed_cert_id,
            scheme: RemoteSignScheme::Ed25519,
            payload: ed_payload.clone(),
        })
        .expect("submit Ed25519 sign");
    let ed_sig = ed_ticket
        .recv_timeout(Duration::from_secs(5))
        .expect("receive Ed25519 signature");
    UnparsedPublicKey::new(&ED25519, &ed25519_pub_bytes)
        .verify(&ed_payload, &ed_sig)
        .expect("Ed25519 TLS 1.3 CertificateVerify signature MUST verify cryptographically");

    // Verify wrong token on signer HTTP endpoint fails with HTTP 401!
    let wrong_signer_backend = HttpRemoteSignBackend::new(
        ApiClientConfig::new(sign_sidecar.addr).with_ingress_signer_token("wrong-token"),
    );
    let err_401 = wrong_signer_backend
        .sign(&SignRequest {
            hostname: "live.custom.example".into(),
            tenant_id: 10,
            cert_id: p256_cert_id,
            scheme: RemoteSignScheme::EcdsaP256Sha256,
            payload: p256_payload,
        })
        .expect_err("wrong signer token must fail");
    assert!(
        matches!(err_401, SignPoolError::BackendFailed(ref msg) if msg.contains("HTTP 401")),
        "expected HTTP 401 failure, got {err_401:?}"
    );

    // Verify raw forged prefix hitting signer HTTP endpoint directly returns 400!
    let sidecar_400 = raw_http_request(
        sign_sidecar.addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[("Authorization", signer_auth.as_str())],
        &format!(
            r#"{{"hostname":"live.custom.example","tenant_id":10,"cert_id":{p256_cert_id},"scheme":"ecdsa_p256_sha256","payload_b64":"{forged_b64}"}}"#
        ),
    );
    assert_eq!(sidecar_400.status, 400, "body={}", sidecar_400.body);

    // Final fail-closed check: revoking `live.custom.example` on the live `rvisor-infra-api`
    // immediately blocks lookup (`CustomDomainRevoked`), ACME lookup (`None`), and cert fetch (`403`)!
    let revoke_resp = raw_http_request(
        api_addr,
        "POST",
        "/v1/ingress/domains/live.custom.example/revoke",
        &admin_hdrs,
        "{}",
    );
    assert_eq!(revoke_resp.status, 200, "revoke body={}", revoke_resp.body);
    api_dir.invalidate_hostname("live.custom.example");
    assert_eq!(
        api_dir.resolve_hostname("live.custom.example").err(),
        Some(IngressResolveError::CustomDomainRevoked)
    );
    assert_eq!(
        api_dir
            .lookup_acme_http01("live.custom.example", "tok_live_e2e_01")
            .unwrap(),
        None
    );
    assert!(matches!(
        live_cert_fetcher.fetch_cert("live.custom.example", 10, p256_cert_id),
        Err(ApiClientError::ApiError { status: 403, ref code, .. }) if code == "domain_revoked"
    ));

    signer_pool.shutdown();
    drop(sign_sidecar);
    drop(api_child);
}
