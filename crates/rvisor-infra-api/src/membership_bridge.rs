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
            spiffe_uri: String::new(),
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
#[path = "membership_bridge_test.rs"]
mod tests;
