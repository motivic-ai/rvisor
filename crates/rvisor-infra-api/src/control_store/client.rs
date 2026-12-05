//! Unified mTLS `api`-role [`ControlStore`] client over `rvisor-infra-data` (`rvisor.control`).

use std::collections::HashMap;
use std::fmt;
use std::net::ToSocketAddrs;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use rvisor_infra_data::{
    CreateOrOpenReq, CreateOrOpenResp, DataClient, DataError, DictScanResp, FLAG_STALE_OK,
    LockAcquireResp, LockMode, LockRenewResp, ObjectKind, ObjectScanResp, QueuePeekResp,
};
use rvisor_infra_svid::{PeerPolicy, SvidRoleKind, build_mtls_client_config};

use crate::mtls::ApiMtlsConfig;

use super::CONTROL_NAMESPACE;

/// Default per-RPC timeout on pooled `ControlStore` connections.
pub const DEFAULT_CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Default failover retry budget across leader redirects and transient disconnects.
pub const DEFAULT_CONTROL_FAILOVER_BUDGET: Duration = Duration::from_millis(2_500);

const INITIAL_BACKOFF: Duration = Duration::from_millis(15);
const MAX_BACKOFF: Duration = Duration::from_millis(200);
const MAX_IDLE_CLIENTS: usize = 16;
const DICT_KEYS_PAGE_LIMIT: u32 = 1024;
const DICT_GET_BATCH_SIZE: usize = 64;

/// Owned `(key, value)` pairs returned by a bounded `Dict` prefix scan.
pub type DictEntries = Vec<(Vec<u8>, Vec<u8>)>;

/// Errors returned by [`ControlStore`] and history / revocation operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlStoreError {
    Unavailable(String),
    InvalidConfig(String),
    Encoding(String),
    Blob(String),
    CasMismatch { current: Option<Vec<u8>> },
    NotFound(String),
    KindMismatch(String),
    InvalidArgument(String),
    Unauthorized(String),
}

impl fmt::Display for ControlStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "control store unavailable: {msg}"),
            Self::InvalidConfig(msg) => write!(f, "invalid control store configuration: {msg}"),
            Self::Encoding(msg) => write!(f, "control store encoding error: {msg}"),
            Self::Blob(msg) => write!(f, "control store blob error: {msg}"),
            Self::CasMismatch { .. } => f.write_str("control store compare-and-set mismatch"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::KindMismatch(msg) => write!(f, "kind mismatch: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::Unauthorized(msg) => write!(f, "unauthorized: {msg}"),
        }
    }
}

impl std::error::Error for ControlStoreError {}

impl From<rvisor_blob::BlobError> for ControlStoreError {
    fn from(err: rvisor_blob::BlobError) -> Self {
        Self::Blob(err.to_string())
    }
}

/// Configuration for [`ControlStore`].
#[derive(Clone)]
pub struct ControlStoreConfig {
    /// One or more `rvisor-infra-data` endpoints (`host:port` or `unix:///path`).
    pub data_addrs: Vec<String>,
    /// Reserved control-plane namespace (defaults to [`CONTROL_NAMESPACE`], `"rvisor.control"`).
    pub namespace: String,
    /// Optional TLS 1.3 mTLS client config presenting an `SvidRoleKind::Api` leaf SVID.
    /// When `None`, connects over plaintext TCP or Unix sockets.
    pub tls_config: Option<Arc<ClientConfig>>,
    /// Optional TLS SNI server name override (defaults to `rvisor-data.internal`).
    pub tls_server_name: Option<String>,
    /// Per-RPC read/write timeout on pooled connections.
    pub rpc_timeout: Duration,
    /// Overall retry budget across leader redirects and transient disconnects.
    pub failover_budget: Duration,
}

impl fmt::Debug for ControlStoreConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlStoreConfig")
            .field("data_addrs", &self.data_addrs)
            .field("namespace", &self.namespace)
            .field(
                "tls_config",
                &self.tls_config.as_ref().map(|_| "<mtls-api>"),
            )
            .field("tls_server_name", &self.tls_server_name)
            .field("rpc_timeout", &self.rpc_timeout)
            .field("failover_budget", &self.failover_budget)
            .finish()
    }
}

impl ControlStoreConfig {
    /// Create a plaintext [`ControlStoreConfig`] targeting `data_addrs` in `rvisor.control`.
    pub fn new(data_addrs: Vec<String>) -> Self {
        Self {
            data_addrs,
            namespace: CONTROL_NAMESPACE.to_owned(),
            tls_config: None,
            tls_server_name: None,
            rpc_timeout: DEFAULT_CONTROL_RPC_TIMEOUT,
            failover_budget: DEFAULT_CONTROL_FAILOVER_BUDGET,
        }
    }

    /// Attach an explicit `rustls::ClientConfig` for mTLS connections to `rvisor-infra-data`.
    pub fn with_tls_config(mut self, tls_config: Arc<ClientConfig>) -> Self {
        self.tls_config = Some(tls_config);
        self
    }

    /// Build and attach an `SvidRoleKind::Api` mTLS `ClientConfig` from [`ApiMtlsConfig`],
    /// authenticating `rvisor-infra-data` servers (`SvidRoleKind::Log`) in the configured
    /// trust domain and optional region.
    pub fn with_api_mtls(mut self, mtls: &ApiMtlsConfig) -> Result<Self, ControlStoreError> {
        let peer_policy = match mtls.region.as_deref() {
            Some(region) => PeerPolicy::roles_in_region(
                mtls.trust_domain.clone(),
                region.to_owned(),
                [SvidRoleKind::Log],
            ),
            None => {
                PeerPolicy::roles_in_trust_domain(mtls.trust_domain.clone(), [SvidRoleKind::Log])
            }
        };
        let tls_cfg = build_mtls_client_config(
            Arc::clone(&mtls.resolver),
            mtls.trust_bundle.clone(),
            peer_policy,
        )
        .map_err(|e| {
            ControlStoreError::InvalidConfig(format!("failed to build data mTLS config: {e}"))
        })?;
        self.tls_config = Some(tls_cfg);
        Ok(self)
    }

    /// Override the TLS SNI server name used on outbound mTLS connections.
    pub fn with_tls_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.tls_server_name = Some(server_name.into());
        self
    }

    /// Override the per-RPC timeout.
    pub const fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    /// Override the leader-failover retry budget.
    pub const fn with_failover_budget(mut self, budget: Duration) -> Self {
        self.failover_budget = budget;
        self
    }
}

struct PooledClient {
    addr: String,
    client: DataClient,
}

#[derive(Default)]
struct PoolState {
    preferred_leader: Option<String>,
    idle: Vec<PooledClient>,
    objects: HashMap<(ObjectKind, String), u64>,
    next_seed_idx: usize,
}

struct ControlStoreInner {
    cfg: ControlStoreConfig,
    pool: Mutex<PoolState>,
}

/// Thread-safe, cheaply cloneable unified `api`-role client over `rvisor-infra-data`
/// (`rvisor.control`).
///
/// Pools unary RPC connections with leader-redirect tracking, exposes dedicated connections
/// for long-poll `DictChanges` watchers, and supports both mTLS (`SvidRoleKind::Api`) and
/// plaintext endpoints.
#[derive(Clone)]
pub struct ControlStore {
    inner: Arc<ControlStoreInner>,
}

impl fmt::Debug for ControlStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlStore")
            .field("cfg", &self.inner.cfg)
            .finish()
    }
}

impl ControlStore {
    /// Construct a new [`ControlStore`] from `config`.
    pub fn new(config: ControlStoreConfig) -> Result<Self, ControlStoreError> {
        if config.data_addrs.is_empty() {
            return Err(ControlStoreError::InvalidConfig(
                "at least one --data-addr endpoint is required".to_owned(),
            ));
        }
        if config.namespace.trim().is_empty() {
            return Err(ControlStoreError::InvalidConfig(
                "control store namespace must not be empty".to_owned(),
            ));
        }
        Ok(Self {
            inner: Arc::new(ControlStoreInner {
                cfg: config,
                pool: Mutex::new(PoolState::default()),
            }),
        })
    }

    /// Return the configured control namespace (default `"rvisor.control"`).
    pub fn namespace(&self) -> &str {
        &self.inner.cfg.namespace
    }

    /// Return whether outbound `rvisor-infra-data` connections use mTLS.
    pub fn is_mtls(&self) -> bool {
        self.inner.cfg.tls_config.is_some()
    }

    /// Return the configured `rvisor-infra-data` seed endpoints.
    pub fn data_addrs(&self) -> &[String] {
        &self.inner.cfg.data_addrs
    }

    fn connect_addr(
        &self,
        addr: &str,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) -> Result<DataClient, DataError> {
        let client = match &self.inner.cfg.tls_config {
            Some(tls_cfg) => {
                let sa = addr.to_socket_addrs()?.next().ok_or_else(|| {
                    DataError::InvalidArgument(format!("cannot resolve '{addr}'"))
                })?;
                match &self.inner.cfg.tls_server_name {
                    Some(host) => {
                        DataClient::connect_tcp_tls_with_host(sa, Arc::clone(tls_cfg), host)?
                    }
                    None => DataClient::connect_tcp_tls_default_name(sa, Arc::clone(tls_cfg))?,
                }
            }
            None => DataClient::connect_str(addr)?,
        };
        client.set_timeouts(read_timeout, write_timeout)?;
        Ok(client)
    }

    /// Open a dedicated unpooled [`DataClient`] connection (used by long-poll `DictChanges`
    /// watchers so blocking waits never starve pooled unary RPCs).
    pub fn connect_dedicated(
        &self,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) -> Result<(String, DataClient), ControlStoreError> {
        let candidates = self.candidate_addrs();
        let mut last_err = String::new();
        for addr in candidates {
            match self.connect_addr(&addr, read_timeout, write_timeout) {
                Ok(client) => return Ok((addr, client)),
                Err(err) => {
                    last_err = format!("{addr}: {err}");
                }
            }
        }
        Err(ControlStoreError::Unavailable(last_err))
    }

    fn candidate_addrs(&self) -> Vec<String> {
        let mut guard = self.inner.pool.lock().unwrap_or_else(|e| e.into_inner());
        let mut list = Vec::with_capacity(self.inner.cfg.data_addrs.len() + 1);
        if let Some(ref preferred) = guard.preferred_leader {
            list.push(preferred.clone());
        }
        let seeds = &self.inner.cfg.data_addrs;
        if !seeds.is_empty() {
            let start = guard.next_seed_idx % seeds.len();
            guard.next_seed_idx = guard.next_seed_idx.wrapping_add(1);
            for offset in 0..seeds.len() {
                let addr = &seeds[(start + offset) % seeds.len()];
                if !list.iter().any(|existing| existing == addr) {
                    list.push(addr.clone());
                }
            }
        }
        list
    }

    fn checkout_or_connect(&self) -> Result<PooledClient, String> {
        {
            let mut guard = self.inner.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref preferred) = guard.preferred_leader {
                if let Some(pos) = guard.idle.iter().position(|c| &c.addr == preferred) {
                    return Ok(guard.idle.swap_remove(pos));
                }
            } else if let Some(pooled) = guard.idle.pop() {
                return Ok(pooled);
            }
        }

        let candidates = self.candidate_addrs();
        if candidates.is_empty() {
            return Err("no data service addresses configured".to_owned());
        }
        let timeout = Some(self.inner.cfg.rpc_timeout);
        let mut last_err = String::new();
        for addr in candidates {
            match self.connect_addr(&addr, timeout, timeout) {
                Ok(client) => return Ok(PooledClient { addr, client }),
                Err(err) => last_err = format!("{addr}: {err}"),
            }
        }
        Err(last_err)
    }

    fn return_client(&self, pooled: PooledClient) {
        let mut guard = self.inner.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.preferred_leader = Some(pooled.addr.clone());
        if guard.idle.len() < MAX_IDLE_CLIENTS {
            guard.idle.push(pooled);
        }
    }

    pub(crate) fn note_not_leader(&self, failed_addr: &str, leader_addr: &str) {
        let mut guard = self.inner.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.idle.clear();
        let trimmed = leader_addr.trim();
        if !trimmed.is_empty() {
            guard.preferred_leader = Some(trimmed.to_owned());
        } else if guard.preferred_leader.as_deref() == Some(failed_addr) {
            guard.preferred_leader = None;
        }
    }

    pub(crate) fn note_transport_failure(&self, failed_addr: &str) {
        let mut guard = self.inner.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.idle.clear();
        if guard.preferred_leader.as_deref() == Some(failed_addr) {
            guard.preferred_leader = None;
        }
    }

    /// Record a `DataError` observed on a dedicated unpooled connection so subsequent
    /// [`Self::connect_dedicated`] calls follow Raft leader redirects or rotate away
    /// from a demoted/unreachable endpoint instead of looping on a stale `preferred_leader`.
    pub(crate) fn note_dedicated_error(&self, failed_addr: &str, err: &DataError) {
        match err {
            DataError::NotLeader { leader_addr, .. } => {
                self.note_not_leader(failed_addr, leader_addr);
            }
            DataError::Io(_)
            | DataError::Draining(_)
            | DataError::Timeout(_)
            | DataError::InternalError(_) => {
                self.note_transport_failure(failed_addr);
            }
            _ => {}
        }
    }

    fn clear_cached_object(&self, kind: ObjectKind, name: &str) {
        let mut guard = self.inner.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.objects.remove(&(kind, name.to_owned()));
    }

    fn ensure_object_on(
        &self,
        pooled: &mut PooledClient,
        req: &CreateOrOpenReq,
    ) -> Result<u64, DataError> {
        let cache_key = (req.kind, req.name.clone());
        if let Some(&id) = self
            .inner
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .objects
            .get(&cache_key)
        {
            return Ok(id);
        }
        let resp = pooled.client.create_or_open(req)?;
        let mut guard = self.inner.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.objects.insert(cache_key, resp.object_id);
        guard.preferred_leader = Some(pooled.addr.clone());
        Ok(resp.object_id)
    }

    fn run_with_object<T, F>(&self, req: &CreateOrOpenReq, mut op: F) -> Result<T, DataError>
    where
        F: FnMut(&mut PooledClient, u64) -> Result<T, DataError>,
    {
        let deadline = Instant::now() + self.inner.cfg.failover_budget;
        let mut backoff = INITIAL_BACKOFF;

        loop {
            let mut pooled = match self.checkout_or_connect() {
                Ok(c) => c,
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(DataError::Io(err));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };

            let step = match self.ensure_object_on(&mut pooled, req) {
                Ok(oid) => op(&mut pooled, oid),
                Err(err) => Err(err),
            };

            match step {
                Ok(val) => {
                    self.return_client(pooled);
                    return Ok(val);
                }
                Err(DataError::NotFound(_)) => {
                    self.clear_cached_object(req.kind, &req.name);
                    self.return_client(pooled);
                    if Instant::now() >= deadline {
                        return Err(DataError::NotFound(format!(
                            "{} object '{}' disappeared",
                            self.inner.cfg.namespace, req.name
                        )));
                    }
                }
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    let has_hint = !leader_addr.trim().is_empty() && leader_addr != pooled.addr;
                    self.note_not_leader(&pooled.addr, &leader_addr);
                    if Instant::now() >= deadline {
                        return Err(DataError::NotLeader {
                            leader_addr,
                            msg: "control store has no reachable leader".to_owned(),
                        });
                    }
                    if !has_hint {
                        thread::sleep(backoff);
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                }
                Err(DataError::Draining(msg)) => {
                    self.note_transport_failure(&pooled.addr);
                    if Instant::now() >= deadline {
                        return Err(DataError::Draining(msg));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(err) if err.outcome_unknown() => {
                    self.note_transport_failure(&pooled.addr);
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(err) => {
                    self.return_client(pooled);
                    return Err(err);
                }
            }
        }
    }

    fn dict_req(
        &self,
        name: &str,
        capacity: u64,
        ttl_ms: u64,
        durable_default: bool,
    ) -> CreateOrOpenReq {
        let mut req = CreateOrOpenReq::named(ObjectKind::Dict, &self.inner.cfg.namespace, name);
        req.capacity = capacity;
        req.ttl_ms = ttl_ms;
        req.durable_default = durable_default;
        req
    }

    fn lock_req(&self, name: &str) -> CreateOrOpenReq {
        CreateOrOpenReq::named(ObjectKind::Lock, &self.inner.cfg.namespace, name)
    }

    /// Ensure a (possibly bounded + TTL) `Dict` exists in `rvisor.control` and return its
    /// `object_id`.
    pub fn ensure_dict(
        &self,
        name: &str,
        capacity: u64,
        ttl_ms: u64,
        durable_default: bool,
    ) -> Result<u64, ControlStoreError> {
        let req = self.dict_req(name, capacity, ttl_ms, durable_default);
        self.run_with_object(&req, |_pooled, oid| Ok(oid))
            .map_err(|e| ControlStoreError::Unavailable(e.to_string()))
    }

    /// Write a single `(key, value)` entry into a bounded/TTL `Dict` in `rvisor.control`.
    pub fn dict_put_bounded(
        &self,
        dict_name: &str,
        capacity: u64,
        ttl_ms: u64,
        key: &[u8],
        value: &[u8],
        durable: bool,
    ) -> Result<u64, ControlStoreError> {
        let req = self.dict_req(dict_name, capacity, ttl_ms, durable);
        self.run_with_object(&req, |pooled, oid| {
            let (ver, _written) = pooled.client.dict_put(oid, &[(key, value)], durable)?;
            Ok(ver)
        })
        .map_err(|e| ControlStoreError::Unavailable(e.to_string()))
    }

    /// Write a batch of `(key, value)` entries into a bounded/TTL `Dict` in `rvisor.control`.
    pub fn dict_put_batch_bounded(
        &self,
        dict_name: &str,
        capacity: u64,
        ttl_ms: u64,
        pairs: &[(Vec<u8>, Vec<u8>)],
        durable: bool,
    ) -> Result<u64, ControlStoreError> {
        if pairs.is_empty() {
            return Ok(0);
        }
        let req = self.dict_req(dict_name, capacity, ttl_ms, durable);
        self.run_with_object(&req, |pooled, oid| {
            let (ver, _written) = pooled.client.dict_put(oid, pairs, durable)?;
            Ok(ver)
        })
        .map_err(|e| ControlStoreError::Unavailable(e.to_string()))
    }

    /// Read a single key from a bounded/TTL `Dict` in `rvisor.control`.
    pub fn dict_get_bounded(
        &self,
        dict_name: &str,
        capacity: u64,
        ttl_ms: u64,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, ControlStoreError> {
        let req = self.dict_req(dict_name, capacity, ttl_ms, false);
        self.run_with_object(&req, |pooled, oid| {
            let mut items = pooled.client.dict_get(oid, &[key], false)?;
            Ok(items.pop().flatten().map(|item| item.value))
        })
        .map_err(|e| ControlStoreError::Unavailable(e.to_string()))
    }

    /// Write a single `(key, value)` entry into an unbounded `Dict` in `rvisor.control`.
    pub fn dict_put(
        &self,
        dict_name: &str,
        key: &[u8],
        value: &[u8],
        durable: bool,
    ) -> Result<u64, ControlStoreError> {
        self.dict_put_bounded(dict_name, 0, 0, key, value, durable)
    }

    /// Read a single key from an unbounded `Dict` in `rvisor.control`.
    pub fn dict_get(
        &self,
        dict_name: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, ControlStoreError> {
        self.dict_get_bounded(dict_name, 0, 0, key)
    }

    /// Delete `key` from `dict_name` in `rvisor.control`.
    pub fn dict_delete(
        &self,
        dict_name: &str,
        key: &[u8],
        durable: bool,
    ) -> Result<u64, ControlStoreError> {
        let req = self.dict_req(dict_name, 0, 0, durable);
        self.run_with_object(&req, |pooled, oid| {
            let (_deleted, ver) = pooled.client.dict_delete(oid, &[key], durable)?;
            Ok(ver)
        })
        .map_err(|e| ControlStoreError::Unavailable(e.to_string()))
    }

    /// Atomically compare-and-set `key` in `dict_name`.
    pub fn dict_cas(
        &self,
        dict_name: &str,
        key: &[u8],
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
        durable: bool,
    ) -> Result<(), ControlStoreError> {
        let req = self.dict_req(dict_name, 0, 0, durable);
        let resp = self
            .run_with_object(&req, |pooled, oid| {
                pooled
                    .client
                    .dict_cas(oid, key, expected, new_value, durable)
            })
            .map_err(|e| ControlStoreError::Unavailable(e.to_string()))?;
        if resp.swapped {
            Ok(())
        } else {
            Err(ControlStoreError::CasMismatch {
                current: resp.current,
            })
        }
    }

    /// Scan all `(key, value)` pairs matching `prefix` from a bounded/TTL `Dict` in
    /// `rvisor.control` (up to `limit` entries).
    pub fn dict_scan_prefix(
        &self,
        dict_name: &str,
        capacity: u64,
        ttl_ms: u64,
        prefix: &[u8],
        limit: usize,
    ) -> Result<DictEntries, ControlStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let req = self.dict_req(dict_name, capacity, ttl_ms, false);
        self.run_with_object(&req, |pooled, oid| {
            let mut keys = Vec::new();
            let mut cursor = 0u64;
            loop {
                let page_lim = DICT_KEYS_PAGE_LIMIT.min((limit - keys.len()).max(1) as u32);
                let page = pooled
                    .client
                    .dict_keys(oid, prefix, cursor, page_lim, false)?;
                keys.extend(page.keys);
                if page.done || keys.len() >= limit {
                    break;
                }
                cursor = page.next_cursor;
            }
            keys.truncate(limit);

            let mut out = Vec::with_capacity(keys.len());
            for chunk in keys.chunks(DICT_GET_BATCH_SIZE) {
                let vals = pooled.client.dict_get(oid, chunk, false)?;
                for (k, v_opt) in chunk.iter().zip(vals) {
                    if let Some(item) = v_opt {
                        out.push((k.clone(), item.value));
                    }
                }
            }
            Ok(out)
        })
        .map_err(|e| ControlStoreError::Unavailable(e.to_string()))
    }

    /// Acquire an exclusive distributed lease lock named `name` in `rvisor.control`.
    pub fn lock_acquire(
        &self,
        name: &str,
        holder_id: &str,
        ttl_ms: u64,
        wait_ms: u32,
    ) -> Result<LockAcquireResp, DataError> {
        let req = self.lock_req(name);
        self.run_with_object(&req, |pooled, oid| {
            pooled
                .client
                .lock_acquire(oid, holder_id, LockMode::Exclusive, ttl_ms, wait_ms)
        })
    }

    /// Renew an existing distributed lease lock named `name` in `rvisor.control`.
    pub fn lock_renew(
        &self,
        name: &str,
        holder_id: &str,
        fencing_token: u64,
        ttl_ms: u64,
    ) -> Result<LockRenewResp, DataError> {
        let req = self.lock_req(name);
        self.run_with_object(&req, |pooled, oid| {
            pooled
                .client
                .lock_renew(oid, holder_id, fencing_token, ttl_ms)
        })
    }

    /// Release an existing distributed lease lock named `name` in `rvisor.control`.
    pub fn lock_release(
        &self,
        name: &str,
        holder_id: &str,
        fencing_token: u64,
    ) -> Result<u32, DataError> {
        let req = self.lock_req(name);
        self.run_with_object(&req, |pooled, oid| {
            pooled.client.lock_release(oid, holder_id, fencing_token)
        })
    }

    fn run_browse_op<T, F>(&self, mut op: F) -> Result<T, ControlStoreError>
    where
        F: FnMut(&mut PooledClient) -> Result<T, DataError>,
    {
        let deadline = Instant::now() + self.inner.cfg.failover_budget;
        let mut backoff = INITIAL_BACKOFF;

        loop {
            let mut pooled = match self.checkout_or_connect() {
                Ok(c) => c,
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(ControlStoreError::Unavailable(err));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };

            match op(&mut pooled) {
                Ok(val) => {
                    self.return_client(pooled);
                    return Ok(val);
                }
                Err(DataError::NotFound(msg)) => {
                    self.return_client(pooled);
                    return Err(ControlStoreError::NotFound(msg));
                }
                Err(DataError::KindMismatch(msg)) => {
                    self.return_client(pooled);
                    return Err(ControlStoreError::KindMismatch(msg));
                }
                Err(DataError::InvalidArgument(msg)) => {
                    self.return_client(pooled);
                    return Err(ControlStoreError::InvalidArgument(msg));
                }
                Err(DataError::Unauthorized(msg)) => {
                    self.return_client(pooled);
                    return Err(ControlStoreError::Unauthorized(msg));
                }
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    let has_hint = !leader_addr.trim().is_empty() && leader_addr != pooled.addr;
                    self.note_not_leader(&pooled.addr, &leader_addr);
                    if Instant::now() >= deadline {
                        return Err(ControlStoreError::Unavailable(
                            "data store has no reachable leader".to_owned(),
                        ));
                    }
                    if !has_hint {
                        thread::sleep(backoff);
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                }
                Err(DataError::Draining(msg)) => {
                    self.note_transport_failure(&pooled.addr);
                    if Instant::now() >= deadline {
                        return Err(ControlStoreError::Unavailable(msg));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(err) if err.outcome_unknown() => {
                    self.note_transport_failure(&pooled.addr);
                    if Instant::now() >= deadline {
                        return Err(ControlStoreError::Unavailable(err.to_string()));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(err) => {
                    self.return_client(pooled);
                    return Err(ControlStoreError::Unavailable(err.to_string()));
                }
            }
        }
    }

    /// Scan objects in `namespace` (`#1580`), optionally filtered by `kind_filter` (`0` = any),
    /// `name_prefix`, and cursor `after_name`.
    pub fn object_scan(
        &self,
        namespace: &str,
        kind_filter: u8,
        name_prefix: &str,
        after_name: Option<&str>,
        limit: u32,
        stale_ok: bool,
    ) -> Result<ObjectScanResp, ControlStoreError> {
        let kind_opt = if kind_filter == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_filter).ok_or_else(|| {
                ControlStoreError::InvalidArgument(format!("unknown object kind {kind_filter}"))
            })?)
        };
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.run_browse_op(|pooled| {
            pooled.client.object_scan_with_flags(
                namespace,
                kind_opt,
                name_prefix,
                after_name,
                limit,
                flags,
            )
        })
    }

    /// Open an existing object by `(namespace, name)` without creating it (`#1580`).
    /// Pass `kind == 0` to accept any kind.
    pub fn open_object(
        &self,
        namespace: &str,
        name: &str,
        kind: u8,
        stale_ok: bool,
    ) -> Result<CreateOrOpenResp, ControlStoreError> {
        let kind_opt = if kind == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind).ok_or_else(|| {
                ControlStoreError::InvalidArgument(format!("unknown object kind {kind}"))
            })?)
        };
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.run_browse_op(|pooled| {
            pooled
                .client
                .open_object_with_flags(namespace, name, kind_opt, flags)
        })
    }

    /// Read-only lexicographic scan of a `Dict` object with bounded value previews (`#1580`).
    pub fn dict_scan(
        &self,
        object_id: u64,
        prefix: &[u8],
        after_key: Option<&[u8]>,
        limit: u32,
        preview_bytes: u32,
        stale_ok: bool,
    ) -> Result<DictScanResp, ControlStoreError> {
        self.run_browse_op(|pooled| {
            pooled
                .client
                .dict_scan(object_id, prefix, after_key, limit, preview_bytes, stale_ok)
        })
    }

    /// Non-consuming peek of waiting and in-flight entries in a `Queue` object (`#1580`).
    pub fn queue_peek(
        &self,
        object_id: u64,
        after_seq: Option<u64>,
        limit: u32,
        preview_bytes: u32,
        stale_ok: bool,
    ) -> Result<QueuePeekResp, ControlStoreError> {
        self.run_browse_op(|pooled| {
            pooled
                .client
                .queue_peek(object_id, after_seq, limit, preview_bytes, stale_ok)
        })
    }
}

#[cfg(test)]
#[path = "client_test.rs"]
mod tests;
