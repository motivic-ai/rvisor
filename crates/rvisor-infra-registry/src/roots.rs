//! External GC root provider traits and in-memory test implementations (`A:F18.1`, `B:F13`).

use std::collections::{BTreeMap, HashSet};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use rvisor_blob::{BlobClass, BlobId};
use rvisor_infra_data::{DEFAULT_MAX_BLOB_ROOTS_TOTAL, DataClient};
use rvisor_infra_log::{LiveJobRoot, LogClient, LogMtlsConnector, SharedShardLog};
use rvisor_infra_volume::{
    DEFAULT_MAX_VOLUME_GC_ROOTS, MAX_GC_ROOTS_PAGE, VolumeClient, VolumeError,
};
use rvisor_protocol::JobId;

use crate::error::RegistryError;

/// Source of live job root blobs (manifests, cold-boot specs, and recorded job
/// results) read from log shards' placement tables at mark time (`A:F18.1`).
///
/// Nothing is written per job to the registry; the collector pulls live roots
/// directly from shard placement tables during mark. Any error returned here
/// causes GC to abort fail-closed and delete zero blobs.
pub trait LiveRootSource: Send + Sync {
    /// Return every manifest, spec, and result [`BlobId`] referenced by live or
    /// result-retaining jobs.
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError>;
}

/// Live volume roots reported by the shared volume service at mark time (`B:F13`).
///
/// Both the copy-on-write volume tree root index blobs and any unflushed log tail
/// blobs referenced by pending publishes are treated as GC roots.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VolumeRoots {
    /// Current copy-on-write tree root index blobs (`VolumeTreeNode` / root envelopes).
    pub root_index_blobs: Vec<BlobId>,
    /// Data or index blobs referenced only in the volume log's unflushed tail.
    pub unflushed_tail_blobs: Vec<BlobId>,
}

impl VolumeRoots {
    /// Returns `true` if neither `root_index_blobs` nor `unflushed_tail_blobs` contains any entries.
    pub fn is_empty(&self) -> bool {
        self.root_index_blobs.is_empty() && self.unflushed_tail_blobs.is_empty()
    }

    /// Iterate over all root blobs (both tree root indices and unflushed tail blobs).
    pub fn iter_all(&self) -> impl Iterator<Item = BlobId> + '_ {
        self.root_index_blobs
            .iter()
            .copied()
            .chain(self.unflushed_tail_blobs.iter().copied())
    }
}

/// Source of live volume roots queried at mark time (`B:F13`).
///
/// Any error returned here causes GC to abort fail-closed and delete zero blobs.
pub trait VolumeRootSource: Send + Sync {
    /// Return current live volume tree root index blobs and unflushed log tail blobs.
    fn live_volume_roots(&self) -> Result<VolumeRoots, RegistryError>;
}

#[derive(Default)]
struct InMemoryLiveState {
    jobs: BTreeMap<JobId, Vec<BlobId>>,
    injected_error: Option<String>,
}

/// Thread-safe in-memory [`LiveRootSource`] keyed by [`JobId`], modeling shard placement tables.
#[derive(Default)]
pub struct InMemoryLiveRootSource {
    inner: RwLock<InMemoryLiveState>,
}

impl std::fmt::Debug for InMemoryLiveRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.live_job_count();
        f.debug_struct("InMemoryLiveRootSource")
            .field("live_jobs", &count)
            .finish()
    }
}

impl InMemoryLiveRootSource {
    /// Create an empty live-job root source.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record or replace the live root blobs (manifest / spec / result) for `job_id`.
    pub fn set_job_roots(&self, job_id: JobId, roots: Vec<BlobId>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.jobs.insert(job_id, roots);
    }

    /// Record or replace a single live manifest or spec root for `job_id`.
    pub fn set_job_manifest(&self, job_id: JobId, manifest: BlobId) {
        self.set_job_roots(job_id, vec![manifest]);
    }

    /// Remove `job_id` when the job exits. Returns its previously recorded roots, if any.
    pub fn remove_job(&self, job_id: JobId) -> Option<Vec<BlobId>> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.jobs.remove(&job_id)
    }

    /// Look up the currently recorded roots for `job_id`.
    pub fn job_roots(&self, job_id: JobId) -> Option<Vec<BlobId>> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.jobs.get(&job_id).cloned()
    }

    /// Return the number of currently tracked live jobs.
    pub fn live_job_count(&self) -> usize {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.jobs.len()
    }

    /// Snapshot all live `(JobId, Vec<BlobId>)` entries.
    pub fn snapshot_all(&self) -> Vec<(JobId, Vec<BlobId>)> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .jobs
            .iter()
            .map(|(&id, roots)| (id, roots.clone()))
            .collect()
    }

    /// Inject or clear an error returned by [`LiveRootSource::live_job_roots`] for fail-closed tests.
    pub fn set_error(&self, message: Option<String>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.injected_error = message;
    }
}

impl LiveRootSource for InMemoryLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(msg) = &guard.injected_error {
            return Err(RegistryError::RootSource {
                source: "live_jobs",
                message: msg.clone(),
            });
        }
        let mut out = Vec::new();
        for roots in guard.jobs.values() {
            out.extend_from_slice(roots);
        }
        Ok(out)
    }
}

#[derive(Default)]
struct InMemoryVolumeState {
    volumes: BTreeMap<String, VolumeRoots>,
    standalone: VolumeRoots,
    injected_error: Option<String>,
}

/// Thread-safe in-memory [`VolumeRootSource`] for tests and local standalone servers.
#[derive(Default)]
pub struct InMemoryVolumeRootSource {
    inner: RwLock<InMemoryVolumeState>,
}

impl std::fmt::Debug for InMemoryVolumeRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("InMemoryVolumeRootSource")
            .field("volume_count", &guard.volumes.len())
            .finish()
    }
}

impl InMemoryVolumeRootSource {
    /// Create an empty volume root source.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the standalone (unnamed) volume roots.
    pub fn set_roots(&self, roots: VolumeRoots) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.standalone = roots;
    }

    /// Record or replace the roots for a named volume.
    pub fn set_volume(&self, volume_id: impl Into<String>, roots: VolumeRoots) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.volumes.insert(volume_id.into(), roots);
    }

    /// Remove a named volume from the live root set.
    pub fn remove_volume(&self, volume_id: &str) -> Option<VolumeRoots> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.volumes.remove(volume_id)
    }

    /// Append a root index blob to the standalone volume roots.
    pub fn add_root_index(&self, id: BlobId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.standalone.root_index_blobs.push(id);
    }

    /// Append an unflushed tail blob to the standalone volume roots.
    pub fn add_unflushed_tail(&self, id: BlobId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.standalone.unflushed_tail_blobs.push(id);
    }

    /// Inject or clear an error returned by [`VolumeRootSource::live_volume_roots`] for fail-closed tests.
    pub fn set_error(&self, message: Option<String>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.injected_error = message;
    }
}

impl VolumeRootSource for InMemoryVolumeRootSource {
    fn live_volume_roots(&self) -> Result<VolumeRoots, RegistryError> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(msg) = &guard.injected_error {
            return Err(RegistryError::RootSource {
                source: "volumes",
                message: msg.clone(),
            });
        }

        let mut merged = guard.standalone.clone();
        for vol in guard.volumes.values() {
            merged
                .root_index_blobs
                .extend_from_slice(&vol.root_index_blobs);
            merged
                .unflushed_tail_blobs
                .extend_from_slice(&vol.unflushed_tail_blobs);
        }
        Ok(merged)
    }
}

fn collect_live_job_root_blobs(entries: &[LiveJobRoot], out: &mut Vec<BlobId>) {
    for entry in entries {
        if let Some(id) = entry.manifest_blob
            && id.digest != [0u8; 32]
        {
            out.push(id);
        }
        if let Some(id) = entry.spec_blob
            && id.digest != [0u8; 32]
        {
            out.push(id);
        }
        if let Some(id) = entry.result_blob
            && id.digest != [0u8; 32]
        {
            out.push(id);
        }
    }
}

/// In-process [`LiveRootSource`] backed directly by one or more `rvisor-infra-log`
/// [`SharedShardLog`] instances (used for colocated stacks and cross-swath tests).
pub struct ShardLogLiveRootSource {
    shards: Vec<SharedShardLog>,
}

impl std::fmt::Debug for ShardLogLiveRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardLogLiveRootSource")
            .field("shard_count", &self.shards.len())
            .finish()
    }
}

impl ShardLogLiveRootSource {
    /// Wrap a single [`SharedShardLog`].
    pub fn single(shard: SharedShardLog) -> Self {
        Self {
            shards: vec![shard],
        }
    }

    /// Wrap multiple [`SharedShardLog`] shards queried together at mark time.
    pub fn new(shards: Vec<SharedShardLog>) -> Self {
        Self { shards }
    }
}

impl LiveRootSource for ShardLogLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let mut out = Vec::new();
        for shard in &self.shards {
            let entries = shard.live_job_roots();
            collect_live_job_root_blobs(&entries, &mut out);
        }
        Ok(out)
    }
}

struct ShardClientSlot {
    addr: String,
    client: Mutex<Option<LogClient>>,
}

struct LogClientMtls {
    server_name: String,
    connector: LogMtlsConnector,
}

/// RPC-backed [`LiveRootSource`] querying one or more remote `rvisor-infra-log` servers
/// (`ControlMessage::LiveJobRoots`) at GC mark time (`A:F18.1`).
///
/// Fails closed with [`RegistryError::RootSource`] if ANY configured log shard is unreachable
/// or returns an RPC error, ensuring GC deletes zero blobs during partial log outages.
///
/// When [`Self::with_mtls`] is configured, all shard connections use TLS 1.3 mTLS
/// (`rvisor-infra-svid`) and `unix://` shard addresses fail closed.
pub struct LogClientLiveRootSource {
    shards: Vec<ShardClientSlot>,
    timeout: Duration,
    mtls: Option<LogClientMtls>,
}

impl std::fmt::Debug for LogClientLiveRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let addrs: Vec<&str> = self.shards.iter().map(|s| s.addr.as_str()).collect();
        f.debug_struct("LogClientLiveRootSource")
            .field("addrs", &addrs)
            .field("timeout", &self.timeout)
            .field("tls", &self.is_tls())
            .finish()
    }
}

impl LogClientLiveRootSource {
    /// Default per-shard TCP connect/read timeout (5 seconds).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

    /// Create a [`LogClientLiveRootSource`] targeting a single `host:port` log server.
    pub fn single(addr: impl Into<String>) -> Self {
        Self::new(vec![addr.into()], Self::DEFAULT_TIMEOUT)
    }

    /// Create a [`LogClientLiveRootSource`] targeting one or more `host:port` log shards.
    pub fn new(addrs: Vec<String>, timeout: Duration) -> Self {
        let shards = addrs
            .into_iter()
            .map(|addr| ShardClientSlot {
                addr,
                client: Mutex::new(None),
            })
            .collect();
        Self {
            shards,
            timeout,
            mtls: None,
        }
    }

    /// Enable TLS 1.3 mTLS (`rvisor-infra-svid`) for outbound `rvisor-infra-log`
    /// `LiveJobRoots` connections.
    ///
    /// When set, `unix://` / `unix:` shard addresses fail closed during root collection.
    pub fn with_mtls(
        mut self,
        server_name: impl Into<String>,
        connector: LogMtlsConnector,
    ) -> Self {
        self.mtls = Some(LogClientMtls {
            server_name: server_name.into(),
            connector,
        });
        self
    }

    /// Returns `true` if TLS 1.3 mTLS is enabled for outbound log-shard connections.
    pub fn is_tls(&self) -> bool {
        self.mtls.is_some()
    }

    fn connect_shard(&self, addr: &str) -> Result<LogClient, RegistryError> {
        match &self.mtls {
            None => {
                LogClient::connect(addr, self.timeout).map_err(|err| RegistryError::RootSource {
                    source: "live_jobs",
                    message: format!("failed to connect to log shard {addr}: {err}"),
                })
            }
            Some(mtls) => {
                if addr.starts_with("unix://") || addr.starts_with("unix:") {
                    return Err(RegistryError::RootSource {
                        source: "live_jobs",
                        message: format!(
                            "unix:// log endpoint {addr:?} is incompatible with TLS 1.3 mTLS"
                        ),
                    });
                }
                let resolved: Vec<SocketAddr> = addr
                    .to_socket_addrs()
                    .map_err(|err| RegistryError::RootSource {
                        source: "live_jobs",
                        message: format!("failed to resolve log shard {addr}: {err}"),
                    })?
                    .collect();
                if resolved.is_empty() {
                    return Err(RegistryError::RootSource {
                        source: "live_jobs",
                        message: format!("log shard {addr} resolved to zero socket addresses"),
                    });
                }
                let mut last_err = None;
                for sa in resolved {
                    match LogClient::connect_with_mtls(
                        sa,
                        self.timeout,
                        &mtls.connector,
                        &mtls.server_name,
                    ) {
                        Ok(client) => return Ok(client),
                        Err(err) => last_err = Some(err),
                    }
                }
                let err = last_err.expect("resolved is non-empty");
                Err(RegistryError::RootSource {
                    source: "live_jobs",
                    message: format!("failed to connect to log shard {addr} over mTLS: {err}"),
                })
            }
        }
    }

    fn query_shard(&self, slot: &ShardClientSlot) -> Result<Vec<LiveJobRoot>, RegistryError> {
        let mut guard = slot.client.lock().unwrap_or_else(|e| e.into_inner());

        // Try reusing an existing connection once; on failure, drop and reconnect once.
        if let Some(client) = guard.as_mut() {
            match client.live_job_roots() {
                Ok(roots) => return Ok(roots),
                Err(_) => {
                    *guard = None;
                }
            }
        }

        let mut client = self.connect_shard(&slot.addr)?;
        let roots = client
            .live_job_roots()
            .map_err(|err| RegistryError::RootSource {
                source: "live_jobs",
                message: format!("LiveJobRoots RPC failed on log shard {}: {err}", slot.addr),
            })?;
        *guard = Some(client);
        Ok(roots)
    }
}

impl LiveRootSource for LogClientLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        if self.shards.is_empty() {
            return Err(RegistryError::RootSource {
                source: "live_jobs",
                message: "LogClientLiveRootSource configured with zero log shards".into(),
            });
        }
        let mut out = Vec::new();
        for slot in &self.shards {
            let entries = self.query_shard(slot)?;
            collect_live_job_root_blobs(&entries, &mut out);
        }
        Ok(out)
    }
}

#[derive(Clone)]
struct DataTlsClientConfig {
    server_name: ServerName<'static>,
    client_config: Arc<ClientConfig>,
}

impl std::fmt::Debug for DataTlsClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataTlsClientConfig")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

/// [`LiveRootSource`] backed by live `rvisor-infra-data` members over the `RVDT` `BlobRoots`
/// (`0x000A`) RPC.
///
/// Queries **every** configured member (in Raft mode, every replica must be listed so blobs
/// referenced only by a lagging replica survive GC), unions and deduplicates the returned
/// [`BlobId`]s, and fails closed ([`RegistryError::RootSource`]) if any member is unreachable,
/// times out, returns an error, or exceeds `max_total` spilled roots.
///
/// When [`Self::with_tls_config`] is configured, all member connections use TLS 1.3 mTLS
/// (`rvisor-infra-svid`) and `unix://` member addresses fail closed.
#[derive(Clone, Debug)]
pub struct DataServiceLiveRootSource {
    addrs: Vec<String>,
    timeout: Duration,
    max_total: usize,
    tls: Option<DataTlsClientConfig>,
}

impl DataServiceLiveRootSource {
    /// Default per-member connect/read/write timeout (30 seconds).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Default per-member spilled-blob cap matching `rvisor_infra_data::DEFAULT_MAX_BLOB_ROOTS_TOTAL`.
    pub const DEFAULT_MAX_TOTAL: usize = DEFAULT_MAX_BLOB_ROOTS_TOTAL;

    /// Create a [`DataServiceLiveRootSource`] targeting a single `host:port` data member with
    /// [`Self::DEFAULT_TIMEOUT`] and [`Self::DEFAULT_MAX_TOTAL`].
    pub fn single(addr: impl Into<String>) -> Self {
        Self::new(vec![addr.into()], Self::DEFAULT_TIMEOUT)
    }

    /// Create a [`DataServiceLiveRootSource`] targeting one or more `host:port` data members with
    /// [`Self::DEFAULT_MAX_TOTAL`].
    pub fn new(addrs: Vec<String>, timeout: Duration) -> Self {
        Self::with_max_total(addrs, timeout, Self::DEFAULT_MAX_TOTAL)
    }

    /// Create a [`DataServiceLiveRootSource`] with an explicit per-member `max_total` root cap.
    pub fn with_max_total(addrs: Vec<String>, timeout: Duration, max_total: usize) -> Self {
        Self {
            addrs,
            timeout,
            max_total,
            tls: None,
        }
    }

    /// Enable TLS 1.3 mTLS (`rvisor-infra-svid`) for outbound `rvisor-infra-data` `BlobRoots`
    /// connections.
    ///
    /// When set, `unix://` / `unix:` member addresses fail closed during root collection.
    pub fn with_tls_config(
        mut self,
        server_name: ServerName<'static>,
        client_config: Arc<ClientConfig>,
    ) -> Self {
        self.tls = Some(DataTlsClientConfig {
            server_name,
            client_config,
        });
        self
    }

    /// Returns `true` if TLS 1.3 mTLS is enabled for outbound data-service connections.
    pub fn is_tls(&self) -> bool {
        self.tls.is_some()
    }

    /// Return the configured data-service member addresses.
    pub fn addrs(&self) -> &[String] {
        &self.addrs
    }

    /// Return the per-member spilled-root cap.
    pub fn max_total(&self) -> usize {
        self.max_total
    }

    fn connect_member(&self, addr: &str) -> Result<DataClient, RegistryError> {
        let map_err = |msg: String| RegistryError::RootSource {
            source: "data_blobs",
            message: format!("BlobRoots from data service {addr}: {msg}"),
        };
        match &self.tls {
            None => DataClient::connect_str(addr).map_err(|e| map_err(e.to_string())),
            Some(tls) => {
                if addr.starts_with("unix://") || addr.starts_with("unix:") {
                    return Err(map_err(
                        "unix:// data endpoint is incompatible with TLS 1.3 mTLS".into(),
                    ));
                }
                let sa = addr
                    .to_socket_addrs()
                    .map_err(|e| map_err(format!("resolve failed: {e}")))?
                    .next()
                    .ok_or_else(|| map_err("resolved to zero socket addresses".into()))?;
                DataClient::connect_tcp_tls(
                    sa,
                    Arc::clone(&tls.client_config),
                    tls.server_name.clone(),
                )
                .map_err(|e| map_err(e.to_string()))
            }
        }
    }
}

impl LiveRootSource for DataServiceLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        if self.addrs.is_empty() {
            return Err(RegistryError::RootSource {
                source: "data_blobs",
                message: "DataServiceLiveRootSource configured with zero data-service addresses"
                    .into(),
            });
        }
        let mut out = Vec::new();
        for addr in &self.addrs {
            let mut client = self.connect_member(addr)?;
            let t = Some(self.timeout);
            let roots = client
                .set_timeouts(t, t)
                .and_then(|()| client.blob_roots(self.max_total))
                .map_err(|err| RegistryError::RootSource {
                    source: "data_blobs",
                    message: format!("BlobRoots from data service {addr}: {err}"),
                })?;
            out.extend(roots);
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }
}

/// Combines multiple [`LiveRootSource`] providers (for example [`LogClientLiveRootSource`] or
/// [`ShardLogLiveRootSource`] paired with extra root providers such as data-service spilled
/// roots), deduplicating roots and failing closed if ANY underlying source returns an error.
#[derive(Default)]
pub struct CompositeLiveRootSource {
    sources: Vec<Arc<dyn LiveRootSource>>,
}

impl std::fmt::Debug for CompositeLiveRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeLiveRootSource")
            .field("source_count", &self.sources.len())
            .finish()
    }
}

impl CompositeLiveRootSource {
    /// Create a [`CompositeLiveRootSource`] from an explicit list of providers.
    pub fn new(sources: Vec<Arc<dyn LiveRootSource>>) -> Self {
        Self { sources }
    }

    /// Append an additional [`LiveRootSource`] provider (builder pattern).
    pub fn with_source(mut self, source: Arc<dyn LiveRootSource>) -> Self {
        self.sources.push(source);
        self
    }

    /// Append an additional [`LiveRootSource`] provider in place.
    pub fn push(&mut self, source: Arc<dyn LiveRootSource>) {
        self.sources.push(source);
    }

    /// Return the number of wrapped [`LiveRootSource`] providers.
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// Return `true` if no underlying providers are configured.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

impl LiveRootSource for CompositeLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for src in &self.sources {
            for id in src.live_job_roots()? {
                if seen.insert(id) {
                    out.push(id);
                }
            }
        }
        Ok(out)
    }
}

/// [`VolumeRootSource`] backed by live `rvisor-infra-volume` servers over the paginated
/// `QueryAllGcRoots` RPC (`B:F13`).
///
/// Queries **every** configured server within a single whole-walk deadline (`timeout`), unions
/// and deduplicates the returned [`BlobId`]s, partitions them by [`BlobClass`] (`Index` ->
/// `root_index_blobs`, `Data` -> `unflushed_tail_blobs`), and fails closed
/// ([`RegistryError::RootSource`]) if any server is unreachable, times out, fails protocol
/// negotiation, mutates its `root_set_epoch` across more than `max_retries` walk attempts,
/// returns a corrupt [`BlobTag`], or exceeds the aggregate `max_total` root cap across all
/// configured servers.
///
/// # Multi-server consistency invariant
/// - **Within each volume server**, multi-page walks are atomic with respect to
///   `root_set_epoch`: every `AllGcRoots` page returns the server's monotonic `root_set_epoch`,
///   and if it changes mid-walk the client discards torn partial pages and restarts from
///   `cursor = None` (failing closed after `max_retries`).
/// - **Across configured volume shards**, each entry in `addrs` represents one independent
///   volume shard:
///   - A single address (`host:port`, `[::1]:port`, or `unix:///path`) queries that server directly.
///   - A comma-separated replica list (`n1:p1,n2:p2,n3:p3`) represents a Raft-replicated volume
///     shard: the source follows `NotLeader { leader_hint }` redirects strictly within the
///     configured replica set (SSRF-safe; unconfigured hints are ignored) and fails over across
///     unreachable replicas until the current Raft leader serves a linearizable, consistent
///     `QueryAllGcRoots` walk.
///   - Multiple `addrs` entries remain independent shards whose root sets are unioned within the
///     shared walk deadline and aggregate `max_total` cap (failing closed if any shard fails).
///   - **Cross-shard live migration** between independent volume servers (if ever added) must
///     retain the source volume's roots for at least `grace_period_g + max_walk_time` after
///     handing off to the destination server so a sequential multi-server walk cannot miss a
///     migrated volume.
#[derive(Clone)]
struct VolumeClientTls {
    server_name: ServerName<'static>,
    config: Arc<ClientConfig>,
}

impl std::fmt::Debug for VolumeClientTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeClientTls")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

/// Parse a single `--volume-addr` shard specification into one or more replica endpoints.
///
/// Accepts either a single endpoint (`host:port`, `[::1]:port`, `unix:///path`) or a
/// comma-separated Raft replica list (`n1:p1,n2:p2,n3:p3`). Rejects empty input, empty
/// comma-separated segments, and leading/trailing whitespace on any segment. Deduplicates
/// repeated endpoints while preserving their first-seen order.
pub fn parse_volume_shard_endpoints(raw: &str) -> Result<Vec<String>, RegistryError> {
    if raw.is_empty() {
        return Err(RegistryError::InvalidInput(
            "volume shard address must not be empty".into(),
        ));
    }
    let mut endpoints = Vec::new();
    for segment in raw.split(',') {
        if segment.is_empty() || segment.trim() != segment {
            return Err(RegistryError::InvalidInput(format!(
                "invalid volume shard address {raw:?}: empty or whitespace-padded endpoint"
            )));
        }
        let owned = segment.to_owned();
        if !endpoints.contains(&owned) {
            endpoints.push(owned);
        }
    }
    Ok(endpoints)
}

#[derive(Clone, Debug)]
pub struct VolumeServiceRootSource {
    addrs: Vec<String>,
    preferred_leaders: Vec<Arc<AtomicUsize>>,
    timeout: Duration,
    max_total: usize,
    page_limit: u32,
    max_retries: usize,
    failover_rounds: usize,
    tls: Option<VolumeClientTls>,
}

impl VolumeServiceRootSource {
    /// Default whole-walk timeout covering connect, handshake, and all paginated RPCs (30 s).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Default aggregate GC root cap across all configured volume servers, matching
    /// `rvisor_infra_volume::DEFAULT_MAX_VOLUME_GC_ROOTS`.
    pub const DEFAULT_MAX_TOTAL: usize = DEFAULT_MAX_VOLUME_GC_ROOTS;

    /// Default maximum failover rounds across a Raft volume shard when nodes temporarily report
    /// `NotLeader` during leader election.
    pub const DEFAULT_FAILOVER_ROUNDS: usize = 4;

    /// Create a [`VolumeServiceRootSource`] targeting a single `host:port`, `unix:///path`, or
    /// comma-separated Raft replica list with [`Self::DEFAULT_TIMEOUT`] and
    /// [`Self::DEFAULT_MAX_TOTAL`].
    pub fn single(addr: impl Into<String>) -> Self {
        Self::new(vec![addr.into()], Self::DEFAULT_TIMEOUT)
    }

    /// Create a [`VolumeServiceRootSource`] targeting one or more volume shards with
    /// [`Self::DEFAULT_MAX_TOTAL`].
    pub fn new(addrs: Vec<String>, timeout: Duration) -> Self {
        Self::with_max_total(addrs, timeout, Self::DEFAULT_MAX_TOTAL)
    }

    /// Create a [`VolumeServiceRootSource`] with an explicit aggregate `max_total` root cap
    /// across all configured volume shards.
    pub fn with_max_total(addrs: Vec<String>, timeout: Duration, max_total: usize) -> Self {
        let preferred_leaders = (0..addrs.len())
            .map(|_| Arc::new(AtomicUsize::new(0)))
            .collect();
        Self {
            addrs,
            preferred_leaders,
            timeout,
            max_total,
            page_limit: MAX_GC_ROOTS_PAGE,
            max_retries: VolumeClient::DEFAULT_GC_ROOTS_WALK_RETRIES,
            failover_rounds: Self::DEFAULT_FAILOVER_ROUNDS,
            tls: None,
        }
    }

    /// Override the per-RPC `QueryAllGcRoots` page limit (`1..=MAX_GC_ROOTS_PAGE`).
    pub fn with_page_limit(mut self, page_limit: u32) -> Self {
        self.page_limit = page_limit;
        self
    }

    /// Override the maximum retry count when a server's `root_set_epoch` changes mid-walk.
    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Override the maximum failover rounds across a Raft volume shard during leader elections.
    pub fn with_failover_rounds(mut self, failover_rounds: usize) -> Self {
        self.failover_rounds = failover_rounds;
        self
    }

    /// Enable TLS 1.3 mTLS for all outbound `rvisor-infra-volume` TCP connections.
    ///
    /// When configured, `unix://` / `unix:` endpoints fail closed at query time.
    pub fn with_tls_config(
        mut self,
        server_name: ServerName<'static>,
        tls_config: Arc<ClientConfig>,
    ) -> Self {
        self.tls = Some(VolumeClientTls {
            server_name,
            config: tls_config,
        });
        self
    }

    /// Return `true` when TLS 1.3 mTLS is configured for volume connections.
    pub fn is_tls(&self) -> bool {
        self.tls.is_some()
    }

    /// Return the configured volume-service shard address specifications.
    pub fn addrs(&self) -> &[String] {
        &self.addrs
    }

    /// Return the aggregate GC root cap across all configured volume servers.
    pub fn max_total(&self) -> usize {
        self.max_total
    }

    /// Return the configured per-RPC `QueryAllGcRoots` page limit.
    pub fn page_limit(&self) -> u32 {
        self.page_limit
    }

    /// Return the configured mid-walk `root_set_epoch` retry limit.
    pub fn max_retries(&self) -> usize {
        self.max_retries
    }

    /// Return the configured Raft failover round cap.
    pub fn failover_rounds(&self) -> usize {
        self.failover_rounds
    }

    fn connect_endpoint(
        &self,
        endpoint: &str,
        connect_timeout: Duration,
    ) -> Result<VolumeClient, VolumeError> {
        if connect_timeout.is_zero() {
            return Err(VolumeError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("timed out before connecting to volume service {endpoint}"),
            )));
        }
        let Some(tls) = &self.tls else {
            return VolumeClient::connect_str(endpoint, connect_timeout);
        };

        if endpoint.starts_with("unix://") || endpoint.starts_with("unix:") {
            return Err(VolumeError::InvalidArgument(format!(
                "mTLS is configured for TCP volume endpoints only; unix endpoint {endpoint:?} is not supported"
            )));
        }

        let resolved: Vec<SocketAddr> = endpoint.to_socket_addrs()?.collect();
        if resolved.is_empty() {
            return Err(VolumeError::InvalidArgument(format!(
                "cannot resolve volume address '{endpoint}'"
            )));
        }

        let deadline = Instant::now() + connect_timeout;
        let mut last_err: Option<VolumeError> = None;
        for sa in resolved {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match VolumeClient::connect_tcp_tls_timeout(
                sa,
                remaining,
                tls.server_name.clone(),
                Arc::clone(&tls.config),
            ) {
                Ok(client) => return Ok(client),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            VolumeError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("timed out connecting over mTLS to volume service {endpoint}"),
            ))
        }))
    }

    fn query_shard_roots(
        &self,
        shard_spec: &str,
        preferred: &AtomicUsize,
        remaining_cap: usize,
        walk_deadline: Instant,
    ) -> Result<Vec<BlobId>, RegistryError> {
        let endpoints =
            parse_volume_shard_endpoints(shard_spec).map_err(|err| RegistryError::RootSource {
                source: "volumes",
                message: format!("invalid volume shard {shard_spec:?}: {err}"),
            })?;
        let n = endpoints.len();
        let mut last_err: Option<(String, VolumeError)> = None;

        for round in 0..self.failover_rounds {
            let mut visited = vec![false; n];
            let mut visited_count = 0usize;
            let mut idx = preferred.load(Ordering::Relaxed) % n;
            let mut saw_not_leader_this_round = false;

            while visited_count < n {
                if visited[idx] {
                    match (0..n).find(|&i| !visited[i]) {
                        Some(next) => idx = next,
                        None => break,
                    }
                }
                visited[idx] = true;
                visited_count += 1;

                let remaining = walk_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(RegistryError::RootSource {
                        source: "volumes",
                        message: format!(
                            "QueryAllGcRoots from volume service {shard_spec}: walk exceeded timeout {:?}",
                            self.timeout
                        ),
                    });
                }

                let endpoint = &endpoints[idx];
                let connect_budget = if n > 1 {
                    (remaining / 2)
                        .max(Duration::from_millis(50))
                        .min(remaining)
                        .min(Duration::from_secs(5))
                } else {
                    remaining
                };

                let attempt =
                    self.connect_endpoint(endpoint, connect_budget)
                        .and_then(|mut client| {
                            let hs_rem = walk_deadline.saturating_duration_since(Instant::now());
                            if hs_rem.is_zero() {
                                return Err(VolumeError::Io(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "QueryAllGcRoots walk exceeded deadline before handshake",
                                )));
                            }
                            client.set_timeouts(Some(hs_rem), Some(hs_rem))?;
                            client.handshake()?;
                            client.query_all_gc_roots_paged_with_deadline(
                                remaining_cap,
                                self.page_limit,
                                self.max_retries,
                                Some(walk_deadline),
                            )
                        });

                match attempt {
                    Ok(roots) => {
                        preferred.store(idx, Ordering::Relaxed);
                        return Ok(roots);
                    }
                    Err(err) => {
                        if let Some(hint) = extract_not_leader_hint(&err) {
                            saw_not_leader_this_round = true;
                            let hint_idx = hint
                                .and_then(|h| resolve_configured_hint_idx(&endpoints, h))
                                .filter(|&i| !visited[i]);
                            last_err = Some((endpoint.clone(), err));
                            if let Some(target) = hint_idx {
                                idx = target;
                                continue;
                            }
                        } else if is_failover_eligible_volume_error(&err) {
                            last_err = Some((endpoint.clone(), err));
                        } else {
                            return Err(RegistryError::RootSource {
                                source: "volumes",
                                message: format!(
                                    "QueryAllGcRoots from volume service {endpoint}: {err}"
                                ),
                            });
                        }
                    }
                }
            }

            if !saw_not_leader_this_round {
                break;
            }
            if round + 1 < self.failover_rounds {
                let remaining = walk_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let backoff = Duration::from_millis(25u64.saturating_mul(1u64 << round.min(4)))
                    .min(Duration::from_millis(200))
                    .min(remaining);
                std::thread::sleep(backoff);
            }
        }

        let msg = match last_err {
            Some((ep, err)) => format!("QueryAllGcRoots from volume service {ep}: {err}"),
            None => format!(
                "QueryAllGcRoots from volume service {shard_spec}: walk exceeded timeout {:?}",
                self.timeout
            ),
        };
        Err(RegistryError::RootSource {
            source: "volumes",
            message: msg,
        })
    }
}

fn extract_not_leader_hint(err: &VolumeError) -> Option<Option<&str>> {
    match err {
        VolumeError::NotLeader { leader_hint, .. } => Some(leader_hint.as_deref()),
        VolumeError::Remote { code: 27, message } => {
            let hint = message
                .split_once("(leader hint: ")
                .and_then(|(_, rest)| rest.strip_suffix(')'))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            Some(hint)
        }
        _ => None,
    }
}

fn is_failover_eligible_volume_error(err: &VolumeError) -> bool {
    matches!(
        err,
        VolumeError::Io(_)
            | VolumeError::Wire(_)
            | VolumeError::NotLeader { .. }
            | VolumeError::Remote { code: 27, .. }
    )
}

/// Strictly match a server-provided `leader_hint` against configured shard endpoints (SSRF-safe:
/// never resolves DNS or dials unconfigured hosts/ports).
fn resolve_configured_hint_idx(endpoints: &[String], hint: &str) -> Option<usize> {
    if let Some(pos) = endpoints.iter().position(|ep| ep == hint) {
        return Some(pos);
    }
    let hint_sa: SocketAddr = hint.parse().ok()?;
    endpoints
        .iter()
        .position(|ep| ep.parse::<SocketAddr>().ok() == Some(hint_sa))
}

impl VolumeRootSource for VolumeServiceRootSource {
    fn live_volume_roots(&self) -> Result<VolumeRoots, RegistryError> {
        if self.addrs.is_empty() {
            return Err(RegistryError::RootSource {
                source: "volumes",
                message: "VolumeServiceRootSource configured with zero volume-service addresses"
                    .into(),
            });
        }
        if self.max_total == 0 {
            return Err(RegistryError::RootSource {
                source: "volumes",
                message: "VolumeServiceRootSource configured with max_total == 0".into(),
            });
        }
        if self.timeout.is_zero() {
            return Err(RegistryError::RootSource {
                source: "volumes",
                message: "VolumeServiceRootSource configured with zero timeout".into(),
            });
        }
        if self.page_limit == 0 || self.page_limit > MAX_GC_ROOTS_PAGE {
            return Err(RegistryError::RootSource {
                source: "volumes",
                message: format!(
                    "VolumeServiceRootSource page_limit {} out of range 1..={MAX_GC_ROOTS_PAGE}",
                    self.page_limit
                ),
            });
        }
        if self.failover_rounds == 0 {
            return Err(RegistryError::RootSource {
                source: "volumes",
                message: "VolumeServiceRootSource configured with failover_rounds == 0".into(),
            });
        }

        let walk_deadline = Instant::now() + self.timeout;
        let mut all = Vec::new();
        for (shard_idx, shard_spec) in self.addrs.iter().enumerate() {
            let remaining = walk_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RegistryError::RootSource {
                    source: "volumes",
                    message: format!(
                        "QueryAllGcRoots from volume service {shard_spec}: walk exceeded timeout {:?}",
                        self.timeout
                    ),
                });
            }
            let remaining_cap = self.max_total.saturating_sub(all.len());
            let roots = self.query_shard_roots(
                shard_spec,
                &self.preferred_leaders[shard_idx],
                remaining_cap,
                walk_deadline,
            )?;
            all.extend(roots);
        }

        all.sort_unstable();
        all.dedup();

        let mut root_index_blobs = Vec::new();
        let mut unflushed_tail_blobs = Vec::new();
        for id in all {
            id.tag
                .algorithm()
                .map_err(|err| RegistryError::RootSource {
                    source: "volumes",
                    message: format!(
                        "malformed BlobTag 0x{:02x} returned by volume service: {err}",
                        id.tag.0
                    ),
                })?;
            match id.tag.class() {
                BlobClass::Index => root_index_blobs.push(id),
                BlobClass::Data => unflushed_tail_blobs.push(id),
            }
        }

        Ok(VolumeRoots {
            root_index_blobs,
            unflushed_tail_blobs,
        })
    }
}

/// Combines multiple [`VolumeRootSource`] providers, unioning and deduplicating
/// `root_index_blobs` and `unflushed_tail_blobs` while failing closed if ANY underlying source
/// returns an error.
#[derive(Default)]
pub struct CompositeVolumeRootSource {
    sources: Vec<Arc<dyn VolumeRootSource>>,
}

impl std::fmt::Debug for CompositeVolumeRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeVolumeRootSource")
            .field("source_count", &self.sources.len())
            .finish()
    }
}

impl CompositeVolumeRootSource {
    /// Create a [`CompositeVolumeRootSource`] from an explicit list of providers.
    pub fn new(sources: Vec<Arc<dyn VolumeRootSource>>) -> Self {
        Self { sources }
    }

    /// Append an additional [`VolumeRootSource`] provider (builder pattern).
    pub fn with_source(mut self, source: Arc<dyn VolumeRootSource>) -> Self {
        self.sources.push(source);
        self
    }

    /// Append an additional [`VolumeRootSource`] provider in place.
    pub fn push(&mut self, source: Arc<dyn VolumeRootSource>) {
        self.sources.push(source);
    }

    /// Return the number of wrapped [`VolumeRootSource`] providers.
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// Return `true` if no underlying providers are configured.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

impl VolumeRootSource for CompositeVolumeRootSource {
    fn live_volume_roots(&self) -> Result<VolumeRoots, RegistryError> {
        let mut seen_index = HashSet::new();
        let mut seen_tail = HashSet::new();
        let mut root_index_blobs = Vec::new();
        let mut unflushed_tail_blobs = Vec::new();
        for src in &self.sources {
            let roots = src.live_volume_roots()?;
            for id in roots.root_index_blobs {
                if seen_index.insert(id) {
                    root_index_blobs.push(id);
                }
            }
            for id in roots.unflushed_tail_blobs {
                if seen_tail.insert(id) {
                    unflushed_tail_blobs.push(id);
                }
            }
        }
        Ok(VolumeRoots {
            root_index_blobs,
            unflushed_tail_blobs,
        })
    }
}
