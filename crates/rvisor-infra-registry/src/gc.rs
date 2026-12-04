//! Envelope-only mark and dedupe-safe blob garbage collector (`A:F12`, `A:F18.1`, `B:F13`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, FamilyArenaStore, FamilyId, IndexEnvelope,
};

use crate::clock::Clock;
use crate::error::{DanglingReason, DanglingRef, RegistryError};
use crate::family::FamilyRegistry;
use crate::region::SweepGate;
use crate::registry::{ManifestRegistry, MarkLease};
use crate::roots::{LiveRootSource, VolumeRootSource};

/// Timing and safety configuration for [`GarbageCollector`].
///
/// Enforces the dedupe-vs-GC safety invariant (`A:F12`):
/// `grace_period_g_ms > freshness_window_f_ms + max_commit_time_ms + clock_slack_ms`.
///
/// # Clock and Stall Assumptions
/// - `clock_slack_ms` bounds the maximum difference between store write timestamps
///   (`BlobMeta::last_written_unix_ms`, including filesystem `mtime` quantization) and the
///   collector's [`Clock::now_unix_ms`] captured as `mark_start_unix_ms` before root enumeration.
/// - `max_commit_time_ms` bounds the maximum stall between an uploader's blob write or
///   freshness-checked existence lookup (at most `freshness_window_f_ms` old) and durable
///   publication of the referencing root. An uploader that stalls longer than
///   `max_commit_time_ms` must revalidate or rewrite before committing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcConfig {
    /// Maximum age `F` (ms) an existence-cache entry or store `head` result may be trusted
    /// to skip an upload without rewriting.
    pub freshness_window_f_ms: u64,
    /// Longest time (ms) between an upload/dedupe check and manifest root commit.
    pub max_commit_time_ms: u64,
    /// Clock skew margin (ms) between uploaders, store timestamps, and collector.
    pub clock_slack_ms: u64,
    /// Grace period `G` (ms) relative to `mark_start_unix_ms` before an unmarked blob may be deleted.
    pub grace_period_g_ms: u64,
    /// When `true`, abort the sweep (deleting zero blobs) if mark encounters any missing or
    /// unreadable `BlobClass::Index` blob.
    pub abort_on_missing_index: bool,
    /// When `true`, verify each fetched `BlobClass::Index` blob's content digest against its
    /// `BlobId` before parsing its envelope references.
    pub verify_index_blobs: bool,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            freshness_window_f_ms: 15 * 60 * 1000, // 15 minutes
            max_commit_time_ms: 5 * 60 * 1000,     // 5 minutes
            clock_slack_ms: 60 * 1000,             // 1 minute
            grace_period_g_ms: 30 * 60 * 1000,     // 30 minutes (> 21 minutes)
            abort_on_missing_index: true,
            verify_index_blobs: false,
        }
    }
}

impl GcConfig {
    /// Construct and validate a [`GcConfig`] with `abort_on_missing_index = true`.
    pub fn new(
        freshness_window_f_ms: u64,
        max_commit_time_ms: u64,
        clock_slack_ms: u64,
        grace_period_g_ms: u64,
    ) -> Result<Self, RegistryError> {
        let cfg = Self {
            freshness_window_f_ms,
            max_commit_time_ms,
            clock_slack_ms,
            grace_period_g_ms,
            abort_on_missing_index: true,
            verify_index_blobs: false,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate that `grace_period_g_ms > freshness_window_f_ms + max_commit_time_ms + clock_slack_ms`.
    pub fn validate(&self) -> Result<(), RegistryError> {
        let min_exclusive = self
            .freshness_window_f_ms
            .checked_add(self.max_commit_time_ms)
            .and_then(|sum| sum.checked_add(self.clock_slack_ms))
            .ok_or_else(|| {
                RegistryError::InvalidGcConfig(
                    "freshness_window_f_ms + max_commit_time_ms + clock_slack_ms overflows u64"
                        .into(),
                )
            })?;

        if self.grace_period_g_ms <= min_exclusive {
            return Err(RegistryError::InvalidGcConfig(format!(
                "grace_period_g_ms ({}) must strictly exceed freshness_window_f_ms ({}) + max_commit_time_ms ({}) + clock_slack_ms ({}) = {min_exclusive}",
                self.grace_period_g_ms,
                self.freshness_window_f_ms,
                self.max_commit_time_ms,
                self.clock_slack_ms,
            )));
        }

        Ok(())
    }
}

/// Output of the GC mark phase, passed into [`GarbageCollector::sweep`].
#[derive(Clone, Debug)]
pub struct MarkResult {
    /// Timestamp captured BEFORE enumerating any roots or store objects.
    pub mark_start_unix_ms: u64,
    /// Number of unique committed root `BlobId`s gathered across registry, live jobs, and live
    /// volumes (excluding pre-upload reservation pins).
    pub root_count: usize,
    /// All `BlobId`s reachable from committed roots via `IndexEnvelope` reference lists, plus
    /// active pre-upload reservation pins (and transitive refs of already-present reserved indexes).
    pub marked: HashSet<BlobId>,
    /// Missing or unreadable `BlobClass::Index` blobs observed during mark traversal.
    pub dangling_refs: Vec<DanglingRef>,
    /// Active mark lease keeping released-reservation protection intact until sweep finishes.
    mark_lease: Arc<MarkLease>,
    /// Parent pointer for each marked blob (for reporting missing data blobs during sweep).
    parent_of: HashMap<BlobId, Option<BlobId>>,
    /// Set of `BlobId`s already recorded in `dangling_refs` during mark.
    dangling_ids: HashSet<BlobId>,
}

impl MarkResult {
    /// Return the monotonic registry mark epoch associated with this mark phase.
    pub fn mark_epoch(&self) -> u64 {
        self.mark_lease.epoch()
    }
}

/// Summary report returned after a completed mark-and-sweep GC cycle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcReport {
    pub mark_start_unix_ms: u64,
    pub root_count: usize,
    pub marked_count: usize,
    pub scanned_count: usize,
    pub deleted_count: usize,
    pub deleted_bytes: u64,
    pub skipped_fresh_count: usize,
    pub skipped_reserved_count: usize,
    pub skipped_version_race_count: usize,
    pub dangling_refs: Vec<DanglingRef>,
}

/// Envelope-only mark and dedupe-safe sweep garbage collector.
pub struct GarbageCollector {
    config: GcConfig,
    registry: Arc<ManifestRegistry>,
    store: Arc<dyn BlobStore>,
    live_roots: Arc<dyn LiveRootSource>,
    volume_roots: Arc<dyn VolumeRootSource>,
    families: Option<FamilyArenas>,
    sweep_gate: Option<Arc<SweepGate>>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for GarbageCollector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GarbageCollector")
            .field("config", &self.config)
            .field("has_family_registry", &self.families.is_some())
            .field("has_sweep_gate", &self.sweep_gate.is_some())
            .finish()
    }
}

impl GarbageCollector {
    /// Construct a new [`GarbageCollector`] after validating [`GcConfig`].
    pub fn new(
        config: GcConfig,
        registry: Arc<ManifestRegistry>,
        store: Arc<dyn BlobStore>,
        live_roots: Arc<dyn LiveRootSource>,
        volume_roots: Arc<dyn VolumeRootSource>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, RegistryError> {
        config.validate()?;
        Ok(Self {
            config,
            registry,
            store,
            live_roots,
            volume_roots,
            families: None,
            sweep_gate: None,
            clock,
        })
    }

    /// Attach a [`SweepGate`] so GC sweeps fail closed while a planned region evacuation
    /// holds a sweep pause.
    pub fn with_sweep_gate(mut self, gate: Arc<SweepGate>) -> Self {
        self.sweep_gate = Some(gate);
        self
    }

    /// Attach a [`FamilyRegistry`] so global mark protects every active family's `base_image`,
    /// every active `BlobProfile` / `HotSetHintIndex` hint blob, and every live snapshot
    /// (`FamilyRegistry::global_roots`). Index blobs absent from the shared store (family-scoped
    /// snapshots, hints stored in a family) are read from `arena` so the shared blobs they reach
    /// stay marked.
    pub fn with_family_registry(
        mut self,
        families: Arc<FamilyRegistry>,
        arena: Arc<FamilyArenaStore>,
    ) -> Self {
        self.families = Some(FamilyArenas {
            registry: families,
            arena,
        });
        self
    }

    /// Return the active [`GcConfig`].
    pub fn config(&self) -> &GcConfig {
        &self.config
    }

    /// Run the mark phase only.
    ///
    /// 1. Captures `mark_start_unix_ms` BEFORE gathering roots or touching the blob store.
    /// 2. Gathers roots from `registry`, optional `families`, `live_roots`, and `volume_roots`
    ///    (fail-closed on any error).
    /// 3. Traverses every `BlobClass::Index` blob via [`IndexEnvelope::parse_refs`] without ever
    ///    parsing opaque payloads.
    pub fn mark(&self) -> Result<MarkResult, RegistryError> {
        // Step 0: register active mark epoch BEFORE reading roots so any reservation
        // released after mark begins remains protected for this sweep.
        let mark_lease = Arc::new(self.registry.begin_mark());

        // Step 1: record mark_start_unix_ms strictly BEFORE listing roots or store objects.
        let mark_start_unix_ms = self.clock.now_unix_ms();

        // Step 2: atomically gather committed registry roots and pre-upload reservation pins
        // under a single lock acquisition, then gather external live job, volume, and family roots
        // fail-closed.
        let (mut root_ids, reserved_ids) = self
            .registry
            .collect_committed_and_reserved(mark_start_unix_ms);
        if let Some(fa) = &self.families {
            root_ids.extend(fa.registry.global_roots_at(mark_start_unix_ms));
        }
        let live_job_roots = self.live_roots.live_job_roots()?;
        let volume_roots = self.volume_roots.live_volume_roots()?;

        root_ids.extend(live_job_roots);
        root_ids.extend(volume_roots.iter_all());

        // Step 3: envelope-only BFS traversal over committed roots (index blobs missing from the
        // store are resolved from active family arenas).
        let Traced {
            root_count,
            mut marked,
            parent_of,
            mut dangling_refs,
            dangling_ids,
            ..
        } = trace_roots(
            self.store.as_ref(),
            self.families.as_ref().map(FamilyArenas::view),
            self.config.verify_index_blobs,
            root_ids,
            None,
        )?;

        // Step 4: pin pre-upload reservations in `marked` (and transitively mark any already-
        // present reserved index blobs), WITHOUT adding reservation-only blobs to `parent_of` or
        // `dangling_refs`: a reservation is acquired *before* the uploader checks `store.head`
        // and uploads a missing blob, so a reserved-only blob not yet in the store is normal.
        let mut reserved_queue: VecDeque<BlobId> = VecDeque::new();
        for id in reserved_ids {
            if marked.insert(id) {
                reserved_queue.push_back(id);
            }
        }
        while let Some(id) = reserved_queue.pop_front() {
            if id.tag.class() != BlobClass::Index {
                continue;
            }
            match fetch(self.store.as_ref(), &id, self.config.verify_index_blobs) {
                Ok(raw) => {
                    if let Ok((_kind, refs)) = IndexEnvelope::parse_refs(&raw) {
                        for child in refs {
                            if marked.insert(child) {
                                reserved_queue.push_back(child);
                            }
                        }
                    }
                }
                Err(BlobError::NotFound(_)) => {
                    // Reserved index blob not yet uploaded; keep pinned without failing mark.
                }
                Err(BlobError::BlobIdMismatch { .. }) if self.config.verify_index_blobs => {}
                Err(other) => {
                    return Err(RegistryError::Blob(other));
                }
            }
        }

        sort_dangling_refs(&mut dangling_refs);

        if self.config.abort_on_missing_index && !dangling_refs.is_empty() {
            return Err(RegistryError::MarkAborted { dangling_refs });
        }

        Ok(MarkResult {
            mark_start_unix_ms,
            root_count,
            marked,
            dangling_refs,
            mark_lease,
            parent_of,
            dangling_ids,
        })
    }

    /// Run the sweep phase against a completed [`MarkResult`].
    ///
    /// Skips every blob that is:
    /// - in `mark.marked`,
    /// - pinned by a live reservation in `registry` (serialized per-blob via `delete_if_unreserved`),
    /// - younger than `grace_period_g_ms` relative to `mark.mark_start_unix_ms`, or
    /// - concurrently rewritten between `list` and `delete` (`BlobError::VersionMismatch`).
    pub fn sweep(&self, mark: &MarkResult) -> Result<GcReport, RegistryError> {
        let _sweep_guard = match &self.sweep_gate {
            Some(gate) => Some(gate.try_enter_sweep()?),
            None => None,
        };

        if self.config.abort_on_missing_index && !mark.dangling_refs.is_empty() {
            return Err(RegistryError::MarkAborted {
                dangling_refs: mark.dangling_refs.clone(),
            });
        }

        let objects = self.store.list(None)?;
        let scanned_count = objects.len();

        let mut present_ids = HashSet::with_capacity(scanned_count);
        let mut deleted_count = 0usize;
        let mut deleted_bytes = 0u64;
        let mut skipped_fresh_count = 0usize;
        let mut skipped_reserved_count = 0usize;
        let mut skipped_version_race_count = 0usize;

        for (id, meta) in objects {
            present_ids.insert(id);

            if mark.marked.contains(&id) {
                continue;
            }

            // Re-check live reservations (and reservations released after this mark began).
            let mark_epoch = mark.mark_epoch();
            if self.registry.is_blob_protected_for_mark(&id, mark_epoch) {
                skipped_reserved_count += 1;
                continue;
            }

            // Enforce grace period G against mark_start_unix_ms.
            let grace_deadline = meta
                .last_written_unix_ms
                .saturating_add(self.config.grace_period_g_ms);
            if grace_deadline >= mark.mark_start_unix_ms {
                skipped_fresh_count += 1;
                continue;
            }

            // Serialize against concurrent reserve_blobs, mark-epoch release protection, and versioned rewrites.
            let delete_outcome =
                self.registry
                    .delete_if_unreserved_for_mark(&id, mark_epoch, || {
                        self.store
                            .delete(&id, meta.version_id.as_deref())
                            .map_err(RegistryError::Blob)
                    });

            match delete_outcome {
                Ok(None) => {
                    // Reserved concurrently just before delete.
                    skipped_reserved_count += 1;
                }
                Ok(Some(true)) => {
                    deleted_count += 1;
                    deleted_bytes = deleted_bytes.saturating_add(meta.size);
                }
                Ok(Some(false)) => {
                    // Already absent.
                }
                Err(RegistryError::Blob(BlobError::VersionMismatch { .. })) => {
                    // Rewritten/refreshed concurrently between list and delete: preserve!
                    skipped_version_race_count += 1;
                }
                Err(err) => return Err(err),
            }
        }

        // Detect any marked data (or unrecorded) blobs missing from the store listing.
        let mut dangling_refs = mark.dangling_refs.clone();
        for (&id, &parent) in &mark.parent_of {
            if !present_ids.contains(&id) && !mark.dangling_ids.contains(&id) {
                let reason = if id.tag.class() == BlobClass::Index {
                    DanglingReason::MissingIndexBlob
                } else {
                    DanglingReason::MissingDataBlob
                };
                dangling_refs.push(DanglingRef {
                    parent,
                    missing: id,
                    reason,
                });
            }
        }
        sort_dangling_refs(&mut dangling_refs);

        Ok(GcReport {
            mark_start_unix_ms: mark.mark_start_unix_ms,
            root_count: mark.root_count,
            marked_count: mark.marked.len(),
            scanned_count,
            deleted_count,
            deleted_bytes,
            skipped_fresh_count,
            skipped_reserved_count,
            skipped_version_race_count,
            dangling_refs,
        })
    }

    /// Run a complete fail-closed mark-and-sweep cycle.
    pub fn collect(&self) -> Result<GcReport, RegistryError> {
        if let Some(gate) = &self.sweep_gate
            && let Some(reason) = gate.pause_reason()
        {
            return Err(RegistryError::SweepPaused { reason });
        }
        let mark = self.mark()?;
        self.sweep(&mark)
    }

    /// Alias for [`Self::collect`]: run one complete fail-closed mark-and-sweep GC cycle.
    pub fn run_cycle(&self) -> Result<GcReport, RegistryError> {
        self.collect()
    }
}

/// Family registry plus arena store consulted by global mark.
pub(crate) struct FamilyArenas {
    pub(crate) registry: Arc<FamilyRegistry>,
    pub(crate) arena: Arc<FamilyArenaStore>,
}

impl FamilyArenas {
    pub(crate) fn view(&self) -> (&FamilyRegistry, &FamilyArenaStore) {
        (&self.registry, &self.arena)
    }
}

/// Transitive arena locality of a traced `BlobClass::Index` blob and all its reachable index
/// descendants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClosureScope {
    /// The blob itself and all its transitive index descendants live in `shared_store`.
    SharedOnly,
    /// The blob and its transitive index descendants live in `shared_store` and/or ONLY in the
    /// named family's arena (at least one node resides in that arena, none in any other).
    SingleFamilyArena(FamilyId),
    /// The blob or its transitive index descendants touch more than one family arena.
    /// Never cached.
    ForeignOrMixed,
}

impl ClosureScope {
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::SharedOnly, s) | (s, Self::SharedOnly) => s,
            (Self::SingleFamilyArena(a), Self::SingleFamilyArena(b)) if a == b => {
                Self::SingleFamilyArena(a)
            }
            _ => Self::ForeignOrMixed,
        }
    }
}

pub(crate) struct Traced {
    pub(crate) root_count: usize,
    pub(crate) marked: HashSet<BlobId>,
    pub(crate) parent_of: HashMap<BlobId, Option<BlobId>>,
    pub(crate) dangling_refs: Vec<DanglingRef>,
    pub(crate) dangling_ids: HashSet<BlobId>,
    /// Final transitive [`ClosureScope`] for each `BlobClass::Index` blob visited during the
    /// trace (populated when `track_scopes` is `true` and `dangling_refs` is empty).
    pub(crate) index_scopes: HashMap<BlobId, ClosureScope>,
    /// Subset of `index_scopes` keys that were short-circuited by `should_skip`.
    pub(crate) skipped_indices: HashSet<BlobId>,
}

fn fetch<S: BlobStore + ?Sized>(
    store: &S,
    id: &BlobId,
    verify: bool,
) -> Result<Vec<u8>, BlobError> {
    if verify {
        store.get_verified(id)
    } else {
        store.get(id)
    }
}

/// Envelope-only BFS from committed `roots`. An index blob missing from `store` is read from the
/// parent's family arena first (for a root, `root_family` or else the family its snapshot lease
/// names), then from every
/// active family arena; one missing from all of them is dangling. Blobs found in a family (and
/// their children) stay out of `parent_of`, since they are not expected in the `store` listing.
pub(crate) fn trace_roots<S: BlobStore + ?Sized>(
    store: &S,
    families: Option<(&FamilyRegistry, &FamilyArenaStore)>,
    verify: bool,
    roots: Vec<BlobId>,
    root_family: Option<FamilyId>,
) -> Result<Traced, RegistryError> {
    trace_roots_with_skip(store, families, verify, roots, root_family, false, |_| None)
}

/// Like [`trace_roots`], but skips fetching and descending into any `BlobClass::Index` node for
/// which `should_skip(id)` returns `Some(cached_scope)`. When `track_scopes` is `true` and the
/// trace completes with no dangling refs, `Traced::index_scopes` contains the exact transitive
/// [`ClosureScope`] of every visited (and skipped) `BlobClass::Index` node.
pub(crate) fn trace_roots_with_skip<S, F>(
    store: &S,
    families: Option<(&FamilyRegistry, &FamilyArenaStore)>,
    verify: bool,
    roots: Vec<BlobId>,
    root_family: Option<FamilyId>,
    track_scopes: bool,
    mut should_skip: F,
) -> Result<Traced, RegistryError>
where
    S: BlobStore + ?Sized,
    F: FnMut(BlobId) -> Option<ClosureScope>,
{
    let family_ids = families
        .map(|(registry, _)| registry.family_ids())
        .unwrap_or_default();
    let mut family_of: HashMap<BlobId, FamilyId> = HashMap::new();
    let mut marked = HashSet::new();
    let mut parent_of = HashMap::new();
    let mut queue: VecDeque<(Option<BlobId>, BlobId)> = VecDeque::new();
    let mut root_count = 0usize;

    let mut index_scopes: HashMap<BlobId, ClosureScope> = HashMap::new();
    let mut skipped_indices: HashSet<BlobId> = HashSet::new();
    let mut reverse_edges: HashMap<BlobId, Vec<BlobId>> = HashMap::new();
    let mut scope_worklist: VecDeque<BlobId> = VecDeque::new();

    for id in roots {
        if marked.insert(id) {
            root_count += 1;
            parent_of.insert(id, None);
            queue.push_back((None, id));
        }
    }

    let mut dangling_refs = Vec::new();
    let mut dangling_ids = HashSet::new();

    while let Some((parent, id)) = queue.pop_front() {
        if id.tag.class() != BlobClass::Index {
            continue;
        }
        if let Some(cached_scope) = should_skip(id) {
            if track_scopes {
                index_scopes.insert(id, cached_scope);
                skipped_indices.insert(id);
                if cached_scope != ClosureScope::SharedOnly {
                    scope_worklist.push_back(id);
                }
            }
            continue;
        }

        let mut bytes = fetch(store, &id, verify);
        let mut home = None;
        if let (Err(BlobError::NotFound(_)), Some((registry, arena))) = (&bytes, families) {
            let hint = match parent {
                Some(p) => family_of.get(&p).copied(),
                None => root_family
                    .or_else(|| registry.get_snapshot_lease(&id).and_then(|l| l.family_id)),
            };
            for fid in hint.into_iter().chain(family_ids.iter().copied()) {
                if !arena.family_dir(fid).try_exists()? {
                    continue;
                }
                match fetch(arena.family_store(fid)?.as_ref(), &id, verify) {
                    Err(BlobError::NotFound(_)) => {}
                    other => {
                        bytes = other;
                        home = Some(fid);
                        break;
                    }
                }
            }
        }
        if let Some(fid) = home {
            family_of.insert(id, fid);
            parent_of.remove(&id);
        }

        let reason = match bytes {
            Ok(raw) => match IndexEnvelope::parse_refs(&raw) {
                Ok((_kind, refs)) => {
                    if track_scopes {
                        let local_scope = match home {
                            None => ClosureScope::SharedOnly,
                            Some(fid) => ClosureScope::SingleFamilyArena(fid),
                        };
                        index_scopes.insert(id, local_scope);
                        if local_scope != ClosureScope::SharedOnly {
                            scope_worklist.push_back(id);
                        }
                    }
                    for child in refs {
                        if track_scopes && child.tag.class() == BlobClass::Index {
                            reverse_edges.entry(child).or_default().push(id);
                        }
                        if marked.insert(child) {
                            if home.is_none() {
                                parent_of.insert(child, Some(id));
                            }
                            queue.push_back((Some(id), child));
                        }
                    }
                    continue;
                }
                Err(err) => DanglingReason::InvalidIndexEnvelope(err.to_string()),
            },
            Err(BlobError::NotFound(_)) => DanglingReason::MissingIndexBlob,
            Err(err @ BlobError::BlobIdMismatch { .. }) if verify => {
                DanglingReason::InvalidIndexEnvelope(err.to_string())
            }
            // Fail closed on transient store/I/O errors.
            Err(other) => return Err(RegistryError::Blob(other)),
        };
        dangling_ids.insert(id);
        dangling_refs.push(DanglingRef {
            parent,
            missing: id,
            reason,
        });
    }

    if track_scopes && dangling_refs.is_empty() {
        while let Some(child) = scope_worklist.pop_front() {
            let child_scope = index_scopes[&child];
            if let Some(parents) = reverse_edges.get(&child) {
                for &parent in parents {
                    if let Some(&prev) = index_scopes.get(&parent) {
                        let merged = prev.merge(child_scope);
                        if merged != prev {
                            index_scopes.insert(parent, merged);
                            scope_worklist.push_back(parent);
                        }
                    }
                }
            }
        }
    }

    Ok(Traced {
        root_count,
        marked,
        parent_of,
        dangling_refs,
        dangling_ids,
        index_scopes,
        skipped_indices,
    })
}

/// Verify that every blob reachable from `roots` (transitively across `IndexEnvelope` refs)
/// currently exists in `store`. Returns a sorted list of any broken/missing references.
pub fn verify_reachable_closure<S: BlobStore + ?Sized>(
    store: &S,
    roots: &[BlobId],
) -> Result<Vec<DanglingRef>, RegistryError> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut dangling = Vec::new();

    for &root in roots {
        if visited.insert(root) {
            queue.push_back((None, root));
        }
    }

    while let Some((parent, id)) = queue.pop_front() {
        match id.tag.class() {
            BlobClass::Index => match store.get(&id) {
                Ok(raw) => match IndexEnvelope::parse_refs(&raw) {
                    Ok((_kind, refs)) => {
                        for child in refs {
                            if visited.insert(child) {
                                queue.push_back((Some(id), child));
                            }
                        }
                    }
                    Err(err) => dangling.push(DanglingRef {
                        parent,
                        missing: id,
                        reason: DanglingReason::InvalidIndexEnvelope(err.to_string()),
                    }),
                },
                Err(BlobError::NotFound(_)) => dangling.push(DanglingRef {
                    parent,
                    missing: id,
                    reason: DanglingReason::MissingIndexBlob,
                }),
                Err(err) => return Err(RegistryError::Blob(err)),
            },
            BlobClass::Data => match store.head(&id)? {
                Some(_) => {}
                None => dangling.push(DanglingRef {
                    parent,
                    missing: id,
                    reason: DanglingReason::MissingDataBlob,
                }),
            },
        }
    }

    sort_dangling_refs(&mut dangling);
    Ok(dangling)
}

fn sort_dangling_refs(refs: &mut [DanglingRef]) {
    refs.sort_by_key(|r| (r.missing, r.parent));
}
