//! Self-contained deterministic seeded chaos runner for `rvisor-infra-data`.
//!
//! Boots a real 3-node mTLS-authenticated, disk-backed `RaftNode<DataRaftStateMachine>` +
//! [`FaultInjectingDataLog`] + [`SkewedClock`] + [`DataService`] + [`DataServer`] cluster wired
//! through [`ChaosNetworkProxy`], drives mixed billing `DictDebit` + per-tenant `DataGrant`
//! workloads under seeded faults, heals the cluster, and strictly audits all three invariants:
//!
//! 1. **Zero double-debit in `DictDebit`** (exact idempotent deduplication across failover & fsync errors).
//! 2. **Zero lost committed writes** (every acknowledged `DictPut` and `CounterAdd` survives).
//! 3. **Zero cross-tenant visibility** (strict `DataGrant` & reserved namespace isolation).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_log::raft::{
    BoundRaftNode, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrant, DataGrantEntry, JobId,
    PlacementEpoch,
};

use crate::auth::{BILLING_QUOTAS_DICT_NAME, CONTROL_NAMESPACE};
use crate::client::DataClient;
use crate::error::DataError;
use crate::proto::{
    CreateOrOpenReq, DICT_DEBIT_FLAG_CREATE_IF_MISSING, DICT_DEBIT_FLAG_SATURATING, DictDebitItem,
    DictDebitStatus, ObjectKind, QuotaAccountValue,
};
use crate::raft_log::{DataRaftStateMachine, RaftDataLog};
use crate::server::{BoundAddress, DataServer, DataServerHandle};
use crate::service::{DataService, DataServiceConfig};
use crate::tls::{DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD};
use crate::util::{Clock, SystemClock};

use super::clock::SkewedClock;
use super::faults::{ChaosFaultConfig, FaultController, FaultEvent, FaultKind};
use super::log::FaultInjectingDataLog;
use super::network::ChaosNetworkProxy;
use super::rng::ChaosRng;

const TRUST_DOMAIN: &str = "rvisor.chaos";
const REGION: &str = "us-west";
const AUDIENCE: &str = "rvisor.chaos/data";
const GRANT_TTL_MS: u64 = 3_600_000;
const INITIAL_TENANT_BALANCE: i64 = 100_000;
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(4);
const LEADER_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Configuration for a single deterministic seeded chaos run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChaosRunConfig {
    pub seed: u64,
    pub steps: usize,
    pub tenants: usize,
    pub faults: ChaosFaultConfig,
}

impl ChaosRunConfig {
    /// Construct the standard balanced chaos configuration for `seed`.
    pub fn for_seed(seed: u64) -> Self {
        Self {
            seed,
            steps: 24,
            tenants: 3,
            faults: ChaosFaultConfig::default(),
        }
    }
}

/// Summary metrics and fault audit trail returned by [`run_seeded_chaos`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChaosRunReport {
    pub seed: u64,
    pub steps_executed: usize,
    pub committed_writes: usize,
    pub ambiguous_writes: usize,
    pub total_debits_applied: u64,
    pub deduplicated_retries: u64,
    pub leader_kills: usize,
    pub asymmetric_partitions: usize,
    pub packets_dropped: u64,
    pub packets_reordered: u64,
    pub clock_skews_applied: usize,
    pub disk_enospc_injected: u64,
    pub disk_fsync_errors_injected: u64,
    pub tenants_verified: usize,
    pub fault_log: Vec<FaultEvent>,
}

/// RAII temporary directory under `std::env::temp_dir()` keyed by PID + atomic counter.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(seed: u64) -> Result<Self, DataError> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("rvisor-data-chaos-{pid}-{seed}-{seq}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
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

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn tcp_addr(bound: &BoundAddress) -> Result<SocketAddr, DataError> {
    match bound {
        BoundAddress::Tcp(sa) => Ok(*sa),
        #[cfg(unix)]
        BoundAddress::Unix(p) => Err(DataError::InternalError(format!(
            "expected TCP bound address, got unix {}",
            p.display()
        ))),
    }
}

fn make_server_cfg(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
) -> Result<Arc<ServerConfig>, DataError> {
    let svid = SvidId::from_role(TRUST_DOMAIN, role)
        .map_err(|e| DataError::InternalError(format!("server SVID: {e}")))?;
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .map_err(|e| DataError::InternalError(format!("issue server leaf: {e}")))?;
    let resolver = Arc::new(
        RotatingSvidStore::new(&leaf)
            .map_err(|e| DataError::InternalError(format!("server resolver: {e}")))?,
    );
    build_mtls_server_config(
        resolver,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, DEFAULT_DATA_CLIENT_ROLES),
    )
    .map_err(|e| DataError::InternalError(format!("build_mtls_server_config: {e}")))
}

fn make_client_cfg(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
) -> Result<Arc<ClientConfig>, DataError> {
    let svid = SvidId::from_role(TRUST_DOMAIN, role)
        .map_err(|e| DataError::InternalError(format!("client SVID: {e}")))?;
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .map_err(|e| DataError::InternalError(format!("issue client leaf: {e}")))?;
    let resolver = Arc::new(
        RotatingSvidStore::new(&leaf)
            .map_err(|e| DataError::InternalError(format!("client resolver: {e}")))?,
    );
    build_mtls_client_config(
        resolver,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    )
    .map_err(|e| DataError::InternalError(format!("build_mtls_client_config: {e}")))
}

struct ChaosReplica {
    node_id: NodeId,
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    fault_log: Arc<FaultInjectingDataLog<RaftDataLog<RaftNode<DataRaftStateMachine>>>>,
    clock: Arc<SkewedClock>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
    raft_addr: SocketAddr,
}

struct ChaosCluster {
    temp_dir: TempDirGuard,
    authority: TwoLoopAuthority,
    issuer: DataGrantIssuer,
    faults: Arc<FaultController>,
    proxy: ChaosNetworkProxy,
    replicas: HashMap<NodeId, ChaosReplica>,
    api_cfg: Arc<ClientConfig>,
    scheduler_cfg: Arc<ClientConfig>,
}

impl ChaosCluster {
    fn start(seed: u64, faults: Arc<FaultController>) -> Result<Self, DataError> {
        let temp_dir = TempDirGuard::new(seed)?;
        let authority = TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .map_err(|e| DataError::InternalError(format!("TwoLoopAuthority::new: {e}")))?;
        let keypair = DataGrantKeyPair::generate(7)
            .map_err(|e| DataError::InternalError(format!("DataGrantKeyPair::generate: {e}")))?;
        let issuer = DataGrantIssuer::new(keypair);

        let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION, "chaos-api"))?;
        let scheduler_cfg =
            make_client_cfg(&authority, &SvidRole::scheduler(REGION, "chaos-sched"))?;

        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds = Vec::with_capacity(3);
        let mut real_raft_addrs = Vec::with_capacity(3);
        for &id in &ids {
            let bound = BoundRaftNode::<DataRaftStateMachine>::bind_ephemeral()
                .map_err(|e| DataError::Io(format!("bind ephemeral raft port: {e}")))?;
            real_raft_addrs.push((id, bound.addr));
            bounds.push(bound);
        }

        let proxy = ChaosNetworkProxy::start(&real_raft_addrs, Arc::clone(&faults))?;

        let mut replicas = HashMap::new();
        let mut peer_client_addrs: HashMap<NodeId, String> = HashMap::new();

        for (id, bound) in ids.into_iter().zip(bounds) {
            let replica = Self::spawn_replica(
                id,
                bound,
                temp_dir.path(),
                &authority,
                &issuer,
                &faults,
                &proxy,
            )?;
            peer_client_addrs.insert(id, replica.client_addr.to_string());
            replicas.insert(id, replica);
        }

        for rep in replicas.values() {
            for (&pid, addr) in &peer_client_addrs {
                rep.raft_log.set_peer_addr(pid, addr.clone());
            }
        }

        Ok(Self {
            temp_dir,
            authority,
            issuer,
            faults,
            proxy,
            replicas,
            api_cfg,
            scheduler_cfg,
        })
    }

    fn spawn_replica(
        id: NodeId,
        bound: BoundRaftNode<DataRaftStateMachine>,
        base_dir: &Path,
        authority: &TwoLoopAuthority,
        issuer: &DataGrantIssuer,
        faults: &Arc<FaultController>,
        proxy: &ChaosNetworkProxy,
    ) -> Result<ChaosReplica, DataError> {
        let raft_addr = bound.addr;
        let state_dir = Some(base_dir.join(format!("node-{id}")));
        let cluster_cfg = proxy.cluster_config_for(id);
        let mut rcfg = RaftConfig::new(id, cluster_cfg, WalDurability::WriteOnly, state_dir);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = 250;
        rcfg.election_timeout_max_ms = 500;
        rcfg.check_quorum_timeout_ms = 1_500;
        rcfg.default_timeout = Duration::from_secs(3);
        let proposal_timeout = rcfg.default_timeout;

        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                .map_err(|e| DataError::InternalError(format!("spawn RaftNode {id}: {e}")))?,
        );
        let raft_log = Arc::new(
            RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(proposal_timeout),
        );
        let fault_log = Arc::new(FaultInjectingDataLog::new(
            Arc::clone(&raft_log),
            id,
            Arc::clone(faults),
        ));
        let clock = Arc::new(SkewedClock::new(Arc::new(SystemClock::new()), 0));
        let svc_cfg = DataServiceConfig {
            region_name: REGION.into(),
            region_id: 1,
            raft_compact_bytes: 0,
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(DataService::open(
            svc_cfg,
            Arc::clone(&fault_log) as Arc<dyn crate::log::DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )?);
        let _ = svc.require_grants(
            DataGrantVerifier::new([issuer.active_public_key()]),
            AUDIENCE,
        );

        let srv_cfg = make_server_cfg(
            authority,
            &SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, format!("node-{id}")),
        )?;
        let server = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)?
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
        let client_addr = tcp_addr(server.bound_addr())?;

        Ok(ChaosReplica {
            node_id: id,
            raft,
            raft_log,
            fault_log,
            clock,
            server: Some(server),
            client_addr,
            raft_addr,
        })
    }

    fn wait_for_leader(&self, timeout: Duration, exclude: Option<NodeId>) -> Option<NodeId> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .replicas
                .iter()
                .filter(|&(&id, r)| {
                    Some(id) != exclude
                        && r.server.is_some()
                        && !r.raft.is_stopped()
                        && r.raft.is_leader()
                })
                .max_by_key(|(_, r)| r.raft.leader_term())
                .map(|(&id, _)| id);
            if let Some(lid) = best
                && self.replicas[&lid].raft.read_index().is_ok()
            {
                return Some(lid);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn kill_node(&mut self, id: NodeId) {
        if let Some(rep) = self.replicas.get_mut(&id) {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.kill();
        }
    }

    fn restart_node(&mut self, id: NodeId) -> Result<(), DataError> {
        self.kill_node(id);
        let old_raft_addr = self.replicas[&id].raft_addr;

        // Re-bind the node's original Raft address, falling back to a fresh ephemeral port and
        // updating the proxy target map if the OS has not released the port yet.
        let bound = {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut rebound = None;
            while Instant::now() < deadline {
                if let Ok(b) = BoundRaftNode::<DataRaftStateMachine>::bind(old_raft_addr) {
                    rebound = Some(b);
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            match rebound {
                Some(b) => b,
                None => BoundRaftNode::<DataRaftStateMachine>::bind_ephemeral()
                    .map_err(|e| DataError::Io(format!("rebind node {id}: {e}")))?,
            }
        };
        if bound.addr != old_raft_addr {
            self.proxy.update_target(id, bound.addr);
        }

        let replica = Self::spawn_replica(
            id,
            bound,
            self.temp_dir.path(),
            &self.authority,
            &self.issuer,
            &self.faults,
            &self.proxy,
        )?;
        let new_client_addr = replica.client_addr.to_string();
        for r in self.replicas.values().filter(|r| r.node_id != id) {
            r.raft_log.set_peer_addr(id, new_client_addr.clone());
            replica
                .raft_log
                .set_peer_addr(r.node_id, r.client_addr.to_string());
        }
        replica.raft_log.set_peer_addr(id, new_client_addr);
        self.replicas.insert(id, replica);
        Ok(())
    }

    fn connect_client(
        &self,
        node_id: NodeId,
        cfg: Arc<ClientConfig>,
    ) -> Result<DataClient, DataError> {
        let addr = self.replicas[&node_id].client_addr;
        let cli = DataClient::connect_tcp_tls_default_name(addr, cfg)?;
        cli.set_timeouts(Some(CLIENT_IO_TIMEOUT), Some(CLIENT_IO_TIMEOUT))?;
        Ok(cli)
    }

    fn api_client(&self, node_id: NodeId) -> Result<DataClient, DataError> {
        self.connect_client(node_id, Arc::clone(&self.api_cfg))
    }

    fn scheduler_client(&self, node_id: NodeId) -> Result<DataClient, DataError> {
        self.connect_client(node_id, Arc::clone(&self.scheduler_cfg))
    }

    fn worker_client_with_grant(
        &self,
        node_id: NodeId,
        tenant: &TenantFixture,
    ) -> Result<DataClient, DataError> {
        let mut cli = self.connect_client(node_id, Arc::clone(&tenant.worker_cfg))?;
        let handle = cli.present_grant(&tenant.signed_grant)?;
        cli.act_under_grant(Some(handle));
        Ok(cli)
    }

    fn reset_all_clock_skews(&self) {
        for rep in self.replicas.values() {
            rep.clock.set_skew_ms(0);
        }
    }
}

impl Drop for ChaosCluster {
    fn drop(&mut self) {
        self.faults.disable_all();
        for rep in self.replicas.values_mut() {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.shutdown();
        }
        self.proxy.shutdown();
    }
}

struct TenantFixture {
    namespace: String,
    account_key: Vec<u8>,
    dict_id: u64,
    counter_id: u64,
    worker_cfg: Arc<ClientConfig>,
    signed_grant: Vec<u8>,
}

#[derive(Clone, Debug)]
struct PendingDebit {
    tenant_idx: usize,
    amount: i64,
    debit_id: u128,
}

fn make_debit_item(key: &[u8], amount: i64, debit_id: u128, flags: u8) -> DictDebitItem {
    DictDebitItem {
        account_key: key.to_vec(),
        amount,
        floor: 0,
        debit_id,
        flags,
    }
}

/// Run a self-contained deterministic seeded chaos test against a 3-node mTLS + Raft
/// `rvisor-infra-data` cluster and return a full [`ChaosRunReport`].
///
/// Returns `Err(DataError::InternalError(...))` containing the seed and fault audit log if any
/// safety invariant is violated.
pub fn run_seeded_chaos(cfg: ChaosRunConfig) -> Result<ChaosRunReport, DataError> {
    let tenant_count = cfg.tenants.max(2);
    let mut rng = ChaosRng::new(cfg.seed);
    let faults = Arc::new(FaultController::new(cfg.seed, cfg.faults.clone()));
    // Keep faults off while bootstrapping the cluster and creating initial objects/grants.
    faults.set_active(false);

    let mut cluster = ChaosCluster::start(cfg.seed, Arc::clone(&faults))?;
    let mut leader_id = cluster
        .wait_for_leader(LEADER_WAIT_TIMEOUT, None)
        .ok_or_else(|| {
            DataError::InternalError(format!(
                "seed {}: initial 3-node Raft leader was not elected",
                cfg.seed
            ))
        })?;

    // 1. Bootstrap control-plane billing quota Dict and per-tenant Dict + Counter + DataGrant.
    let mut api = cluster.api_client(leader_id)?;
    let mut billing_req = CreateOrOpenReq::named(
        ObjectKind::Dict,
        CONTROL_NAMESPACE,
        BILLING_QUOTAS_DICT_NAME,
    );
    billing_req.durable_default = true;
    let billing_dict_id = api.create_or_open(&billing_req)?.object_id;

    let mut tenants = Vec::with_capacity(tenant_count);
    let mut topup_items = Vec::with_capacity(tenant_count);
    let now_ms = unix_ms();

    for i in 0..tenant_count {
        let namespace = format!("tenant-{i}");
        let account_key = format!("tenant-{i}").into_bytes();

        let mut d_req = CreateOrOpenReq::named(ObjectKind::Dict, &namespace, "kv");
        d_req.durable_default = true;
        let dict_id = api.create_or_open(&d_req)?.object_id;

        let mut c_req = CreateOrOpenReq::named(ObjectKind::Counter, &namespace, "ctr");
        c_req.durable_default = true;
        let counter_id = api.create_or_open(&c_req)?.object_id;

        let worker_id = format!("worker-t{i}");
        let worker_role = SvidRole::worker(REGION, &worker_id);
        let worker_cfg = make_client_cfg(&cluster.authority, &worker_role)?;
        let holder = SvidId::from_role(TRUST_DOMAIN, &worker_role)
            .map_err(|e| DataError::InternalError(format!("worker SVID URI: {e}")))?
            .to_spiffe_uri();

        let mut entries = vec![
            DataGrantEntry::new(
                dict_id,
                ObjectKind::Dict as u8,
                DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
            ),
            DataGrantEntry::new(
                counter_id,
                ObjectKind::Counter as u8,
                DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
            ),
        ];
        entries.sort_by_key(|e| (e.object_id, e.kind));

        let grant = DataGrant {
            kid: 7,
            job_id: JobId::new(0, (i as u64) + 1),
            incarnation: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            worker_id: (i as u64) + 100,
            not_after_unix_ms: now_ms.saturating_add(GRANT_TTL_MS),
            ephemeral_kinds: 0,
            audience: AUDIENCE.into(),
            namespace: namespace.clone(),
            holder,
            entries,
        };
        let signed_grant = cluster
            .issuer
            .issue(&grant)
            .map_err(|e| DataError::InternalError(format!("issue DataGrant: {e}")))?;

        topup_items.push(make_debit_item(
            &account_key,
            -INITIAL_TENANT_BALANCE,
            (i as u128) + 1,
            DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        ));
        tenants.push(TenantFixture {
            namespace,
            account_key,
            dict_id,
            counter_id,
            worker_cfg,
            signed_grant,
        });
    }

    let topup_resp = api.dict_debit(billing_dict_id, &topup_items, true)?;
    for outcome in &topup_resp.outcomes {
        if outcome.status != DictDebitStatus::Applied
            || outcome.new_balance != INITIAL_TENANT_BALANCE
        {
            return Err(DataError::InternalError(format!(
                "seed {}: unexpected topup outcome {outcome:?}",
                cfg.seed
            )));
        }
    }
    drop(api);

    // Ground-truth models & metrics.
    let mut next_debit_id: u128 = 1_000;
    let mut applied_debits_by_id: HashMap<u128, (usize, u64)> = HashMap::new();
    let mut pending_debits: Vec<PendingDebit> = Vec::new();
    let mut expected_dict_kv: Vec<BTreeMap<Vec<u8>, Vec<u8>>> =
        (0..tenant_count).map(|_| BTreeMap::new()).collect();
    let mut last_acked_counter: Vec<i64> = vec![0; tenant_count];
    let mut ambiguous_counter_deltas: Vec<Vec<i64>> =
        (0..tenant_count).map(|_| Vec::new()).collect();

    let mut committed_writes = 0usize;
    let mut ambiguous_writes = 0usize;
    let mut deduplicated_retries = 0u64;
    let mut leader_kills = 0usize;
    let mut asymmetric_partitions = 0usize;
    let mut clock_skews_applied = 0usize;
    let mut active_partition: Option<(NodeId, NodeId, usize)> = None;

    // Enable seeded fault injection for the workload loop.
    faults.set_active(true);

    let all_nodes: [NodeId; 3] = [1, 2, 3];

    for step in 0..cfg.steps {
        faults.set_step(step);

        // Heal any expired asymmetric partition before injecting a new one.
        if let Some((src, dst, heal_at)) = active_partition
            && step >= heal_at
        {
            faults.heal_partition(src, dst);
            active_partition = None;
        }

        // Refresh leader handle if current leader stepped down.
        if !cluster.replicas[&leader_id].raft.is_leader()
            && let Some(new_lid) = cluster.wait_for_leader(Duration::from_secs(4), None)
        {
            leader_id = new_lid;
        }

        // (a) Seeded asymmetric partition (directed `src -> dst` blocked, `dst -> src` open).
        if active_partition.is_none()
            && cfg.faults.asymmetric_partition_chance.0 > 0
            && (rng.chance(
                cfg.faults.asymmetric_partition_chance.0,
                cfg.faults.asymmetric_partition_chance.1,
            ) || (step == 1 && asymmetric_partitions == 0))
        {
            let mut pair = all_nodes;
            rng.shuffle(&mut pair);
            let (src, dst) = (pair[0], pair[1]);
            if faults.add_asymmetric_partition(src, dst) {
                asymmetric_partitions += 1;
                active_partition = Some((src, dst, step + 2));
            }
        }

        // (b) Seeded per-node clock skew adjustment.
        if cfg.faults.max_clock_skew_ms > 0 {
            let target = all_nodes[rng.gen_range(all_nodes.len())];
            if let Some(rep) = cluster.replicas.get(&target) {
                let skew = rep
                    .clock
                    .apply_random_skew(&mut rng, cfg.faults.max_clock_skew_ms);
                faults.record_event(
                    FaultKind::ClockSkew,
                    Some(target),
                    None,
                    format!("applied clock skew {skew:+} ms"),
                );
                clock_skews_applied += 1;
            }
        }

        // (c) Ensure deterministic disk ENOSPC & post-write fdatasync error coverage when enabled.
        if cfg.faults.disk_enospc_chance.0 > 0
            && step == 2
            && faults.disk_enospc_injected() == 0
            && let Some(rep) = cluster.replicas.get(&leader_id)
        {
            rep.fault_log.arm_next_enospc();
        }
        if cfg.faults.disk_fsync_error_chance.0 > 0
            && step == 4
            && faults.disk_fsync_errors_injected() == 0
            && let Some(rep) = cluster.replicas.get(&leader_id)
        {
            rep.fault_log.arm_next_fsync_error();
        }

        // (d) Execute a Billing `DictDebit` via `Scheduler` mTLS client.
        {
            let t_idx = rng.gen_range(tenant_count);
            let amount = rng.gen_i64_range(1, 50);
            let debit_id = next_debit_id;
            next_debit_id += 1;
            let item = make_debit_item(
                &tenants[t_idx].account_key,
                amount,
                debit_id,
                DICT_DEBIT_FLAG_SATURATING,
            );
            match cluster
                .scheduler_client(leader_id)
                .and_then(|mut c| c.dict_debit(billing_dict_id, &[item], true))
            {
                Ok(resp) => {
                    if resp.outcomes.len() == 1
                        && resp.outcomes[0].status == DictDebitStatus::Applied
                    {
                        committed_writes += 1;
                        applied_debits_by_id.insert(debit_id, (t_idx, amount as u64));
                    } else {
                        return Err(DataError::InternalError(format!(
                            "seed {} step {step}: unexpected DictDebit response {resp:?}",
                            cfg.seed
                        )));
                    }
                }
                Err(_) => {
                    ambiguous_writes += 1;
                    pending_debits.push(PendingDebit {
                        tenant_idx: t_idx,
                        amount,
                        debit_id,
                    });
                }
            }
        }

        // (e) Retry one pending ambiguous `DictDebit` mid-run when available.
        if let Some(pending) = pending_debits.pop() {
            let item = make_debit_item(
                &tenants[pending.tenant_idx].account_key,
                pending.amount,
                pending.debit_id,
                DICT_DEBIT_FLAG_SATURATING,
            );
            match cluster
                .scheduler_client(leader_id)
                .and_then(|mut c| c.dict_debit(billing_dict_id, &[item], true))
            {
                Ok(resp) => {
                    if resp.outcomes.len() == 1
                        && resp.outcomes[0].status == DictDebitStatus::Applied
                    {
                        committed_writes += 1;
                        if resp.outcomes[0].deduplicated {
                            deduplicated_retries += 1;
                        }
                        applied_debits_by_id.insert(
                            pending.debit_id,
                            (pending.tenant_idx, pending.amount as u64),
                        );
                    } else {
                        return Err(DataError::InternalError(format!(
                            "seed {} step {step}: unexpected DictDebit retry outcome {resp:?}",
                            cfg.seed
                        )));
                    }
                }
                Err(_) => {
                    pending_debits.push(pending);
                }
            }
        }

        // (f) Execute durable tenant `DictPut` & `CounterAdd` via granted `Worker` mTLS client.
        {
            let t_idx = rng.gen_range(tenant_count);
            let tenant = &tenants[t_idx];
            let key = format!("t{t_idx}-k-{step}").into_bytes();
            let val = format!("seed-{}-step-{step}-v-{}", cfg.seed, rng.next_u64()).into_bytes();
            match cluster
                .worker_client_with_grant(leader_id, tenant)
                .and_then(|mut c| c.dict_put(tenant.dict_id, &[(&key, &val)], true))
            {
                Ok(_) => {
                    committed_writes += 1;
                    expected_dict_kv[t_idx].insert(key, val);
                }
                Err(_) => {
                    ambiguous_writes += 1;
                }
            }

            let delta = rng.gen_i64_range(1, 10);
            match cluster
                .worker_client_with_grant(leader_id, tenant)
                .and_then(|mut c| c.counter_add(tenant.counter_id, delta, true))
            {
                Ok(new_val) => {
                    committed_writes += 1;
                    last_acked_counter[t_idx] = new_val;
                    ambiguous_counter_deltas[t_idx].clear();
                }
                Err(_) => {
                    ambiguous_writes += 1;
                    ambiguous_counter_deltas[t_idx].push(delta);
                }
            }
        }

        // (g) Periodic cross-tenant isolation probe during active chaos.
        if step % 3 == 0 {
            let src_t = step % tenant_count;
            let dst_t = (src_t + 1) % tenant_count;
            if let Ok(mut worker) = cluster.worker_client_with_grant(leader_id, &tenants[src_t]) {
                if let Ok(got) = worker.dict_get(tenants[dst_t].dict_id, &[b"probe"], false) {
                    return Err(DataError::InternalError(format!(
                        "seed {} step {step}: cross-tenant dict_get succeeded (t{src_t} -> t{dst_t}): {got:?}",
                        cfg.seed
                    )));
                }
                if let Ok(obj) = worker.open_object(
                    CONTROL_NAMESPACE,
                    BILLING_QUOTAS_DICT_NAME,
                    Some(ObjectKind::Dict),
                ) {
                    return Err(DataError::InternalError(format!(
                        "seed {} step {step}: worker t{src_t} opened control billing dict: {obj:?}",
                        cfg.seed
                    )));
                }
            }
        }

        // (h) Leader kill mid-commit + failover + restart from persistent disk WAL/snapshot.
        if cfg.faults.leader_kill_interval_steps > 0
            && step > 0
            && step % cfg.faults.leader_kill_interval_steps == 0
        {
            // Heal any active partition before killing the leader so the surviving 2 voters have
            // full mutual connectivity to elect a new leader cleanly.
            if let Some((src, dst, _)) = active_partition.take() {
                faults.heal_partition(src, dst);
            }
            let victim = leader_id;
            let t_idx = rng.gen_range(tenant_count);
            let amount = rng.gen_i64_range(1, 30);
            let debit_id = next_debit_id;
            next_debit_id += 1;

            let victim_addr = cluster.replicas[&victim].client_addr;
            let sched_cfg = Arc::clone(&cluster.scheduler_cfg);
            let acct_key = tenants[t_idx].account_key.clone();
            let inflight = thread::spawn(move || {
                let mut cli = DataClient::connect_tcp_tls_default_name(victim_addr, sched_cfg)?;
                let _ = cli.set_timeouts(Some(CLIENT_IO_TIMEOUT), Some(CLIENT_IO_TIMEOUT));
                let item = make_debit_item(&acct_key, amount, debit_id, DICT_DEBIT_FLAG_SATURATING);
                cli.dict_debit(billing_dict_id, &[item], true)
            });

            thread::sleep(Duration::from_millis(5));
            faults.record_event(
                FaultKind::LeaderKillMidCommit,
                Some(victim),
                None,
                format!("killed leader node {victim} mid-commit (debit_id={debit_id})"),
            );
            cluster.kill_node(victim);
            leader_kills += 1;

            match inflight.join() {
                Ok(Ok(resp))
                    if resp.outcomes.len() == 1
                        && resp.outcomes[0].status == DictDebitStatus::Applied =>
                {
                    committed_writes += 1;
                    applied_debits_by_id.insert(debit_id, (t_idx, amount as u64));
                }
                _ => {
                    ambiguous_writes += 1;
                    pending_debits.push(PendingDebit {
                        tenant_idx: t_idx,
                        amount,
                        debit_id,
                    });
                }
            }

            leader_id = cluster
                .wait_for_leader(LEADER_WAIT_TIMEOUT, Some(victim))
                .ok_or_else(|| {
                    DataError::InternalError(format!(
                        "seed {} step {step}: no new leader elected after killing node {victim}",
                        cfg.seed
                    ))
                })?;

            cluster.restart_node(victim)?;
            faults.record_event(
                FaultKind::LeaderRestart,
                Some(victim),
                None,
                format!("restarted node {victim} from persistent Raft WAL"),
            );
        }
    }

    // 2. Heal phase: disable all faults, reset clock skews, wait for healthy leader.
    faults.disable_all();
    cluster.reset_all_clock_skews();
    leader_id = cluster
        .wait_for_leader(LEADER_WAIT_TIMEOUT, None)
        .ok_or_else(|| {
            DataError::InternalError(format!("seed {}: no healthy leader after heal", cfg.seed))
        })?;

    // Flush every pending ambiguous `DictDebit` using its exact original `debit_id`.
    for pending in pending_debits.drain(..) {
        let item = make_debit_item(
            &tenants[pending.tenant_idx].account_key,
            pending.amount,
            pending.debit_id,
            DICT_DEBIT_FLAG_SATURATING,
        );
        let deadline = Instant::now() + LEADER_WAIT_TIMEOUT;
        loop {
            match cluster
                .scheduler_client(leader_id)
                .and_then(|mut c| c.dict_debit(billing_dict_id, std::slice::from_ref(&item), true))
            {
                Ok(resp) => {
                    if resp.outcomes.len() != 1
                        || resp.outcomes[0].status != DictDebitStatus::Applied
                    {
                        return Err(DataError::InternalError(format!(
                            "seed {}: heal DictDebit retry returned unexpected outcome {resp:?}",
                            cfg.seed
                        )));
                    }
                    if resp.outcomes[0].deduplicated {
                        deduplicated_retries += 1;
                    }
                    applied_debits_by_id.insert(
                        pending.debit_id,
                        (pending.tenant_idx, pending.amount as u64),
                    );
                    break;
                }
                Err(_) if Instant::now() < deadline => {
                    if let Some(new_lid) = cluster.wait_for_leader(Duration::from_secs(2), None) {
                        leader_id = new_lid;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    return Err(DataError::InternalError(format!(
                        "seed {}: failed to flush pending debit {} during heal: {err}",
                        cfg.seed, pending.debit_id
                    )));
                }
            }
        }
    }

    // 3. Final Strict Invariant Audit.
    let mut expected_debits_per_tenant = vec![0u64; tenant_count];
    for &(t_idx, amount) in applied_debits_by_id.values() {
        expected_debits_per_tenant[t_idx] =
            expected_debits_per_tenant[t_idx].saturating_add(amount);
    }

    let mut api = cluster.api_client(leader_id)?;

    // Invariant 1: Zero double-debit in `DictDebit`.
    for (t_idx, tenant) in tenants.iter().enumerate() {
        let items = api.dict_get(billing_dict_id, &[&tenant.account_key], false)?;
        let raw = items[0]
            .as_ref()
            .ok_or_else(|| {
                DataError::InternalError(format!(
                    "seed {}: missing quota account for tenant-{t_idx}",
                    cfg.seed
                ))
            })?
            .value
            .as_slice();
        let quota = QuotaAccountValue::decode(raw).map_err(|e| {
            DataError::InternalError(format!(
                "seed {}: decode QuotaAccountValue for tenant-{t_idx}: {e}",
                cfg.seed
            ))
        })?;
        let expected_debited = expected_debits_per_tenant[t_idx];
        let expected_balance = INITIAL_TENANT_BALANCE - (expected_debited as i64);
        if quota.balance != expected_balance || quota.total_debited != expected_debited {
            return Err(DataError::InternalError(format!(
                "seed {}: INVARIANT 1 VIOLATION (double-debit/lost-debit) on tenant-{t_idx}: \
                 expected (balance={expected_balance}, total_debited={expected_debited}), \
                 got (balance={}, total_debited={}); fault_log={:?}",
                cfg.seed,
                quota.balance,
                quota.total_debited,
                faults.fault_log()
            )));
        }
    }

    // Invariant 2: Zero lost committed writes (`DictPut` + `CounterAdd`).
    for (t_idx, tenant) in tenants.iter().enumerate() {
        for (k, expected_v) in &expected_dict_kv[t_idx] {
            let items = api.dict_get(tenant.dict_id, &[k.as_slice()], false)?;
            let actual = items[0].as_ref().map(|item| item.value.as_slice());
            if actual != Some(expected_v.as_slice()) {
                return Err(DataError::InternalError(format!(
                    "seed {}: INVARIANT 2 VIOLATION (lost DictPut) on tenant-{t_idx} key={:?}: \
                     expected {:?}, got {:?}; fault_log={:?}",
                    cfg.seed,
                    String::from_utf8_lossy(k),
                    expected_v,
                    actual,
                    faults.fault_log()
                )));
            }
        }

        let actual_counter = api.counter_get(tenant.counter_id, false)?;
        let min_counter = last_acked_counter[t_idx];
        let max_ambiguous: i64 = ambiguous_counter_deltas[t_idx].iter().copied().sum();
        let max_counter = min_counter + max_ambiguous;
        if actual_counter < min_counter || actual_counter > max_counter {
            return Err(DataError::InternalError(format!(
                "seed {}: INVARIANT 2 VIOLATION (counter divergence) on tenant-{t_idx}: \
                 actual={actual_counter}, expected in [{min_counter}, {max_counter}]; fault_log={:?}",
                cfg.seed,
                faults.fault_log()
            )));
        }
    }
    drop(api);

    // Invariant 3: Zero cross-tenant visibility.
    for i in 0..tenant_count {
        let mut worker_i = cluster.worker_client_with_grant(leader_id, &tenants[i])?;
        let own_prefix = format!("t{i}-");
        let keys_resp = worker_i.dict_keys(tenants[i].dict_id, b"", 0, 10_000, false)?;
        for key in &keys_resp.keys {
            if !key.starts_with(own_prefix.as_bytes()) {
                return Err(DataError::InternalError(format!(
                    "seed {}: INVARIANT 3 VIOLATION: tenant-{i} dict contains foreign key {:?}",
                    cfg.seed,
                    String::from_utf8_lossy(key)
                )));
            }
        }

        match worker_i.open_object(
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            Some(ObjectKind::Dict),
        ) {
            Err(DataError::NotFound(_) | DataError::Unauthorized(_)) => {}
            other => {
                return Err(DataError::InternalError(format!(
                    "seed {}: INVARIANT 3 VIOLATION: tenant-{i} opened control billing dict: {other:?}",
                    cfg.seed
                )));
            }
        }

        for (j, other_tenant) in tenants.iter().enumerate() {
            if i == j {
                continue;
            }
            match worker_i.dict_get(other_tenant.dict_id, &[b"probe"], false) {
                Err(DataError::NotFound(_)) => {}
                other => {
                    return Err(DataError::InternalError(format!(
                        "seed {}: INVARIANT 3 VIOLATION: tenant-{i} dict_get on tenant-{j} returned {other:?}",
                        cfg.seed
                    )));
                }
            }
            match worker_i.counter_get(other_tenant.counter_id, false) {
                Err(DataError::NotFound(_)) => {}
                other => {
                    return Err(DataError::InternalError(format!(
                        "seed {}: INVARIANT 3 VIOLATION: tenant-{i} counter_get on tenant-{j} returned {other:?}",
                        cfg.seed
                    )));
                }
            }
            match worker_i.open_object(&other_tenant.namespace, "kv", Some(ObjectKind::Dict)) {
                Err(DataError::NotFound(_) | DataError::Unauthorized(_)) => {}
                other => {
                    return Err(DataError::InternalError(format!(
                        "seed {}: INVARIANT 3 VIOLATION: tenant-{i} open_object on tenant-{j}/kv returned {other:?}",
                        cfg.seed
                    )));
                }
            }
            match worker_i.open_object(&other_tenant.namespace, "ctr", Some(ObjectKind::Counter)) {
                Err(DataError::NotFound(_) | DataError::Unauthorized(_)) => {}
                other => {
                    return Err(DataError::InternalError(format!(
                        "seed {}: INVARIANT 3 VIOLATION: tenant-{i} open_object on tenant-{j}/ctr returned {other:?}",
                        cfg.seed
                    )));
                }
            }
        }
    }

    let total_debits_applied: u64 = expected_debits_per_tenant.iter().copied().sum();

    Ok(ChaosRunReport {
        seed: cfg.seed,
        steps_executed: cfg.steps,
        committed_writes,
        ambiguous_writes,
        total_debits_applied,
        deduplicated_retries,
        leader_kills,
        asymmetric_partitions,
        packets_dropped: faults.packets_dropped(),
        packets_reordered: faults.packets_reordered(),
        clock_skews_applied,
        disk_enospc_injected: faults.disk_enospc_injected(),
        disk_fsync_errors_injected: faults.disk_fsync_errors_injected(),
        tenants_verified: tenant_count,
        fault_log: faults.fault_log(),
    })
}
