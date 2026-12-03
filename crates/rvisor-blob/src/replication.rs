//! Optional cross-region blob replication groups, eager cross-region fetch, and
//! region blackout peer recovery.
//!
//! [`ReplicatedRegionStore`] wraps a regional [`BlobStore`] and implements [`BlobStore`]
//! itself:
//! - Writes (`put`) commit synchronously to `local_store` first and never block on peer
//!   outages or blackouts.
//! - When `local_region` belongs to a named group in [`ReplicationTopology`], background
//!   worker threads asynchronously replicate enqueued [`BlobId`]s to healthy same-group peers.
//!   Ungrouped regions spawn no background worker threads and emit zero background writes.
//! - Reads (`get`, `get_range`, `get_range_into`, `head`, `get_with_origin`) check
//!   `local_store` first; on local miss they eagerly fetch from healthy remote regions
//!   (optional `origin_region` hint first, then same-group peers, then other configured
//!   remote regions), verifying full blob integrity before populating `local_store`.
//! - Regions marked in blackout via [`ReplicatedRegionStore::mark_region_blackout`] are
//!   fenced immediately on both background replication and eager reads with zero timeout
//!   stall.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{BlobClass, BlobId};

use crate::DEFAULT_LEAF_SIZE;
use crate::envelope::IndexEnvelope;
use crate::error::BlobError;
use crate::frame::{FRAMED_MAGIC, decode_framed_all};
use crate::hash::{LeafManifest, hash_blob_with_leaf_size};
use crate::store::{BlobMeta, BlobStore};

/// Named cross-region replication groups.
///
/// Each region may belong to at most one named replication group; regions not listed in
/// any group are ungrouped and rely exclusively on eager on-demand cross-region fetches.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReplicationTopology {
    groups: BTreeMap<String, BTreeSet<String>>,
    region_to_group: BTreeMap<String, String>,
}

impl ReplicationTopology {
    /// Create an empty topology with no replication groups.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a named replication `group` containing `regions`.
    ///
    /// Rejects empty group names, duplicate group names, empty region names, duplicate
    /// regions within `regions`, and any region already assigned to another group.
    pub fn add_group<G, I, R>(&mut self, group: G, regions: I) -> Result<&mut Self, BlobError>
    where
        G: Into<String>,
        I: IntoIterator<Item = R>,
        R: Into<String>,
    {
        let group = group.into();
        if group.is_empty() {
            return Err(BlobError::InvalidConfig(
                "replication group name must not be empty".into(),
            ));
        }
        if self.groups.contains_key(&group) {
            return Err(BlobError::InvalidConfig(format!(
                "duplicate replication group '{group}'"
            )));
        }

        let mut member_set = BTreeSet::new();
        for raw_region in regions {
            let region = raw_region.into();
            if region.is_empty() {
                return Err(BlobError::InvalidConfig(format!(
                    "replication group '{group}' contains an empty region name"
                )));
            }
            if !member_set.insert(region.clone()) {
                return Err(BlobError::InvalidConfig(format!(
                    "duplicate region '{region}' in replication group '{group}'"
                )));
            }
            if let Some(existing_group) = self.region_to_group.get(&region) {
                return Err(BlobError::InvalidConfig(format!(
                    "region '{region}' is already assigned to replication group '{existing_group}'"
                )));
            }
        }

        for region in &member_set {
            self.region_to_group.insert(region.clone(), group.clone());
        }
        self.groups.insert(group, member_set);
        Ok(self)
    }

    /// Return the replication group name for `region`, or `None` if `region` is ungrouped.
    pub fn group_of(&self, region: &str) -> Option<&str> {
        self.region_to_group.get(region).map(String::as_str)
    }

    /// Return the sorted list of peer region names in the same group as `region`, excluding
    /// `region` itself. Returns an empty `Vec` if `region` is ungrouped or alone in its group.
    pub fn peers_of(&self, region: &str) -> Vec<String> {
        let Some(group) = self.region_to_group.get(region) else {
            return Vec::new();
        };
        let Some(members) = self.groups.get(group) else {
            return Vec::new();
        };
        members
            .iter()
            .filter(|member| member.as_str() != region)
            .cloned()
            .collect()
    }

    /// Return `true` if `a` and `b` both belong to the same named replication group.
    pub fn in_same_group(&self, a: &str, b: &str) -> bool {
        matches!((self.group_of(a), self.group_of(b)), (Some(ga), Some(gb)) if ga == gb)
    }

    /// Return all configured replication groups and their member regions.
    pub fn groups(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.groups
    }
}

/// Configuration for [`ReplicatedRegionStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicationConfig {
    /// Number of background replication worker threads (must be `>= 1`).
    pub worker_threads: usize,
    /// Maximum number of distinct [`BlobId`]s queued for background replication (must be `>= 1`).
    pub max_queue_len: usize,
    /// Maximum retry attempts per peer on transient errors (`0` disables retries).
    pub max_retries: usize,
    /// Initial exponential backoff delay before the first retry.
    pub base_retry_backoff: Duration,
    /// Upper bound on exponential retry backoff delay.
    pub max_retry_backoff: Duration,
    /// Populate `local_store` with verified blobs fetched eagerly from remote regions.
    pub populate_local_on_eager_fetch: bool,
    /// Verify `BlobId` integrity (raw and `RVFB` framed) on every eager cross-region fetch
    /// before populating `local_store` or returning bytes to the caller.
    pub verify_eager_fetch: bool,
    /// When `true`, background replication always issues an idempotent `put` to refresh peer
    /// write timestamps for GC freshness. When `false`, checks `peer.head(id)` first and
    /// skips `put` if already present.
    pub refresh_existing_on_peer: bool,
}

impl Default for ReplicationConfig {
    fn default() -> Self {
        Self {
            worker_threads: 2,
            max_queue_len: 4096,
            max_retries: 4,
            base_retry_backoff: Duration::from_millis(10),
            max_retry_backoff: Duration::from_millis(250),
            populate_local_on_eager_fetch: true,
            verify_eager_fetch: true,
            refresh_existing_on_peer: true,
        }
    }
}

impl ReplicationConfig {
    /// Validate configuration invariants.
    pub fn validate(&self) -> Result<(), BlobError> {
        if self.worker_threads == 0 {
            return Err(BlobError::InvalidConfig(
                "replication worker_threads must be >= 1".into(),
            ));
        }
        if self.max_queue_len == 0 {
            return Err(BlobError::InvalidConfig(
                "replication max_queue_len must be >= 1".into(),
            ));
        }
        if self.base_retry_backoff > self.max_retry_backoff {
            return Err(BlobError::InvalidConfig(
                "replication base_retry_backoff must not exceed max_retry_backoff".into(),
            ));
        }
        Ok(())
    }
}

/// Snapshot of runtime counters for [`ReplicatedRegionStore`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReplicationStats {
    /// Number of new blob entries enqueued for background replication.
    pub enqueued: u64,
    /// Number of successful per-peer background `put` operations.
    pub replicated: u64,
    /// Number of per-peer background replications skipped because the peer already held the
    /// blob (when `refresh_existing_on_peer` is `false`).
    pub skipped_existing: u64,
    /// Number of transient per-peer replication retries performed.
    pub retried: u64,
    /// Number of per-peer replications (or local reads during replication) that failed after
    /// exhausting retries.
    pub failed: u64,
    /// Number of background enqueue attempts dropped because the queue reached `max_queue_len`.
    pub dropped_queue_full: u64,
    /// Current number of blobs queued or actively in flight on background workers.
    pub pending: usize,
    /// Number of eager cross-region fetch attempts triggered by local misses.
    pub eager_fetches: u64,
    /// Number of eager cross-region fetch attempts that succeeded from a remote peer.
    pub eager_fetch_hits: u64,
    /// Number of peer accesses skipped immediately because the target region is in blackout.
    pub blackout_skips: u64,
}

/// Outcome returned by [`ReplicatedRegionStore::flush_replication`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplicationFlushReport {
    /// `true` if all queued and in-flight background replication work drained before timeout.
    pub drained: bool,
    /// Remaining queued + in-flight count at the moment `flush_replication` returned.
    pub remaining: usize,
    /// Counters snapshot captured when `flush_replication` returned.
    pub stats: ReplicationStats,
}

/// Configuration for repeatable planned region-evacuation closure-copy passes
/// ([`evacuate_region_blobs_once`], [`evacuate_region_until_converged`], and
/// [`ReplicatedRegionStore::evacuate_to_region`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EvacuationConfig {
    /// Maximum number of closure-copy passes before returning `converged = false` (must be `>= 1`).
    pub max_passes: usize,
    /// Maximum edge depth allowed when traversing [`IndexEnvelope`] graphs (must be `>= 1`).
    pub max_closure_depth: usize,
    /// Maximum distinct blobs inspected in a single evacuation pass (must be `>= 1`).
    pub max_closure_blobs: usize,
}

impl Default for EvacuationConfig {
    fn default() -> Self {
        Self {
            max_passes: 8,
            max_closure_depth: 64,
            max_closure_blobs: 1_000_000,
        }
    }
}

impl EvacuationConfig {
    /// Validate evacuation configuration invariants.
    pub fn validate(&self) -> Result<(), BlobError> {
        if self.max_passes == 0 {
            return Err(BlobError::InvalidConfig(
                "evacuation max_passes must be >= 1".into(),
            ));
        }
        if self.max_closure_depth == 0 {
            return Err(BlobError::InvalidConfig(
                "evacuation max_closure_depth must be >= 1".into(),
            ));
        }
        if self.max_closure_blobs == 0 {
            return Err(BlobError::InvalidConfig(
                "evacuation max_closure_blobs must be >= 1".into(),
            ));
        }
        Ok(())
    }
}

/// Metrics returned by a single region-evacuation closure pass ([`evacuate_region_blobs_once`]).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EvacuationPassReport {
    /// Number of unique root [`BlobId`]s inspected during this pass.
    pub roots_inspected: usize,
    /// Total distinct blobs inspected across the full closure of `roots`.
    pub blobs_inspected: usize,
    /// Number of blobs copied from `source` to `dest` during this pass.
    pub blobs_copied: usize,
    /// Number of blobs skipped because they were already present in `dest`.
    pub blobs_already_present: usize,
    /// Total raw blob bytes written to `dest` during this pass.
    pub bytes_copied: u64,
}

/// Aggregate metrics returned by a repeatable multi-pass region evacuation
/// ([`evacuate_region_until_converged`], [`ReplicatedRegionStore::evacuate_to_region`]).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EvacuationReport {
    /// Number of evacuation passes executed (`1..=cfg.max_passes`).
    pub passes: usize,
    /// Sum of unique roots inspected across all passes.
    pub roots_inspected: usize,
    /// Sum of distinct blobs inspected across all passes.
    pub blobs_inspected: usize,
    /// Total blobs copied from `source` to `dest` across all passes.
    pub blobs_copied: usize,
    /// Total blobs skipped as already present in `dest` across all passes.
    pub blobs_already_present: usize,
    /// Total raw blob bytes copied to `dest` across all passes.
    pub bytes_copied: u64,
    /// `true` if a pass observed zero missing blobs (`blobs_copied == 0`) within `max_passes`.
    pub converged: bool,
}

/// Execute one dependency-ordered (post-order) closure-copy pass from `source` into `dest`
/// for the given live `roots`.
///
/// Guarantees:
/// - Every leaf [`BlobClass::Data`] blob and child [`BlobClass::Index`] blob is verified and
///   written to `dest` **before** any parent [`IndexEnvelope`] that references it, so `dest`
///   never contains a dangling index envelope even if evacuation is interrupted mid-pass.
/// - Checks `dest.head(id)?` (failing closed on storage errors) before fetching/copying and
///   skips blobs already present in `dest`.
/// - Verifies cryptographic integrity (both raw and `RVFB` framed data blobs) before writing
///   raw bytes unchanged to `dest`.
/// - Fails closed on missing blobs in `source`, corrupt blobs or malformed [`IndexEnvelope`]s,
///   cycles in the index graph, or exceeding `cfg.max_closure_depth` / `cfg.max_closure_blobs`.
pub fn evacuate_region_blobs_once<S, D>(
    source: &S,
    dest: &D,
    roots: &[BlobId],
    cfg: &EvacuationConfig,
) -> Result<EvacuationPassReport, BlobError>
where
    S: BlobStore + ?Sized,
    D: BlobStore + ?Sized,
{
    cfg.validate()?;

    let mut unique_roots = Vec::with_capacity(roots.len());
    let mut seen_roots = HashSet::with_capacity(roots.len());
    for &root in roots {
        validate_blob_id(&root)?;
        if seen_roots.insert(root) {
            unique_roots.push(root);
        }
    }

    let mut report = EvacuationPassReport {
        roots_inspected: unique_roots.len(),
        ..EvacuationPassReport::default()
    };

    let mut discovered: HashSet<BlobId> = HashSet::new();
    let mut visiting: HashSet<BlobId> = HashSet::new();
    let mut visited: HashSet<BlobId> = HashSet::new();
    let mut pending_index_bytes: HashMap<BlobId, Vec<u8>> = HashMap::new();
    let mut stack: Vec<(BlobId, usize, bool)> = Vec::new();

    for root in unique_roots {
        if visited.contains(&root) {
            continue;
        }
        stack.push((root, 0, false));

        while let Some((id, depth, expanded)) = stack.pop() {
            if expanded {
                visiting.remove(&id);
                visited.insert(id);
                let bytes = pending_index_bytes.remove(&id).ok_or_else(|| {
                    BlobError::InvalidFormat(format!(
                        "internal evacuation state missing index payload for {id:?}"
                    ))
                })?;
                report.blobs_inspected += 1;
                if dest.head(&id)?.is_some() {
                    report.blobs_already_present += 1;
                } else {
                    dest.put(&id, &bytes)?;
                    report.blobs_copied += 1;
                    report.bytes_copied = report.bytes_copied.saturating_add(bytes.len() as u64);
                }
                continue;
            }

            if visited.contains(&id) {
                continue;
            }
            if depth > cfg.max_closure_depth {
                return Err(BlobError::InvalidFormat(format!(
                    "evacuation closure depth {depth} exceeds max_closure_depth {}",
                    cfg.max_closure_depth
                )));
            }
            validate_blob_id(&id)?;
            if visiting.contains(&id) {
                return Err(BlobError::InvalidFormat(format!(
                    "cycle detected in index blob graph at {id:?}"
                )));
            }
            if discovered.insert(id) && discovered.len() > cfg.max_closure_blobs {
                return Err(BlobError::InvalidFormat(format!(
                    "evacuation closure blob count exceeds max_closure_blobs {}",
                    cfg.max_closure_blobs
                )));
            }

            match id.tag.class() {
                BlobClass::Data => {
                    visited.insert(id);
                    report.blobs_inspected += 1;
                    if dest.head(&id)?.is_some() {
                        report.blobs_already_present += 1;
                    } else {
                        let bytes = source.get(&id)?;
                        verify_blob_bytes(&id, &bytes)?;
                        dest.put(&id, &bytes)?;
                        report.blobs_copied += 1;
                        report.bytes_copied =
                            report.bytes_copied.saturating_add(bytes.len() as u64);
                    }
                }
                BlobClass::Index => {
                    let bytes = source.get(&id)?;
                    let (_kind, refs) = IndexEnvelope::parse_refs(&bytes)?;

                    visiting.insert(id);
                    let mut deduped_refs = Vec::with_capacity(refs.len());
                    for child in refs {
                        validate_blob_id(&child)?;
                        if visiting.contains(&child) {
                            return Err(BlobError::InvalidFormat(format!(
                                "cycle detected in index blob graph at {child:?}"
                            )));
                        }
                        if !deduped_refs.contains(&child) {
                            deduped_refs.push(child);
                        }
                    }

                    verify_blob_bytes(&id, &bytes)?;

                    let child_depth = depth.checked_add(1).ok_or_else(|| {
                        BlobError::InvalidFormat("evacuation closure depth overflow".into())
                    })?;

                    pending_index_bytes.insert(id, bytes);
                    stack.push((id, depth, true));
                    for child in deduped_refs.into_iter().rev() {
                        if !visited.contains(&child) {
                            if child_depth > cfg.max_closure_depth {
                                return Err(BlobError::InvalidFormat(format!(
                                    "evacuation closure depth {child_depth} exceeds max_closure_depth {}",
                                    cfg.max_closure_depth
                                )));
                            }
                            stack.push((child, child_depth, false));
                        }
                    }
                }
            }
        }
    }

    Ok(report)
}

/// Repeatedly fetch the current live root set via `fetch_roots(pass_index)` (0-based) and
/// run [`evacuate_region_blobs_once`] until a pass copies zero new blobs (`converged = true`)
/// or `cfg.max_passes` passes have completed (`converged = false`).
pub fn evacuate_region_until_converged<S, D, F>(
    source: &S,
    dest: &D,
    mut fetch_roots: F,
    cfg: &EvacuationConfig,
) -> Result<EvacuationReport, BlobError>
where
    S: BlobStore + ?Sized,
    D: BlobStore + ?Sized,
    F: FnMut(usize) -> Result<Vec<BlobId>, BlobError>,
{
    cfg.validate()?;
    let mut aggregate = EvacuationReport::default();

    for pass_index in 0..cfg.max_passes {
        let roots = fetch_roots(pass_index)?;
        let pass = evacuate_region_blobs_once(source, dest, &roots, cfg)?;
        aggregate.passes += 1;
        aggregate.roots_inspected += pass.roots_inspected;
        aggregate.blobs_inspected += pass.blobs_inspected;
        aggregate.blobs_copied += pass.blobs_copied;
        aggregate.blobs_already_present += pass.blobs_already_present;
        aggregate.bytes_copied = aggregate.bytes_copied.saturating_add(pass.bytes_copied);

        if pass.blobs_copied == 0 {
            aggregate.converged = true;
            return Ok(aggregate);
        }
    }

    aggregate.converged = false;
    Ok(aggregate)
}

#[derive(Default)]
struct AtomicCounters {
    enqueued: AtomicU64,
    replicated: AtomicU64,
    skipped_existing: AtomicU64,
    retried: AtomicU64,
    failed: AtomicU64,
    dropped_queue_full: AtomicU64,
    eager_fetches: AtomicU64,
    eager_fetch_hits: AtomicU64,
    blackout_skips: AtomicU64,
}

struct QueuedEntry {
    peers: BTreeSet<String>,
    deps: Vec<BlobId>,
}

struct QueueState {
    order: VecDeque<BlobId>,
    pending: HashMap<BlobId, QueuedEntry>,
    in_flight_ids: HashMap<BlobId, usize>,
    in_flight: usize,
    failed_deps: HashSet<(BlobId, String)>,
    shutdown: bool,
}

impl QueueState {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            pending: HashMap::new(),
            in_flight_ids: HashMap::new(),
            in_flight: 0,
            failed_deps: HashSet::new(),
            shutdown: false,
        }
    }

    fn pending_count(&self) -> usize {
        self.order.len() + self.in_flight
    }
}

struct SharedState {
    local_region: String,
    local_store: Arc<dyn BlobStore>,
    topology: ReplicationTopology,
    same_group_peers: Vec<String>,
    peer_stores: BTreeMap<String, Arc<dyn BlobStore>>,
    config: ReplicationConfig,
    blackout_regions: RwLock<BTreeSet<String>>,
    queue: Mutex<QueueState>,
    work_cv: Condvar,
    shutdown_cv: Condvar,
    drained_cv: Condvar,
    counters: AtomicCounters,
}

/// Regional [`BlobStore`] decorator adding optional same-group asynchronous replication,
/// eager cross-region fallback reads, and instant region blackout fencing.
pub struct ReplicatedRegionStore {
    shared: Arc<SharedState>,
    workers: Vec<JoinHandle<()>>,
}

impl fmt::Debug for ReplicatedRegionStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplicatedRegionStore")
            .field("local_region", &self.shared.local_region)
            .field("same_group_peers", &self.shared.same_group_peers)
            .field(
                "configured_peers",
                &self.shared.peer_stores.keys().collect::<Vec<_>>(),
            )
            .field("worker_count", &self.workers.len())
            .field("stats", &self.stats())
            .finish()
    }
}

impl ReplicatedRegionStore {
    /// Construct a new [`ReplicatedRegionStore`].
    ///
    /// Validates `config`, ensures `local_region` is non-empty, ensures `peer_stores` does
    /// not contain `local_region` or any empty region key, and ensures every same-group peer
    /// in `topology.peers_of(&local_region)` has a backing store in `peer_stores`.
    ///
    /// Out-of-group regions may be included in `peer_stores` as eager-fetch targets without
    /// receiving background replication. Background worker threads are spawned only when
    /// `local_region` has at least one same-group peer.
    pub fn new(
        local_region: impl Into<String>,
        local_store: Arc<dyn BlobStore>,
        topology: ReplicationTopology,
        peer_stores: BTreeMap<String, Arc<dyn BlobStore>>,
        config: ReplicationConfig,
    ) -> Result<Self, BlobError> {
        config.validate()?;
        let local_region = local_region.into();
        if local_region.is_empty() {
            return Err(BlobError::InvalidConfig(
                "local_region must not be empty".into(),
            ));
        }
        if peer_stores.contains_key(&local_region) {
            return Err(BlobError::InvalidConfig(format!(
                "peer_stores must not contain local_region '{local_region}'"
            )));
        }
        if peer_stores.keys().any(String::is_empty) {
            return Err(BlobError::InvalidConfig(
                "peer_stores must not contain an empty region name".into(),
            ));
        }

        let same_group_peers = topology.peers_of(&local_region);
        for peer in &same_group_peers {
            if !peer_stores.contains_key(peer) {
                return Err(BlobError::InvalidConfig(format!(
                    "same-group peer '{peer}' for region '{local_region}' has no backing store in peer_stores"
                )));
            }
        }

        let worker_count = if same_group_peers.is_empty() {
            0
        } else {
            config.worker_threads
        };

        let shared = Arc::new(SharedState {
            local_region,
            local_store,
            topology,
            same_group_peers,
            peer_stores,
            config,
            blackout_regions: RwLock::new(BTreeSet::new()),
            queue: Mutex::new(QueueState::new()),
            work_cv: Condvar::new(),
            shutdown_cv: Condvar::new(),
            drained_cv: Condvar::new(),
            counters: AtomicCounters::default(),
        });

        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let shared_clone = Arc::clone(&shared);
            let name = format!("rvisor-blob-repl-{}-{idx}", shared.local_region);
            let handle = thread::Builder::new()
                .name(name)
                .spawn(move || worker_loop(shared_clone))
                .map_err(BlobError::Io)?;
            workers.push(handle);
        }

        Ok(Self { shared, workers })
    }

    /// Return this store's local region name.
    pub fn local_region(&self) -> &str {
        &self.shared.local_region
    }

    /// Return the underlying local [`BlobStore`].
    pub fn local_store(&self) -> &Arc<dyn BlobStore> {
        &self.shared.local_store
    }

    /// Return the configured [`ReplicationTopology`].
    pub fn topology(&self) -> &ReplicationTopology {
        &self.shared.topology
    }

    /// Return the configured [`ReplicationConfig`].
    pub fn config(&self) -> &ReplicationConfig {
        &self.shared.config
    }

    /// Return the sorted list of same-group peer regions receiving background replication.
    pub fn same_group_peers(&self) -> &[String] {
        &self.shared.same_group_peers
    }

    /// Return the sorted list of all configured peer region names (including same-group
    /// and out-of-group / ungrouped peers).
    pub fn peer_regions(&self) -> Vec<String> {
        self.shared.peer_stores.keys().cloned().collect()
    }

    /// Return `true` if `region` has a configured peer [`BlobStore`].
    pub fn has_peer_store(&self, region: &str) -> bool {
        self.shared.peer_stores.contains_key(region)
    }

    /// Mark `region` as in blackout. Both eager cross-region reads and background replication
    /// immediately skip blacked-out regions without issuing I/O or waiting for timeouts.
    pub fn mark_region_blackout(&self, region: &str) {
        let mut guard = self
            .shared
            .blackout_regions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(region.to_owned());
    }

    /// Clear blackout status for `region`, allowing eager reads and background replication to
    /// contact it again.
    pub fn clear_region_blackout(&self, region: &str) {
        let mut guard = self
            .shared
            .blackout_regions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(region);
    }

    /// Return `true` if `region` is currently marked in blackout.
    pub fn is_region_blackout(&self, region: &str) -> bool {
        is_blackout(&self.shared, region)
    }

    /// Return the sorted list of regions currently marked in blackout.
    pub fn blackout_regions(&self) -> Vec<String> {
        let guard = self
            .shared
            .blackout_regions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    /// Enqueue a single `id` for asynchronous replication to all same-group peers.
    ///
    /// Returns `Ok(false)` when `local_region` is ungrouped or when the bounded queue is full.
    pub fn enqueue_blob(&self, id: BlobId) -> Result<bool, BlobError> {
        validate_blob_id(&id)?;
        if self.shared.same_group_peers.is_empty() {
            return Ok(false);
        }
        Ok(enqueue_for_peers(
            &self.shared,
            id,
            &self.shared.same_group_peers,
        ))
    }

    /// Re-enqueue `ids` for asynchronous replication specifically to `peer_region` (for
    /// example, to backfill a same-group peer after it recovers from blackout).
    ///
    /// Returns the number of blobs accepted into the queue. Rejects regions that are not
    /// same-group replication peers of `local_region`.
    pub fn requeue_for_peer(&self, peer_region: &str, ids: &[BlobId]) -> Result<usize, BlobError> {
        if !self
            .shared
            .same_group_peers
            .iter()
            .any(|p| p == peer_region)
        {
            return Err(BlobError::InvalidConfig(format!(
                "region '{peer_region}' is not a same-group replication peer of '{}'",
                self.shared.local_region
            )));
        }
        for id in ids {
            validate_blob_id(id)?;
        }
        let target = [peer_region.to_owned()];
        let mut count = 0usize;
        for &id in ids {
            if enqueue_for_peers(&self.shared, id, &target) {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Iteratively walk the closure rooted at `root_id` in `local_store` via
    /// [`IndexEnvelope::parse_refs`] and enqueue every blob for background replication in
    /// dependency order: all [`BlobClass::Data`] blobs first, followed by [`BlobClass::Index`]
    /// blobs in post-order (children before parents).
    ///
    /// Cycle-safe and non-recursive. Returns `Ok(0)` immediately if `local_region` is
    /// ungrouped.
    pub fn enqueue_closure(&self, root_id: &BlobId) -> Result<usize, BlobError> {
        validate_blob_id(root_id)?;
        if self.shared.same_group_peers.is_empty() {
            return Ok(0);
        }

        let mut visited = HashSet::new();
        let mut data_blobs = Vec::new();
        let mut index_blobs: Vec<(BlobId, Vec<BlobId>)> = Vec::new();
        let mut index_refs: HashMap<BlobId, Vec<BlobId>> = HashMap::new();
        let mut stack: Vec<(BlobId, bool)> = Vec::new();

        visited.insert(*root_id);
        stack.push((*root_id, false));

        while let Some((id, expanded)) = stack.pop() {
            if expanded {
                let refs = index_refs.remove(&id).unwrap_or_default();
                index_blobs.push((id, refs));
                continue;
            }
            validate_blob_id(&id)?;
            match id.tag.class() {
                BlobClass::Data => {
                    if self.shared.local_store.head(&id)?.is_none() {
                        return Err(BlobError::NotFound(id));
                    }
                    data_blobs.push(id);
                }
                BlobClass::Index => {
                    let bytes = self.shared.local_store.get(&id)?;
                    let (_kind, refs) = IndexEnvelope::parse_refs(&bytes)?;
                    let mut deduped_refs = Vec::with_capacity(refs.len());
                    for child in &refs {
                        validate_blob_id(child)?;
                        if *child != id && !deduped_refs.contains(child) {
                            deduped_refs.push(*child);
                        }
                    }
                    index_refs.insert(id, deduped_refs);
                    stack.push((id, true));
                    for child in refs.into_iter().rev() {
                        if visited.insert(child) {
                            stack.push((child, false));
                        }
                    }
                }
            }
        }

        // Only keep dependencies that appear earlier in the emitted order so cycles in
        // malformed graphs can never deadlock workers while every DAG edge is preserved.
        let mut emitted = HashSet::with_capacity(data_blobs.len() + index_blobs.len());
        let mut ordered: Vec<(BlobId, Vec<BlobId>)> =
            Vec::with_capacity(data_blobs.len() + index_blobs.len());
        for id in data_blobs {
            emitted.insert(id);
            ordered.push((id, Vec::new()));
        }
        for (id, refs) in index_blobs {
            let deps: Vec<BlobId> = refs
                .into_iter()
                .filter(|child| emitted.contains(child))
                .collect();
            emitted.insert(id);
            ordered.push((id, deps));
        }

        let mut enqueued = 0usize;
        let mut dropped_ids = HashSet::new();
        let mut guard = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Ok(0);
        }
        for (id, deps) in ordered {
            if deps.iter().any(|dep| dropped_ids.contains(dep)) {
                self.shared
                    .counters
                    .dropped_queue_full
                    .fetch_add(1, Ordering::Relaxed);
                dropped_ids.insert(id);
                continue;
            }
            match enqueue_entry_locked(
                &mut guard,
                &self.shared,
                id,
                &self.shared.same_group_peers,
                &deps,
            ) {
                EnqueueOutcome::Enqueued => {
                    enqueued += 1;
                }
                EnqueueOutcome::AlreadyQueued => {}
                EnqueueOutcome::DroppedQueueFull => {
                    dropped_ids.insert(id);
                }
            }
        }
        if enqueued > 0 {
            self.shared.work_cv.notify_all();
        }
        Ok(enqueued)
    }

    /// Read `id`, checking `local_store` first and falling back to eager cross-region fetch
    /// with an optional `origin_region` priority hint.
    ///
    /// Candidate remote order: `origin_region` (if configured and healthy), then healthy
    /// same-group peers (sorted), then remaining healthy configured remote regions (sorted).
    pub fn get_with_origin(
        &self,
        id: &BlobId,
        origin_region: Option<&str>,
    ) -> Result<Vec<u8>, BlobError> {
        validate_blob_id(id)?;
        match self.shared.local_store.get(id) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.eager_fetch_from_peers(
                id,
                origin_region,
                self.shared.config.populate_local_on_eager_fetch,
            ),
            Err(err) => Err(err),
        }
    }

    /// Read `buf.len()` bytes starting at `offset` from `id` into `buf`, falling back to
    /// eager cross-region fetch on local miss.
    pub fn get_range_into(
        &self,
        id: &BlobId,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), BlobError> {
        let bytes = self.get_range(id, offset, buf.len())?;
        if bytes.len() != buf.len() {
            return Err(BlobError::LengthMismatch {
                expected: buf.len() as u64,
                actual: bytes.len() as u64,
            });
        }
        buf.copy_from_slice(&bytes);
        Ok(())
    }

    /// Iteratively fetch and verify the entire blob closure rooted at `root_id` into
    /// `local_store` from healthy remote regions (preferring `origin_region` when provided).
    ///
    /// Cycle-safe and non-recursive. Writes fetched blobs directly to `local_store` (never
    /// enqueuing background replication) and returns the number of blobs fetched from remote
    /// regions (`0` if the entire closure was already present locally).
    pub fn fetch_closure_eager(
        &self,
        root_id: &BlobId,
        origin_region: Option<&str>,
    ) -> Result<usize, BlobError> {
        validate_blob_id(root_id)?;

        let mut visited = HashSet::new();
        let mut worklist = VecDeque::new();
        visited.insert(*root_id);
        worklist.push_back(*root_id);

        let mut fetched_remote = 0usize;

        while let Some(id) = worklist.pop_front() {
            validate_blob_id(&id)?;
            let bytes = match self.shared.local_store.get(&id) {
                Ok(local_bytes) => local_bytes,
                Err(BlobError::NotFound(_)) => {
                    let remote_bytes = self.eager_fetch_from_peers(&id, origin_region, true)?;
                    fetched_remote += 1;
                    remote_bytes
                }
                Err(err) => return Err(err),
            };

            if id.tag.class() == BlobClass::Index {
                let (_kind, refs) = IndexEnvelope::parse_refs(&bytes)?;
                for child in refs {
                    validate_blob_id(&child)?;
                    if visited.insert(child) {
                        worklist.push_back(child);
                    }
                }
            }
        }

        Ok(fetched_remote)
    }

    /// Run a repeatable planned region-evacuation closure-copy pass from `self`'s local store
    /// into the configured peer store for `target_region`.
    ///
    /// Refuses evacuating to `self.local_region()`, to an empty or unconfigured `target_region`,
    /// or to a `target_region` currently marked in blackout (checked before every pass).
    pub fn evacuate_to_region<F>(
        &self,
        target_region: &str,
        mut fetch_roots: F,
        cfg: &EvacuationConfig,
    ) -> Result<EvacuationReport, BlobError>
    where
        F: FnMut(usize) -> Result<Vec<BlobId>, BlobError>,
    {
        cfg.validate()?;
        if target_region.is_empty() {
            return Err(BlobError::InvalidConfig(
                "evacuation target_region must not be empty".into(),
            ));
        }
        if target_region == self.shared.local_region {
            return Err(BlobError::InvalidConfig(format!(
                "cannot evacuate region '{}' to itself",
                self.shared.local_region
            )));
        }
        if is_blackout(&self.shared, target_region) {
            return Err(BlobError::InvalidConfig(format!(
                "cannot evacuate to target region '{target_region}' while it is in blackout"
            )));
        }
        let Some(target_store) = self.shared.peer_stores.get(target_region) else {
            return Err(BlobError::InvalidConfig(format!(
                "unknown target region '{target_region}' for evacuation from '{}'",
                self.shared.local_region
            )));
        };

        evacuate_region_until_converged(
            self.shared.local_store.as_ref(),
            target_store.as_ref(),
            |pass_index| {
                if is_blackout(&self.shared, target_region) {
                    return Err(BlobError::InvalidConfig(format!(
                        "target region '{target_region}' entered blackout during evacuation"
                    )));
                }
                let roots = fetch_roots(pass_index)?;
                if is_blackout(&self.shared, target_region) {
                    return Err(BlobError::InvalidConfig(format!(
                        "target region '{target_region}' entered blackout during evacuation"
                    )));
                }
                Ok(roots)
            },
            cfg,
        )
    }

    /// Return a point-in-time snapshot of replication and eager-fetch counters.
    pub fn stats(&self) -> ReplicationStats {
        let pending = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_count();
        self.stats_with_pending(pending)
    }

    fn stats_with_pending(&self, pending: usize) -> ReplicationStats {
        let c = &self.shared.counters;
        ReplicationStats {
            enqueued: c.enqueued.load(Ordering::Relaxed),
            replicated: c.replicated.load(Ordering::Relaxed),
            skipped_existing: c.skipped_existing.load(Ordering::Relaxed),
            retried: c.retried.load(Ordering::Relaxed),
            failed: c.failed.load(Ordering::Relaxed),
            dropped_queue_full: c.dropped_queue_full.load(Ordering::Relaxed),
            pending,
            eager_fetches: c.eager_fetches.load(Ordering::Relaxed),
            eager_fetch_hits: c.eager_fetch_hits.load(Ordering::Relaxed),
            blackout_skips: c.blackout_skips.load(Ordering::Relaxed),
        }
    }

    /// Block until all queued and in-flight background replication tasks drain or `timeout`
    /// elapses.
    pub fn flush_replication(
        &self,
        timeout: Duration,
    ) -> Result<ReplicationFlushReport, BlobError> {
        let deadline = Instant::now().checked_add(timeout);
        let mut guard = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let remaining = guard.pending_count();
            if remaining == 0 {
                let stats = self.stats_with_pending(0);
                drop(guard);
                return Ok(ReplicationFlushReport {
                    drained: true,
                    remaining: 0,
                    stats,
                });
            }
            match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let stats = self.stats_with_pending(remaining);
                        drop(guard);
                        return Ok(ReplicationFlushReport {
                            drained: false,
                            remaining,
                            stats,
                        });
                    }
                    let wait = deadline.saturating_duration_since(now);
                    let (next_guard, _) = self
                        .shared
                        .drained_cv
                        .wait_timeout(guard, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
                None => {
                    if guard.shutdown {
                        let stats = self.stats_with_pending(remaining);
                        drop(guard);
                        return Ok(ReplicationFlushReport {
                            drained: false,
                            remaining,
                            stats,
                        });
                    }
                    guard = self
                        .shared
                        .drained_cv
                        .wait(guard)
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    fn candidate_peers(&self, origin_region: Option<&str>) -> Vec<&str> {
        let mut ordered = Vec::with_capacity(self.shared.peer_stores.len());
        if let Some(origin) = origin_region
            && origin != self.shared.local_region
            && let Some((key, _)) = self.shared.peer_stores.get_key_value(origin)
        {
            ordered.push(key.as_str());
        }
        for peer in &self.shared.same_group_peers {
            if !ordered.contains(&peer.as_str()) {
                ordered.push(peer.as_str());
            }
        }
        for peer in self.shared.peer_stores.keys() {
            if !ordered.contains(&peer.as_str()) {
                ordered.push(peer.as_str());
            }
        }
        ordered
    }

    fn eager_fetch_from_peers(
        &self,
        id: &BlobId,
        origin_region: Option<&str>,
        populate_local: bool,
    ) -> Result<Vec<u8>, BlobError> {
        self.shared
            .counters
            .eager_fetches
            .fetch_add(1, Ordering::Relaxed);

        let mut last_err: Option<BlobError> = None;
        for peer_name in self.candidate_peers(origin_region) {
            if is_blackout(&self.shared, peer_name) {
                self.shared
                    .counters
                    .blackout_skips
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let Some(peer_store) = self.shared.peer_stores.get(peer_name) else {
                continue;
            };
            match peer_store.get(id) {
                Ok(bytes) => {
                    if self.shared.config.verify_eager_fetch
                        && let Err(verify_err) = verify_blob_bytes(id, &bytes)
                    {
                        last_err = Some(verify_err);
                        continue;
                    }
                    if populate_local {
                        self.shared.local_store.put(id, &bytes)?;
                    }
                    self.shared
                        .counters
                        .eager_fetch_hits
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok(bytes);
                }
                Err(BlobError::NotFound(_)) => continue,
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or(BlobError::NotFound(*id)))
    }
}

impl BlobStore for ReplicatedRegionStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let meta = self.shared.local_store.put(id, data)?;
        if !self.shared.same_group_peers.is_empty() {
            let _ = enqueue_for_peers(&self.shared, *id, &self.shared.same_group_peers);
        }
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_with_origin(id, None)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        validate_blob_id(id)?;
        match self.shared.local_store.get_range(id, offset, len) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => {
                if self.shared.config.verify_eager_fetch
                    || self.shared.config.populate_local_on_eager_fetch
                {
                    let full = self.eager_fetch_from_peers(
                        id,
                        None,
                        self.shared.config.populate_local_on_eager_fetch,
                    )?;
                    slice_checked(&full, offset, len)
                } else {
                    self.shared
                        .counters
                        .eager_fetches
                        .fetch_add(1, Ordering::Relaxed);
                    let mut last_err: Option<BlobError> = None;
                    for peer_name in self.candidate_peers(None) {
                        if is_blackout(&self.shared, peer_name) {
                            self.shared
                                .counters
                                .blackout_skips
                                .fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        let Some(peer_store) = self.shared.peer_stores.get(peer_name) else {
                            continue;
                        };
                        match peer_store.get_range(id, offset, len) {
                            Ok(bytes) => {
                                if bytes.len() != len {
                                    last_err = Some(BlobError::LengthMismatch {
                                        expected: len as u64,
                                        actual: bytes.len() as u64,
                                    });
                                    continue;
                                }
                                self.shared
                                    .counters
                                    .eager_fetch_hits
                                    .fetch_add(1, Ordering::Relaxed);
                                return Ok(bytes);
                            }
                            Err(BlobError::NotFound(_)) => continue,
                            Err(err @ BlobError::OutOfBounds { .. }) => return Err(err),
                            Err(err) => {
                                last_err = Some(err);
                            }
                        }
                    }
                    Err(last_err.unwrap_or(BlobError::NotFound(*id)))
                }
            }
            Err(err) => Err(err),
        }
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        validate_blob_id(id)?;
        if let Some(meta) = self.shared.local_store.head(id)? {
            return Ok(Some(meta));
        }

        let mut last_err: Option<BlobError> = None;
        for peer_name in self.candidate_peers(None) {
            if is_blackout(&self.shared, peer_name) {
                self.shared
                    .counters
                    .blackout_skips
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let Some(peer_store) = self.shared.peer_stores.get(peer_name) else {
                continue;
            };
            match peer_store.head(id) {
                Ok(Some(meta)) => return Ok(Some(meta)),
                Ok(None) => continue,
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        if let Some(err) = last_err {
            Err(err)
        } else {
            Ok(None)
        }
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.shared.local_store.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.shared.local_store.list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.shared.local_store.store_leaf_manifest(id, manifest)
    }
}

impl Drop for ReplicatedRegionStore {
    fn drop(&mut self) {
        {
            let mut guard = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            self.shared.work_cv.notify_all();
            self.shared.shutdown_cv.notify_all();
            self.shared.drained_cv.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn validate_blob_id(id: &BlobId) -> Result<(), BlobError> {
    if id.is_zero() {
        return Err(BlobError::InvalidFormat("zero BlobId is invalid".into()));
    }
    let _alg = id.tag.algorithm()?;
    Ok(())
}

/// Verify that `bytes` cryptographically match `id`, supporting raw blobs under
/// [`DEFAULT_LEAF_SIZE`] for all classes and per-leaf framed (`RVFB`) blobs strictly for
/// [`BlobClass::Data`] (verifying both the embedded [`LeafManifest`](crate::LeafManifest)
/// and every frame's decoded leaf digest).
fn verify_blob_bytes(id: &BlobId, bytes: &[u8]) -> Result<(), BlobError> {
    validate_blob_id(id)?;
    let actual = hash_blob_with_leaf_size(id.tag.class(), bytes, DEFAULT_LEAF_SIZE)?;
    if actual == *id {
        return Ok(());
    }
    if id.tag.class() == BlobClass::Data && bytes.starts_with(&FRAMED_MAGIC) {
        let _raw = decode_framed_all(id, bytes)?;
        return Ok(());
    }
    Err(BlobError::BlobIdMismatch {
        expected: *id,
        actual,
    })
}

fn slice_checked(full: &[u8], offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
    let total = full.len() as u64;
    let len_u64 = len as u64;
    let end = offset.checked_add(len_u64).ok_or(BlobError::OutOfBounds {
        offset,
        len: len_u64,
        total,
    })?;
    if end > total {
        return Err(BlobError::OutOfBounds {
            offset,
            len: len_u64,
            total,
        });
    }
    let start = usize::try_from(offset).map_err(|_| BlobError::OutOfBounds {
        offset,
        len: len_u64,
        total,
    })?;
    let end_usize = usize::try_from(end).map_err(|_| BlobError::OutOfBounds {
        offset,
        len: len_u64,
        total,
    })?;
    Ok(full[start..end_usize].to_vec())
}

fn is_blackout(shared: &SharedState, region: &str) -> bool {
    shared
        .blackout_regions
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .contains(region)
}

fn is_shutdown(shared: &SharedState) -> bool {
    shared
        .queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shutdown
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum EnqueueOutcome {
    Enqueued,
    AlreadyQueued,
    DroppedQueueFull,
}

fn enqueue_entry_locked(
    guard: &mut QueueState,
    shared: &SharedState,
    id: BlobId,
    target_peers: &[String],
    deps: &[BlobId],
) -> EnqueueOutcome {
    if target_peers.is_empty() || guard.shutdown {
        return EnqueueOutcome::AlreadyQueued;
    }
    if let Some(existing) = guard.pending.get_mut(&id) {
        let before = existing.peers.len();
        for peer in target_peers {
            existing.peers.insert(peer.clone());
        }
        for &dep in deps {
            if dep != id && !existing.deps.contains(&dep) {
                existing.deps.push(dep);
            }
        }
        return if existing.peers.len() > before {
            EnqueueOutcome::Enqueued
        } else {
            EnqueueOutcome::AlreadyQueued
        };
    }
    if guard.order.len() >= shared.config.max_queue_len {
        shared
            .counters
            .dropped_queue_full
            .fetch_add(1, Ordering::Relaxed);
        return EnqueueOutcome::DroppedQueueFull;
    }

    let peer_set: BTreeSet<String> = target_peers.iter().cloned().collect();
    let mut dep_list = Vec::with_capacity(deps.len());
    for &dep in deps {
        if dep != id && !dep_list.contains(&dep) {
            dep_list.push(dep);
        }
    }
    guard.order.push_back(id);
    guard.pending.insert(
        id,
        QueuedEntry {
            peers: peer_set,
            deps: dep_list,
        },
    );
    shared.counters.enqueued.fetch_add(1, Ordering::Relaxed);
    EnqueueOutcome::Enqueued
}

fn enqueue_for_peers(shared: &SharedState, id: BlobId, target_peers: &[String]) -> bool {
    if target_peers.is_empty() {
        return false;
    }
    let mut guard = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
    if guard.shutdown {
        return false;
    }
    match enqueue_entry_locked(&mut guard, shared, id, target_peers, &[]) {
        EnqueueOutcome::Enqueued => {
            shared.work_cv.notify_one();
            true
        }
        EnqueueOutcome::AlreadyQueued | EnqueueOutcome::DroppedQueueFull => false,
    }
}

fn is_retryable_error(err: &BlobError) -> bool {
    match err {
        BlobError::Io(_) => true,
        BlobError::HttpStatus { status, .. } => *status == 429 || *status >= 500,
        _ => false,
    }
}

fn retry_backoff(config: &ReplicationConfig, attempt: usize) -> Duration {
    let shift = attempt.min(30) as u32;
    let multiplier = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    config
        .base_retry_backoff
        .saturating_mul(multiplier)
        .min(config.max_retry_backoff)
}

/// Sleep for `delay` unless `shared` enters shutdown, in which case return `true` immediately.
///
/// Waits on `shutdown_cv` (never `work_cv`) so new-work notifications are never stolen by a
/// worker sleeping in retry backoff.
fn sleep_or_shutdown(shared: &SharedState, delay: Duration) -> bool {
    if delay.is_zero() {
        return is_shutdown(shared);
    }
    let deadline = Instant::now().checked_add(delay);
    let mut guard = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
    while !guard.shutdown {
        match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let wait = deadline.saturating_duration_since(now);
                let (next_guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
            }
            None => {
                guard = shared
                    .shutdown_cv
                    .wait(guard)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }
    true
}

fn pop_runnable(guard: &mut QueueState) -> Option<(BlobId, QueuedEntry)> {
    let idx = guard.order.iter().position(|id| {
        guard.pending.get(id).is_none_or(|entry| {
            entry.deps.iter().all(|dep| {
                !guard.pending.contains_key(dep) && !guard.in_flight_ids.contains_key(dep)
            })
        })
    });
    let idx = match idx {
        Some(i) => i,
        None if guard.in_flight == 0 && !guard.order.is_empty() => 0,
        None => return None,
    };
    let id = guard.order.remove(idx)?;
    let entry = guard.pending.remove(&id).unwrap_or_else(|| QueuedEntry {
        peers: BTreeSet::new(),
        deps: Vec::new(),
    });
    guard.in_flight += 1;
    *guard.in_flight_ids.entry(id).or_insert(0) += 1;
    Some((id, entry))
}

fn finish_in_flight(
    guard: &mut QueueState,
    shared: &SharedState,
    id: BlobId,
    failed_peers: Vec<String>,
) {
    guard.in_flight = guard.in_flight.saturating_sub(1);
    let mut cleared_id = false;
    if let Some(count) = guard.in_flight_ids.get_mut(&id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            guard.in_flight_ids.remove(&id);
            cleared_id = true;
        }
    }
    for peer in failed_peers {
        guard.failed_deps.insert((id, peer));
    }
    if cleared_id && !guard.order.is_empty() {
        shared.work_cv.notify_all();
    }
    if guard.pending_count() == 0 {
        guard.failed_deps.clear();
        shared.drained_cv.notify_all();
    }
}

fn worker_loop(shared: Arc<SharedState>) {
    loop {
        let (id, peers) = {
            let mut guard = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if guard.shutdown {
                    return;
                }
                if let Some((id, entry)) = pop_runnable(&mut guard) {
                    let mut runnable_peers = BTreeSet::new();
                    let mut dep_failed_peers = Vec::new();
                    for peer in entry.peers {
                        let dep_failed = entry
                            .deps
                            .iter()
                            .any(|dep| guard.failed_deps.contains(&(*dep, peer.clone())));
                        if dep_failed {
                            dep_failed_peers.push(peer);
                        } else {
                            runnable_peers.insert(peer);
                        }
                    }
                    if !dep_failed_peers.is_empty() {
                        shared
                            .counters
                            .failed
                            .fetch_add(dep_failed_peers.len() as u64, Ordering::Relaxed);
                        for peer in dep_failed_peers {
                            guard.failed_deps.insert((id, peer));
                        }
                    }
                    if runnable_peers.is_empty() {
                        finish_in_flight(&mut guard, &shared, id, Vec::new());
                        continue;
                    }
                    break (id, runnable_peers);
                }
                guard = shared
                    .work_cv
                    .wait(guard)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        let failed_peers = replicate_one(&shared, id, &peers);

        let mut guard = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        finish_in_flight(&mut guard, &shared, id, failed_peers);
    }
}

fn replicate_one(shared: &SharedState, id: BlobId, peers: &BTreeSet<String>) -> Vec<String> {
    let mut active_peers = Vec::with_capacity(peers.len());
    for peer in peers {
        if is_blackout(shared, peer) {
            shared
                .counters
                .blackout_skips
                .fetch_add(1, Ordering::Relaxed);
        } else {
            active_peers.push(peer.as_str());
        }
    }
    if active_peers.is_empty() {
        return Vec::new();
    }

    let data = match shared.local_store.get(&id) {
        Ok(bytes) => bytes,
        Err(BlobError::NotFound(_)) => return Vec::new(),
        Err(_) => {
            shared.counters.failed.fetch_add(1, Ordering::Relaxed);
            return active_peers.into_iter().map(str::to_owned).collect();
        }
    };

    let mut failed_peers = Vec::new();
    for peer_name in active_peers {
        if is_shutdown(shared) {
            return failed_peers;
        }
        if is_blackout(shared, peer_name) {
            shared
                .counters
                .blackout_skips
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let Some(peer_store) = shared.peer_stores.get(peer_name) else {
            shared.counters.failed.fetch_add(1, Ordering::Relaxed);
            failed_peers.push(peer_name.to_owned());
            continue;
        };

        if !shared.config.refresh_existing_on_peer && matches!(peer_store.head(&id), Ok(Some(_))) {
            shared
                .counters
                .skipped_existing
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let mut attempt = 0usize;
        loop {
            if is_shutdown(shared) {
                return failed_peers;
            }
            if is_blackout(shared, peer_name) {
                shared
                    .counters
                    .blackout_skips
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
            match peer_store.put(&id, &data) {
                Ok(_) => {
                    shared.counters.replicated.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                Err(err) => {
                    if attempt < shared.config.max_retries && is_retryable_error(&err) {
                        shared.counters.retried.fetch_add(1, Ordering::Relaxed);
                        let delay = retry_backoff(&shared.config, attempt);
                        attempt += 1;
                        if sleep_or_shutdown(shared, delay) {
                            return failed_peers;
                        }
                    } else {
                        shared.counters.failed.fetch_add(1, Ordering::Relaxed);
                        failed_peers.push(peer_name.to_owned());
                        break;
                    }
                }
            }
        }
    }
    failed_peers
}
