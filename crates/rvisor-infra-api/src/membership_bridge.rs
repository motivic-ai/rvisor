//! Live bridge connecting `rvisor-infra-api` to a replicated
//! `rvisor-infra-membership` cluster over `"RVMB"` TCP (or in-process).
//!
//! Provides:
//! - Automatic shard replica-set discovery from C0's group directory
//!   ([`MembershipApiBridge::discover_shard_configs`]) producing validated
//!   [`ShardEndpointConfig`]s ready for [`MultiShardBackend`](crate::MultiShardBackend).
//! - Live replicated worker inventory queries
//!   ([`MembershipApiBridge::list_membership_workers`]) backing admin-only
//!   `GET /v1/workers` and `GET /v1/frontend/workers` routes with automatic C0
//!   leader discovery and failover retry.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_membership::{
    DEFAULT_MEMBERSHIP_TLS_SERVER_NAME, GroupId, GroupKind, MembershipClient, MembershipError,
    MembershipMtlsConnector, MembershipNode, ReplicaEndpoint as MembershipReplicaEndpoint,
    ReplicaRole, WorkerRecord,
};
use rvisor_protocol::{HostArch, LeaseTerm, ShardId, WorkerId};

use crate::router::{MultiShardConfig, ShardEndpoint};

/// Alias for [`ShardEndpoint`] returned by C0 shard discovery for [`MultiShardConfig`].
pub type ShardEndpointConfig = ShardEndpoint;

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_MAX_SHARD_PROBE: u16 = 32;
const DEFAULT_MAX_LEADER_ATTEMPTS: usize = 16;
const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(25);
const MAX_RETRY_BACKOFF: Duration = Duration::from_millis(250);
const DEFAULT_DISCOVERED_SHARD_RETRIES: usize = 16;
const DEFAULT_DISCOVERED_SHARD_BACKOFF: Duration = Duration::from_millis(25);

/// Errors returned by [`MembershipApiBridge`] operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MembershipApiError {
    /// Invalid bridge configuration (e.g. empty endpoint list or zero timeout).
    InvalidConfig(String),
    /// No request-log shards are registered in the C0 group directory.
    NoShardsDiscovered,
    /// A group directory entry had an invalid shard ID, empty replica list, or malformed address.
    InvalidGroup(String),
    /// Could not reach a C0 membership leader after trying all configured replicas.
    Unavailable(String),
}

impl fmt::Display for MembershipApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid membership bridge config: {msg}"),
            Self::NoShardsDiscovered => {
                write!(
                    f,
                    "no request-log shards discovered in membership directory"
                )
            }
            Self::InvalidGroup(msg) => write!(f, "invalid membership group entry: {msg}"),
            Self::Unavailable(msg) => write!(f, "membership cluster unavailable: {msg}"),
        }
    }
}

impl std::error::Error for MembershipApiError {}

/// Configuration for [`MembershipApiBridge`].
#[derive(Clone, Debug)]
pub struct MembershipApiBridgeConfig {
    /// Candidate C0 membership `"RVMB"` TCP replica addresses.
    pub addrs: Vec<SocketAddr>,
    /// Per-RPC TCP connect and read/write timeout.
    pub rpc_timeout: Duration,
    /// Upper bound on shard IDs probed via TCP `get_group_replicas` (`0..max_shard_probe`).
    /// All IDs in `0..max_shard_probe` are scanned so sparse shard IDs are discovered cleanly.
    pub max_shard_probe: u16,
    /// Maximum failover passes across replicas when an election is in progress.
    pub max_leader_attempts: usize,
    /// Initial backoff between failover passes (grows exponentially up to 250ms).
    pub retry_backoff: Duration,
    /// Optional SPIFFE X.509-SVID mTLS 1.3 connector for `"RVMB"` membership RPCs.
    pub mtls: Option<Arc<MembershipMtlsConnector>>,
}

impl MembershipApiBridgeConfig {
    pub fn new(addrs: Vec<SocketAddr>) -> Self {
        Self {
            addrs,
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            max_shard_probe: DEFAULT_MAX_SHARD_PROBE,
            max_leader_attempts: DEFAULT_MAX_LEADER_ATTEMPTS,
            retry_backoff: DEFAULT_RETRY_BACKOFF,
            mtls: None,
        }
    }

    pub fn with_mtls(mut self, connector: Arc<MembershipMtlsConnector>) -> Self {
        self.mtls = Some(connector);
        self
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    pub fn with_max_shard_probe(mut self, max_shard_probe: u16) -> Self {
        self.max_shard_probe = max_shard_probe.max(1);
        self
    }

    pub fn with_max_leader_attempts(mut self, attempts: usize) -> Self {
        self.max_leader_attempts = attempts.max(1);
        self
    }

    pub fn with_retry_backoff(mut self, backoff: Duration) -> Self {
        self.retry_backoff = backoff;
        self
    }

    pub fn validate(&self) -> Result<(), MembershipApiError> {
        if self.addrs.is_empty() {
            return Err(MembershipApiError::InvalidConfig(
                "at least one membership address is required".into(),
            ));
        }
        if self.rpc_timeout.is_zero() {
            return Err(MembershipApiError::InvalidConfig(
                "rpc_timeout must be > 0".into(),
            ));
        }
        if self.max_shard_probe == 0 {
            return Err(MembershipApiError::InvalidConfig(
                "max_shard_probe must be > 0".into(),
            ));
        }
        Ok(())
    }
}

/// Live worker inventory record surfaced by [`MembershipApiBridge::list_membership_workers`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipWorkerView {
    pub worker_id: WorkerId,
    pub identity: String,
    pub listen_addr: String,
    pub tunnel_addr: String,
    pub arch: HostArch,
    pub lease_term: LeaseTerm,
    pub draining: bool,
    pub reclaimable: bool,
    pub region_id: String,
    pub az_id: String,
    pub vpc_id: String,
    pub total_cpu_millis: u32,
    pub free_cpu_millis: u32,
    pub cpus: u32,
    pub total_memory_mib: u32,
    pub free_memory_mib: u32,
    pub mem_mb: u32,
    pub active_jobs: u32,
}

impl MembershipWorkerView {
    /// Construct an API worker view from a replicated C0 [`WorkerRecord`].
    pub fn from_record(rec: &WorkerRecord) -> Self {
        Self {
            worker_id: rec.worker_id,
            identity: rec.identity.clone(),
            listen_addr: rec.listen_addr.clone(),
            tunnel_addr: rec.tunnel_addr.clone(),
            arch: rec.probe.arch,
            lease_term: rec.lease_term,
            draining: rec.status.is_draining(),
            reclaimable: rec.probe.reclaimable,
            region_id: rec.locality.region_id.clone(),
            az_id: rec.locality.az_id.clone(),
            vpc_id: rec.locality.vpc_id.clone(),
            total_cpu_millis: rec.probe.total_cpu_millis,
            free_cpu_millis: rec.probe.total_cpu_millis,
            cpus: rec.probe.total_cpu_millis.div_ceil(1000),
            total_memory_mib: rec.probe.total_memory_mib,
            free_memory_mib: rec.probe.total_memory_mib,
            mem_mb: rec.probe.total_memory_mib,
            active_jobs: 0,
        }
    }

    /// Convert into an `rvisor-infra-log` [`WorkerSummary`] for compatibility paths.
    pub fn to_worker_summary(&self) -> WorkerSummary {
        WorkerSummary {
            worker_id: self.worker_id,
            identity: self.identity.clone(),
            listen_addr: self.listen_addr.clone(),
            tunnel_addr: self.tunnel_addr.clone(),
            arch: self.arch,
            lease_term: self.lease_term,
            total_cpu_millis: self.total_cpu_millis,
            free_cpu_millis: self.free_cpu_millis,
            total_memory_mib: self.total_memory_mib,
            free_memory_mib: self.free_memory_mib,
            reclaimable: self.reclaimable,
            draining: self.draining,
            active_jobs: self.active_jobs,
        }
    }
}

enum BridgeBackend {
    Tcp {
        addrs: Vec<SocketAddr>,
        preferred_leader: AtomicUsize,
        rpc_timeout: Duration,
        max_shard_probe: u16,
        max_leader_attempts: usize,
        retry_backoff: Duration,
        mtls: Option<Arc<MembershipMtlsConnector>>,
    },
    InProcess {
        node: Arc<MembershipNode>,
    },
}

/// Cloneable handle connecting `rvisor-infra-api` to a replicated C0 membership cluster.
#[derive(Clone)]
pub struct MembershipApiBridge {
    backend: Arc<BridgeBackend>,
}

impl fmt::Debug for MembershipApiBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.backend {
            BridgeBackend::Tcp {
                addrs, rpc_timeout, ..
            } => f
                .debug_struct("MembershipApiBridge::Tcp")
                .field("addrs", addrs)
                .field("rpc_timeout", rpc_timeout)
                .finish(),
            BridgeBackend::InProcess { node } => f
                .debug_struct("MembershipApiBridge::InProcess")
                .field("node_id", &node.node_id())
                .finish(),
        }
    }
}

impl MembershipApiBridge {
    /// Create a TCP-backed bridge targeting one or more C0 membership replica addresses.
    pub fn new(addrs: Vec<SocketAddr>) -> Result<Self, MembershipApiError> {
        Self::with_config(MembershipApiBridgeConfig::new(addrs))
    }

    /// Create a TCP-backed bridge with explicit timeouts and failover settings.
    pub fn with_config(config: MembershipApiBridgeConfig) -> Result<Self, MembershipApiError> {
        config.validate()?;
        Ok(Self {
            backend: Arc::new(BridgeBackend::Tcp {
                addrs: config.addrs,
                preferred_leader: AtomicUsize::new(0),
                rpc_timeout: config.rpc_timeout,
                max_shard_probe: config.max_shard_probe,
                max_leader_attempts: config.max_leader_attempts,
                retry_backoff: config.retry_backoff,
                mtls: config.mtls,
            }),
        })
    }

    /// Create an in-process bridge attached directly to a [`MembershipNode`].
    pub fn from_node(node: Arc<MembershipNode>) -> Self {
        Self {
            backend: Arc::new(BridgeBackend::InProcess { node }),
        }
    }

    /// Discover all registered request-log shards from C0's group-to-replica-set
    /// directory and construct validated [`ShardEndpointConfig`]s sorted by [`ShardId`].
    ///
    /// - In-process mode reads `list_groups()` directly from the membership state machine.
    /// - TCP mode probes every `GroupId::log_shard(0..max_shard_probe)` via
    ///   `MembershipClient::get_group_replicas` on the current C0 Raft leader so sparse
    ///   shard IDs within `0..max_shard_probe` are discovered identically to in-process mode.
    ///   Callers with shard IDs `>= max_shard_probe` can raise `with_max_shard_probe` or
    ///   call [`Self::discover_shard_configs_for`].
    pub fn discover_shard_configs(&self) -> Result<Vec<ShardEndpointConfig>, MembershipApiError> {
        match &*self.backend {
            BridgeBackend::InProcess { node } => {
                let groups = node
                    .list_groups()
                    .map_err(|e| MembershipApiError::Unavailable(e.to_string()))?;
                let mut by_shard: BTreeMap<ShardId, ShardEndpointConfig> = BTreeMap::new();
                for (gid, replicas) in groups {
                    if gid.kind != GroupKind::LogShard {
                        continue;
                    }
                    let shard_id = ShardId::try_from(gid.id).map_err(|_| {
                        MembershipApiError::InvalidGroup(format!(
                            "log shard group id {} exceeds u16::MAX",
                            gid.id
                        ))
                    })?;
                    let ep = build_shard_endpoint(shard_id, &replicas)?;
                    by_shard.insert(shard_id, ep);
                }
                if by_shard.is_empty() {
                    return Err(MembershipApiError::NoShardsDiscovered);
                }
                Ok(by_shard.into_values().collect())
            }
            BridgeBackend::Tcp {
                max_shard_probe, ..
            } => {
                let probe_limit = *max_shard_probe;
                self.execute_on_tcp_leader(|client| {
                    let mut shards = Vec::new();
                    for raw_id in 0..probe_limit {
                        let gid = GroupId::log_shard(raw_id);
                        if let Some(replicas) = client.get_group_replicas(gid)? {
                            let ep = build_shard_endpoint(raw_id, &replicas)
                                .map_err(|e| MembershipError::InvalidRequest(e.to_string()))?;
                            shards.push(ep);
                        }
                    }
                    Ok(shards)
                })
                .and_then(|shards| {
                    if shards.is_empty() {
                        Err(MembershipApiError::NoShardsDiscovered)
                    } else {
                        Ok(shards)
                    }
                })
            }
        }
    }

    /// Discover explicit [`ShardId`] entries from C0's group directory, validating that
    /// every requested shard exists and has at least one valid replica endpoint.
    pub fn discover_shard_configs_for(
        &self,
        shard_ids: &[ShardId],
    ) -> Result<Vec<ShardEndpointConfig>, MembershipApiError> {
        if shard_ids.is_empty() {
            return Err(MembershipApiError::InvalidConfig(
                "shard_ids must not be empty".into(),
            ));
        }
        let mut unique = BTreeSet::new();
        for &sid in shard_ids {
            if !unique.insert(sid) {
                return Err(MembershipApiError::InvalidConfig(format!(
                    "duplicate shard id {sid}"
                )));
            }
        }

        let ordered_ids: Vec<ShardId> = unique.into_iter().collect();
        match &*self.backend {
            BridgeBackend::InProcess { node } => {
                let mut out = Vec::with_capacity(ordered_ids.len());
                for sid in ordered_ids {
                    let replicas = node
                        .get_group_replicas(GroupId::log_shard(sid))
                        .map_err(|e| MembershipApiError::Unavailable(e.to_string()))?
                        .ok_or_else(|| {
                            MembershipApiError::InvalidGroup(format!(
                                "log shard {sid} is not registered in membership directory"
                            ))
                        })?;
                    out.push(build_shard_endpoint(sid, &replicas)?);
                }
                Ok(out)
            }
            BridgeBackend::Tcp { .. } => self.execute_on_tcp_leader(|client| {
                let mut out = Vec::with_capacity(ordered_ids.len());
                for &sid in &ordered_ids {
                    let Some(replicas) = client.get_group_replicas(GroupId::log_shard(sid))? else {
                        return Err(MembershipError::InvalidRequest(format!(
                            "log shard {sid} is not registered in membership directory"
                        )));
                    };
                    let ep = build_shard_endpoint(sid, &replicas)
                        .map_err(|e| MembershipError::InvalidRequest(e.to_string()))?;
                    out.push(ep);
                }
                Ok(out)
            }),
        }
    }

    /// Discover shard replica sets from C0 and construct a failover-ready [`MultiShardConfig`].
    pub fn build_multi_shard_config(&self) -> Result<MultiShardConfig, MembershipApiError> {
        let shards = self.discover_shard_configs()?;
        Ok(MultiShardConfig::new(shards)
            .with_max_leader_retries(DEFAULT_DISCOVERED_SHARD_RETRIES)
            .with_retry_backoff(DEFAULT_DISCOVERED_SHARD_BACKOFF))
    }

    /// Fetch the replica endpoints for a single consensus group from C0.
    pub fn get_group_replicas(
        &self,
        group_id: GroupId,
    ) -> Result<Option<Vec<MembershipReplicaEndpoint>>, MembershipApiError> {
        match &*self.backend {
            BridgeBackend::InProcess { node } => node
                .get_group_replicas(group_id)
                .map_err(|e| MembershipApiError::Unavailable(e.to_string())),
            BridgeBackend::Tcp { .. } => {
                self.execute_on_tcp_leader(|client| client.get_group_replicas(group_id))
            }
        }
    }

    /// Fetch raw replicated [`WorkerRecord`]s from C0 via linearizable leader read.
    pub fn list_worker_records(
        &self,
        include_departed: bool,
    ) -> Result<Vec<WorkerRecord>, MembershipApiError> {
        match &*self.backend {
            BridgeBackend::InProcess { node } => node
                .list_workers(include_departed)
                .map_err(|e| MembershipApiError::Unavailable(e.to_string())),
            BridgeBackend::Tcp { .. } => {
                self.execute_on_tcp_leader(|client| client.list_workers(include_departed))
            }
        }
    }

    /// Fetch live non-departed replicated worker inventory formatted for API responses.
    pub fn list_membership_workers(&self) -> Result<Vec<MembershipWorkerView>, MembershipApiError> {
        let records = self.list_worker_records(false)?;
        let mut views: Vec<MembershipWorkerView> = records
            .iter()
            .filter(|r| !r.status.is_departed())
            .map(MembershipWorkerView::from_record)
            .collect();
        views.sort_unstable_by_key(|w| w.worker_id);
        Ok(views)
    }

    fn execute_on_tcp_leader<T, F>(&self, mut op: F) -> Result<T, MembershipApiError>
    where
        F: FnMut(&mut MembershipClient) -> Result<T, MembershipError>,
    {
        let BridgeBackend::Tcp {
            addrs,
            preferred_leader,
            rpc_timeout,
            max_leader_attempts,
            retry_backoff,
            mtls,
            ..
        } = &*self.backend
        else {
            unreachable!("execute_on_tcp_leader called on non-TCP backend");
        };

        let n = addrs.len();
        let mut last_err: Option<String> = None;

        for pass in 0..*max_leader_attempts {
            let start_idx = preferred_leader.load(Ordering::Acquire) % n;

            for offset in 0..n {
                let idx = (start_idx + offset) % n;
                let addr = addrs[idx];
                let connect_res = match mtls {
                    Some(connector) => MembershipClient::connect_with_mtls(
                        addr,
                        *rpc_timeout,
                        connector,
                        DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
                    ),
                    None => MembershipClient::connect_timeout(addr, *rpc_timeout),
                };
                let mut client = match connect_res {
                    Ok(c) => c,
                    Err(err) => {
                        last_err = Some(format!("connect {addr}: {err}"));
                        continue;
                    }
                };

                match op(&mut client) {
                    Ok(val) => {
                        preferred_leader.store(idx, Ordering::Release);
                        return Ok(val);
                    }
                    Err(MembershipError::NotLeader { .. }) => {
                        last_err = Some(format!("{addr} is not membership leader"));
                    }
                    Err(MembershipError::InvalidRequest(msg)) => {
                        return Err(MembershipApiError::InvalidGroup(msg));
                    }
                    Err(err) => {
                        last_err = Some(format!("rpc {addr}: {err}"));
                    }
                }
            }

            if pass + 1 < *max_leader_attempts && !retry_backoff.is_zero() {
                thread::sleep(exponential_retry_delay(*retry_backoff, pass));
            }
        }

        Err(MembershipApiError::Unavailable(
            last_err.unwrap_or_else(|| "no reachable membership leader".into()),
        ))
    }
}

fn exponential_retry_delay(base: Duration, pass: usize) -> Duration {
    let shift = (pass as u32).min(4);
    let cap = MAX_RETRY_BACKOFF.max(base);
    base.saturating_mul(1u32 << shift).min(cap)
}

fn build_shard_endpoint(
    shard_id: ShardId,
    replicas: &[MembershipReplicaEndpoint],
) -> Result<ShardEndpointConfig, MembershipApiError> {
    if replicas.is_empty() {
        return Err(MembershipApiError::InvalidGroup(format!(
            "log shard {shard_id} has an empty replica list"
        )));
    }

    // Order voters before learners so initial leader hints prefer voting replicas,
    // while preserving deterministic deduplication.
    let mut voters = Vec::new();
    let mut learners = Vec::new();
    let mut seen = BTreeSet::new();

    for rep in replicas {
        let raw = rep.client_addr.trim();
        if raw.is_empty() {
            return Err(MembershipApiError::InvalidGroup(format!(
                "log shard {shard_id} replica node {} has empty client_addr",
                rep.node_id
            )));
        }
        let addr: SocketAddr = raw.parse().map_err(|e| {
            MembershipApiError::InvalidGroup(format!(
                "log shard {shard_id} replica node {} has invalid client_addr `{raw}`: {e}",
                rep.node_id
            ))
        })?;
        if !seen.insert(addr) {
            continue;
        }
        match rep.role {
            ReplicaRole::Voter => voters.push(addr),
            ReplicaRole::Learner => learners.push(addr),
        }
    }

    voters.extend(learners);
    if voters.is_empty() {
        return Err(MembershipApiError::InvalidGroup(format!(
            "log shard {shard_id} yielded zero usable replica addresses"
        )));
    }

    Ok(ShardEndpoint::replicated(shard_id, voters))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
    use rvisor_infra_membership::{
        Locality as MembershipLocality, MembershipConfig, MembershipServer,
    };
    use rvisor_protocol::{HostProbe, JoinRequest, PROTOCOL_VERSION, format_worker_id};
    use std::time::Instant;

    fn sample_join(identity: &str, port: u16, reclaimable: bool) -> JoinRequest {
        JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: identity.into(),
            listen_addr: format!("127.0.0.1:{port}"),
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0x11; 32],
                total_memory_mib: 32_768,
                total_cpu_millis: 16_000,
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
                warden_build_digest: [0x22; 32],
                gpu_classes: Vec::new(),
            },
        }
    }

    #[test]
    fn tcp_bridge_discovers_shards_and_lists_workers_with_leader_redirect() {
        // Boot a real 3-node Raft MembershipNode + MembershipServer cluster on 127.0.0.1:0
        // and deliberately configure follower addresses FIRST to verify real leader redirect!
        let mut bound = Vec::new();
        for id in 1u64..=3 {
            bound.push((id, MembershipNode::bind_ephemeral().expect("bind raft")));
        }
        let voters: Vec<(u64, SocketAddr)> = bound.iter().map(|(id, b)| (*id, b.addr)).collect();
        let cluster_cfg = ClusterConfig::voters_only(voters);

        let mut nodes = Vec::new();
        let mut servers = Vec::new();
        for (id, b) in bound {
            let raft_cfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            let node = Arc::new(
                MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(b))
                    .expect("spawn membership"),
            );
            let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
            nodes.push(node);
            servers.push(server);
        }

        let dl = Instant::now() + Duration::from_secs(5);
        let leader_idx = loop {
            if let Some(idx) = nodes.iter().position(|n| n.is_leader()) {
                break idx;
            }
            assert!(Instant::now() < dl, "3-node C0 failed to elect a leader");
            thread::sleep(Duration::from_millis(10));
        };
        let leader = &nodes[leader_idx];

        // Put BOTH followers ahead of the leader so the first RPC hits a real follower!
        let mut ordered_addrs = Vec::with_capacity(3);
        for (idx, srv) in servers.iter().enumerate() {
            if idx != leader_idx {
                ordered_addrs.push(srv.local_addr());
            }
        }
        ordered_addrs.push(servers[leader_idx].local_addr());

        // Register SPARSE shard IDs (Shard 0 and Shard 2, leaving Shard 1 absent) to verify
        // sparse shard discovery works identically over TCP and in-process.
        leader
            .set_group_replicas(
                GroupId::log_shard(0),
                vec![
                    MembershipReplicaEndpoint {
                        node_id: 1,
                        raft_addr: "127.0.0.1:10001".into(),
                        client_addr: "127.0.0.1:20001".into(),
                        region_id: "us-east-1".into(),
                        az_id: "us-east-1a".into(),
                        role: ReplicaRole::Voter,
                    },
                    MembershipReplicaEndpoint {
                        node_id: 2,
                        raft_addr: "127.0.0.1:10002".into(),
                        client_addr: "127.0.0.1:20002".into(),
                        region_id: "us-east-1".into(),
                        az_id: "us-east-1b".into(),
                        role: ReplicaRole::Voter,
                    },
                ],
            )
            .expect("set shard 0");
        leader
            .set_group_replicas(
                GroupId::log_shard(2),
                vec![MembershipReplicaEndpoint {
                    node_id: 3,
                    raft_addr: "127.0.0.1:10003".into(),
                    client_addr: "127.0.0.1:20003".into(),
                    region_id: "us-east-1".into(),
                    az_id: "us-east-1c".into(),
                    role: ReplicaRole::Voter,
                }],
            )
            .expect("set shard 2");

        // Join 2 workers (1 on-demand, 1 spot).
        let j1 = leader
            .join_with_locality(
                sample_join("w-od", 31001, false),
                MembershipLocality::new("us-east-1", "us-east-1a", "vpc-main"),
            )
            .expect("join w1");
        let j2 = leader
            .join_with_locality(
                sample_join("w-spot", 31002, true),
                MembershipLocality::new("us-east-1", "us-east-1b", "vpc-spot"),
            )
            .expect("join w2");
        leader
            .mark_draining(j2.record.worker_id, j2.record.lease_term, 60_000)
            .expect("cordon w2");

        let bridge = MembershipApiBridge::new(ordered_addrs).expect("build bridge");
        let discovered = bridge.discover_shard_configs().expect("discover shards");
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].shard_id, 0);
        assert_eq!(discovered[0].addrs.len(), 2);
        assert_eq!(discovered[1].shard_id, 2);
        assert_eq!(discovered[1].addrs.len(), 1);

        let in_proc = MembershipApiBridge::from_node(Arc::clone(leader));
        assert_eq!(
            in_proc.discover_shard_configs().expect("in-process shards"),
            discovered
        );

        let workers = bridge.list_membership_workers().expect("list workers");
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[0].worker_id, j1.record.worker_id);
        assert!(!workers[0].draining);
        assert!(!workers[0].reclaimable);
        assert_eq!(workers[0].region_id, "us-east-1");
        assert_eq!(workers[0].az_id, "us-east-1a");
        assert_eq!(workers[0].vpc_id, "vpc-main");
        assert_eq!(workers[0].cpus, 16);
        assert_eq!(workers[0].mem_mb, 32_768);

        assert_eq!(workers[1].worker_id, j2.record.worker_id);
        assert!(workers[1].draining);
        assert!(workers[1].reclaimable);
        assert_eq!(workers[1].vpc_id, "vpc-spot");

        for srv in servers {
            srv.shutdown();
        }
        for n in nodes {
            n.shutdown();
        }
    }

    #[test]
    fn build_shard_endpoint_rejects_empty_and_malformed_addrs() {
        assert!(matches!(
            build_shard_endpoint(0, &[]),
            Err(MembershipApiError::InvalidGroup(_))
        ));
        let bad = vec![MembershipReplicaEndpoint {
            node_id: 1,
            raft_addr: "127.0.0.1:1".into(),
            client_addr: "not-a-socket-addr".into(),
            region_id: "r1".into(),
            az_id: "az1".into(),
            role: ReplicaRole::Voter,
        }];
        assert!(matches!(
            build_shard_endpoint(0, &bad),
            Err(MembershipApiError::InvalidGroup(_))
        ));
    }

    #[test]
    fn api_server_serves_live_membership_workers_and_preserves_admin_authz() {
        use crate::{
            ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
        };
        use rvisor_infra_log::{ShardLog, SharedShardLog};
        use rvisor_protocol::LeaderTerm;
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let bound = MembershipNode::bind_ephemeral().expect("bind raft");
        let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
        let node = Arc::new(
            MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
                .expect("spawn membership"),
        );
        let dl = Instant::now() + Duration::from_secs(5);
        while !node.is_leader() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(node.is_leader());

        let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
        let mb_addr = server.local_addr();
        let joined = node
            .join_with_locality(
                sample_join("api-w1", 32001, true),
                MembershipLocality::new("us-west-2", "us-west-2a", "vpc-blue"),
            )
            .expect("join worker");

        let bridge = MembershipApiBridge::new(vec![mb_addr]).expect("bridge");

        // 1. Authenticated mode: admin key + tenant key -> admin gets 200 with C0 fields, tenant gets 403.
        let tenants = TenantRegistry::new();
        tenants
            .upsert_tenant(TenantRecord::new(
                10,
                "tenant-a",
                TenantQuotaMode::HomeShard,
            ))
            .expect("upsert tenant");
        let issued = tenants.issue_api_key(10, "k1").expect("issue key");

        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let cfg = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some("admin-secret-token".into()))
        .with_tenants(tenants)
        .with_membership(bridge.clone());
        let mut api = ApiServer::start(cfg).expect("start api");
        let api_addr = api.local_addr();

        let send_get = |addr: SocketAddr, path: &str, token: Option<&str>| -> (u16, String) {
            let mut s = TcpStream::connect(addr).expect("connect api");
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut req =
                format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n");
            if let Some(t) = token {
                req.push_str(&format!("Authorization: Bearer {t}\r\n"));
            }
            req.push_str("Connection: close\r\n\r\n");
            s.write_all(req.as_bytes()).unwrap();
            let mut raw = String::new();
            s.read_to_string(&mut raw).unwrap();
            let status = raw
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            let body = raw
                .split_once("\r\n\r\n")
                .map(|(_, b)| b.to_owned())
                .unwrap_or_default();
            (status, body)
        };

        for path in ["/v1/workers", "/v1/frontend/workers"] {
            let (t_status, _) = send_get(api_addr, path, Some(&issued.plaintext_key));
            assert_eq!(t_status, 403, "tenant must get 403 on {path}");

            let (a_status, a_body) = send_get(api_addr, path, Some("admin-secret-token"));
            assert_eq!(a_status, 200, "admin must get 200 on {path}: {a_body}");
            assert!(a_body.contains(&format!(
                r#""worker_id":"{}""#,
                format_worker_id(joined.record.worker_id)
            )));
            assert!(a_body.contains(&format!(r#""lease_term":{}"#, joined.record.lease_term.0)));
            assert!(a_body.contains(r#""draining":false"#));
            assert!(a_body.contains(r#""reclaimable":true"#));
            assert!(a_body.contains(r#""region_id":"us-west-2""#));
            assert!(a_body.contains(r#""az_id":"us-west-2a""#));
            assert!(a_body.contains(r#""vpc_id":"vpc-blue""#));
            assert!(a_body.contains(r#""cpus":16"#));
            assert!(a_body.contains(r#""mem_mb":32768"#));
        }
        let mut plain = TcpStream::connect(api_addr).expect("connect api");
        plain
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            plain,
            "GET /v1/workers HTTP/1.1\r\nHost: {api_addr}\r\nAuthorization: Bearer admin-secret-token\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut plain_raw = String::new();
        plain.read_to_string(&mut plain_raw).unwrap();
        assert!(
            plain_raw.contains(&format!(
                "worker_id={} state=ready",
                format_worker_id(joined.record.worker_id)
            )),
            "{plain_raw}"
        );
        api.shutdown();

        // 2. Unauthenticated local mode preserves local-mode compatibility on /v1/workers.
        let unauth_cfg =
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
                .with_membership(bridge);
        let mut unauth_api = ApiServer::start(unauth_cfg).expect("start unauth api");
        let (u_status, u_body) = send_get(unauth_api.local_addr(), "/v1/workers", None);
        assert_eq!(u_status, 200, "unauth local mode must allow /v1/workers");
        assert!(u_body.contains(r#""region_id":"us-west-2""#));
        unauth_api.shutdown();

        server.shutdown();
        node.shutdown();
    }

    #[test]
    fn api_server_returns_503_when_membership_unavailable() {
        use crate::{ApiBackend, ApiConfig, ApiServer};
        use rvisor_infra_log::{ShardLog, SharedShardLog};
        use rvisor_protocol::LeaderTerm;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        // Bind and immediately drop an ephemeral listener to guarantee a closed loopback port.
        let closed_addr = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
            l.local_addr().expect("local_addr")
        };

        let bridge = MembershipApiBridge::with_config(
            MembershipApiBridgeConfig::new(vec![closed_addr])
                .with_rpc_timeout(Duration::from_millis(200))
                .with_max_leader_attempts(2)
                .with_retry_backoff(Duration::from_millis(5)),
        )
        .expect("build unavailable bridge");

        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(Some("admin-token".into()))
            .with_membership(bridge);
        let mut api = ApiServer::start(cfg).expect("start api");
        let api_addr = api.local_addr();

        for path in ["/v1/workers", "/v1/frontend/workers"] {
            let mut s = TcpStream::connect(api_addr).expect("connect api");
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: {api_addr}\r\nAuthorization: Bearer admin-token\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
            );
            s.write_all(req.as_bytes()).unwrap();
            let mut raw = String::new();
            s.read_to_string(&mut raw).unwrap();
            let status = raw
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            assert_eq!(
                status, 503,
                "expected 503 Service Unavailable on {path} when C0 is unreachable, got: {raw}"
            );
        }

        api.shutdown();
    }

    #[test]
    fn exponential_retry_backoff_spans_raft_election_window() {
        let base = DEFAULT_RETRY_BACKOFF;
        assert_eq!(exponential_retry_delay(base, 0), Duration::from_millis(25));
        assert_eq!(exponential_retry_delay(base, 1), Duration::from_millis(50));
        assert_eq!(exponential_retry_delay(base, 2), Duration::from_millis(100));
        assert_eq!(exponential_retry_delay(base, 3), Duration::from_millis(200));
        assert_eq!(exponential_retry_delay(base, 4), Duration::from_millis(250));
        let total: Duration = (0..DEFAULT_MAX_LEADER_ATTEMPTS.saturating_sub(1))
            .map(|p| exponential_retry_delay(base, p))
            .sum();
        assert!(
            total >= Duration::from_secs(2),
            "retry budget {total:?} must cover Raft election + check_quorum window"
        );
    }

    #[test]
    fn worker_listing_routes_surface_tunnel_addr_beside_endpoint() {
        use crate::{ApiBackend, ApiConfig, ApiServer};
        use rvisor_infra_log::{ShardLog, SharedShardLog};
        use rvisor_protocol::LeaderTerm;
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let send_get = |addr: SocketAddr, path: &str, accept: &str| -> (u16, String) {
            let mut s = TcpStream::connect(addr).expect("connect api");
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: {accept}\r\nConnection: close\r\n\r\n"
            );
            s.write_all(req.as_bytes()).unwrap();
            let mut raw = String::new();
            s.read_to_string(&mut raw).unwrap();
            let status = raw
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            let body = raw
                .split_once("\r\n\r\n")
                .map(|(_, b)| b.to_owned())
                .unwrap_or_default();
            (status, body)
        };

        // 1. Membership-backed routes (/v1/workers JSON + text, /v1/frontend/workers JSON).
        let bound = MembershipNode::bind_ephemeral().expect("bind raft");
        let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
        let node = Arc::new(
            MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
                .expect("spawn membership"),
        );
        let dl = Instant::now() + Duration::from_secs(5);
        while !node.is_leader() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(node.is_leader());

        let mut with_tunnel = sample_join("w-with-tunnel", 41001, false);
        with_tunnel.tunnel_addr = "10.0.0.7:45000".into();
        node.join_with_locality(
            with_tunnel,
            MembershipLocality::new("us-west-2", "us-west-2a", "vpc-1"),
        )
        .expect("join with tunnel");

        let without_tunnel = sample_join("w-no-tunnel", 41002, false);
        node.join_with_locality(
            without_tunnel,
            MembershipLocality::new("us-west-2", "us-west-2b", "vpc-1"),
        )
        .expect("join without tunnel");

        let bridge = MembershipApiBridge::from_node(Arc::clone(&node));
        let views = bridge
            .list_membership_workers()
            .expect("list membership views");
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].tunnel_addr, "10.0.0.7:45000");
        assert_eq!(views[0].to_worker_summary().tunnel_addr, "10.0.0.7:45000");
        assert_eq!(views[1].tunnel_addr, "");

        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let mut mem_api = ApiServer::start(
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
                .with_membership(bridge),
        )
        .expect("start mem api");

        for path in ["/v1/workers", "/v1/frontend/workers"] {
            let (status, body) = send_get(mem_api.local_addr(), path, "application/json");
            assert_eq!(status, 200, "membership {path} JSON: {body}");
            let parsed = crate::json::parse_json(&body).expect("parse membership JSON");
            let workers = parsed
                .as_object()
                .and_then(|o| o.get("workers"))
                .and_then(|v| v.as_array())
                .expect("workers array");
            assert_eq!(workers.len(), 2);
            let w0 = workers[0].as_object().expect("worker 0 object");
            let w1 = workers[1].as_object().expect("worker 1 object");
            assert_eq!(
                w0.get("endpoint").and_then(|v| v.as_str()),
                Some("127.0.0.1:41001")
            );
            assert_eq!(
                w0.get("tunnel_addr").and_then(|v| v.as_str()),
                Some("10.0.0.7:45000")
            );
            assert_eq!(
                w1.get("endpoint").and_then(|v| v.as_str()),
                Some("127.0.0.1:41002")
            );
            assert_eq!(w1.get("tunnel_addr"), None);
        }
        let (status, text_body) = send_get(mem_api.local_addr(), "/v1/workers", "text/plain");
        assert_eq!(status, 200, "membership /v1/workers text: {text_body}");
        assert!(
            text_body.contains("endpoint=127.0.0.1:41001 tunnel_addr=10.0.0.7:45000 arch="),
            "expected tunnel_addr beside endpoint in text output: {text_body}"
        );
        assert!(
            text_body.contains("endpoint=127.0.0.1:41002 arch="),
            "empty tunnel_addr must be omitted in text output: {text_body}"
        );
        mem_api.shutdown();

        // 2. Backend (WorkerSummary)-backed routes (/v1/workers JSON + text, /v1/frontend/workers JSON).
        let log2 = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        log2.register_worker(WorkerSummary {
            worker_id: 1,
            identity: "w-sum-tunnel".into(),
            listen_addr: "127.0.0.1:42001".into(),
            tunnel_addr: "[fd00::7]:45000".into(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 8000,
            free_cpu_millis: 8000,
            total_memory_mib: 16384,
            free_memory_mib: 16384,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });
        log2.register_worker(WorkerSummary {
            worker_id: 2,
            identity: "w-sum-none".into(),
            listen_addr: "127.0.0.1:42002".into(),
            tunnel_addr: String::new(),
            arch: HostArch::Arm64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 4000,
            free_cpu_millis: 4000,
            total_memory_mib: 8192,
            free_memory_mib: 8192,
            reclaimable: true,
            draining: false,
            active_jobs: 0,
        });

        let mut backend_api = ApiServer::start(ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log2),
        ))
        .expect("start backend api");

        for path in ["/v1/workers", "/v1/frontend/workers"] {
            let (status, body) = send_get(backend_api.local_addr(), path, "application/json");
            assert_eq!(status, 200, "backend {path} JSON: {body}");
            let parsed = crate::json::parse_json(&body).expect("parse backend JSON");
            let workers = parsed
                .as_object()
                .and_then(|o| o.get("workers"))
                .and_then(|v| v.as_array())
                .expect("workers array");
            assert_eq!(workers.len(), 2);
            let w0 = workers[0].as_object().expect("worker 0 object");
            let w1 = workers[1].as_object().expect("worker 1 object");
            assert_eq!(
                w0.get("endpoint").and_then(|v| v.as_str()),
                Some("127.0.0.1:42001")
            );
            assert_eq!(
                w0.get("tunnel_addr").and_then(|v| v.as_str()),
                Some("[fd00::7]:45000")
            );
            assert_eq!(
                w1.get("endpoint").and_then(|v| v.as_str()),
                Some("127.0.0.1:42002")
            );
            assert_eq!(w1.get("tunnel_addr"), None);
        }
        let (status, text_body) = send_get(backend_api.local_addr(), "/v1/workers", "text/plain");
        assert_eq!(status, 200, "backend /v1/workers text: {text_body}");
        assert!(
            text_body.contains("endpoint=127.0.0.1:42001 tunnel_addr=[fd00::7]:45000 arch="),
            "expected tunnel_addr beside endpoint in backend text output: {text_body}"
        );
        assert!(
            text_body.contains("endpoint=127.0.0.1:42002 arch="),
            "empty tunnel_addr must be omitted in backend text output: {text_body}"
        );
        backend_api.shutdown();
    }
}
