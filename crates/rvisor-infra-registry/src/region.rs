//! Multi-region replication status, region health/blackout transitions,
//! planned region-evacuation closure copy, and strict GC sweep-pause gating.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, RwLock};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, EvacuationConfig, EvacuationReport, FamilyArenaStore,
    FamilyId, IndexEnvelope, ReplicatedRegionStore, ReplicationStats,
};

use crate::error::{DanglingReason, DanglingRef, RegistryError};
use crate::family::FamilyRegistry;
use crate::gc::FamilyArenas;
use crate::registry::ManifestRegistry;
use crate::roots::{LiveRootSource, VolumeRootSource};

// -----------------------------------------------------------------------------
// GC Sweep-Pause Gate
// -----------------------------------------------------------------------------

struct SweepGateState {
    active_sweeps: usize,
    active_pauses: usize,
    next_pause_token: u64,
    pause_reasons: Vec<(u64, String)>,
}

struct SweepGateInner {
    state: Mutex<SweepGateState>,
    sweep_drained_cv: Condvar,
}

/// Concurrency gate that coordinates garbage-collection sweeps with planned region evacuations.
///
/// - Sweeps call [`SweepGate::try_enter_sweep`], which fails closed immediately with
///   [`RegistryError::SweepPaused`] if any pause is active (never blocking HTTP GC endpoints).
/// - Evacuations call [`SweepGate::acquire_sweep_pause`], which immediately blocks any new
///   sweeps from starting, waits for all in-flight sweeps to exit, and returns an RAII
///   [`SweepPauseGuard`] that releases the pause on drop (even on error or unwind).
#[derive(Clone)]
pub struct SweepGate {
    inner: Arc<SweepGateInner>,
}

impl fmt::Debug for SweepGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("SweepGate")
            .field("active_sweeps", &guard.active_sweeps)
            .field("active_pauses", &guard.active_pauses)
            .field(
                "pause_reason",
                &guard.pause_reasons.first().map(|(_, r)| r.as_str()),
            )
            .finish()
    }
}

impl Default for SweepGate {
    fn default() -> Self {
        Self::new()
    }
}

impl SweepGate {
    /// Construct a new unpaused [`SweepGate`].
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SweepGateInner {
                state: Mutex::new(SweepGateState {
                    active_sweeps: 0,
                    active_pauses: 0,
                    next_pause_token: 1,
                    pause_reasons: Vec::new(),
                }),
                sweep_drained_cv: Condvar::new(),
            }),
        }
    }

    /// Attempt to enter a GC sweep.
    ///
    /// Fails closed immediately with [`RegistryError::SweepPaused`] if any sweep pause is active.
    /// Otherwise increments the active sweep count and returns an RAII [`SweepRunGuard`].
    pub fn try_enter_sweep(&self) -> Result<SweepRunGuard, RegistryError> {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_pauses > 0 {
            let reason = guard
                .pause_reasons
                .first()
                .map(|(_, r)| r.clone())
                .unwrap_or_else(|| "sweep paused".to_owned());
            return Err(RegistryError::SweepPaused { reason });
        }
        guard.active_sweeps += 1;
        Ok(SweepRunGuard {
            inner: Arc::clone(&self.inner),
        })
    }

    /// Acquire a sweep pause with `reason`.
    ///
    /// Prevents any new sweep from entering immediately, then waits until all currently
    /// executing sweeps drop their [`SweepRunGuard`] before returning an RAII
    /// [`SweepPauseGuard`].
    pub fn acquire_sweep_pause(&self, reason: impl Into<String>) -> SweepPauseGuard {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let token = guard.next_pause_token;
        guard.next_pause_token = guard.next_pause_token.wrapping_add(1);
        guard.active_pauses += 1;
        guard.pause_reasons.push((token, reason.into()));

        while guard.active_sweeps > 0 {
            guard = self
                .inner
                .sweep_drained_cv
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }

        SweepPauseGuard {
            inner: Arc::clone(&self.inner),
            token,
        }
    }

    /// Return `true` if at least one sweep pause is currently active.
    pub fn is_paused(&self) -> bool {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_pauses > 0
    }

    /// Return the active pause reason, if any sweep pause is currently held.
    pub fn pause_reason(&self) -> Option<String> {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_pauses == 0 {
            None
        } else {
            Some(
                guard
                    .pause_reasons
                    .first()
                    .map(|(_, r)| r.clone())
                    .unwrap_or_else(|| "sweep paused".to_owned()),
            )
        }
    }

    /// Return the number of currently active GC sweeps.
    pub fn active_sweeps(&self) -> usize {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_sweeps
    }
}

/// RAII guard representing an active GC sweep registered with [`SweepGate`].
pub struct SweepRunGuard {
    inner: Arc<SweepGateInner>,
}

impl fmt::Debug for SweepRunGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SweepRunGuard").finish()
    }
}

impl Drop for SweepRunGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_sweeps = guard.active_sweeps.saturating_sub(1);
        if guard.active_sweeps == 0 {
            self.inner.sweep_drained_cv.notify_all();
        }
    }
}

/// RAII guard representing an active GC sweep pause registered with [`SweepGate`].
pub struct SweepPauseGuard {
    inner: Arc<SweepGateInner>,
    token: u64,
}

impl fmt::Debug for SweepPauseGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SweepPauseGuard")
            .field("token", &self.token)
            .finish()
    }
}

impl Drop for SweepPauseGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_pauses = guard.active_pauses.saturating_sub(1);
        guard.pause_reasons.retain(|(tok, _)| *tok != self.token);
    }
}

// -----------------------------------------------------------------------------
// Region Health State & Replication Controller
// -----------------------------------------------------------------------------

/// Operational health state tracked per region by [`RegionReplicationController`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegionHealthState {
    Healthy,
    Degraded,
    Blackout,
    Recovering,
}

impl RegionHealthState {
    /// Canonical lowercase wire representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Blackout => "blackout",
            Self::Recovering => "recovering",
        }
    }

    /// Parse a canonical lowercase region health state string.
    pub fn parse(s: &str) -> Result<Self, RegistryError> {
        match s {
            "healthy" => Ok(Self::Healthy),
            "degraded" => Ok(Self::Degraded),
            "blackout" => Ok(Self::Blackout),
            "recovering" => Ok(Self::Recovering),
            other => Err(RegistryError::InvalidInput(format!(
                "invalid region health state '{other}': expected one of healthy, degraded, blackout, recovering"
            ))),
        }
    }
}

impl fmt::Display for RegionHealthState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of a region health state transition via [`RegionReplicationController::set_region_state`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionStateTransition {
    pub region: String,
    pub previous_state: RegionHealthState,
    pub state: RegionHealthState,
    pub blackout: bool,
}

/// Point-in-time snapshot of multi-region replication status and sweep-gate state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicationStatus {
    pub local_region: String,
    pub groups: BTreeMap<String, Vec<String>>,
    pub same_group_peers: Vec<String>,
    pub region_states: BTreeMap<String, RegionHealthState>,
    pub blackout_regions: Vec<String>,
    pub sweep_paused: bool,
    pub sweep_pause_reason: Option<String>,
    pub stats: ReplicationStats,
}

/// Control-plane coordinator for multi-region blob replication status, region blackout
/// fencing transitions, and repeatable planned region evacuations.
pub struct RegionReplicationController {
    store: Arc<ReplicatedRegionStore>,
    registry: Arc<ManifestRegistry>,
    live_roots: Arc<dyn LiveRootSource>,
    volume_roots: Arc<dyn VolumeRootSource>,
    families: Option<FamilyArenas>,
    sweep_gate: Arc<SweepGate>,
    region_states: RwLock<BTreeMap<String, RegionHealthState>>,
}

impl fmt::Debug for RegionReplicationController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegionReplicationController")
            .field("local_region", &self.store.local_region())
            .field("has_family_registry", &self.families.is_some())
            .field("sweep_paused", &self.sweep_gate.is_paused())
            .finish()
    }
}

impl RegionReplicationController {
    /// Construct a new [`RegionReplicationController`], initializing health state for
    /// `store.local_region()`, every region in `store.topology().groups()`, and every
    /// configured peer in `store.peer_regions()`.
    pub fn new(
        store: Arc<ReplicatedRegionStore>,
        registry: Arc<ManifestRegistry>,
        live_roots: Arc<dyn LiveRootSource>,
        volume_roots: Arc<dyn VolumeRootSource>,
        sweep_gate: Arc<SweepGate>,
    ) -> Self {
        let mut initial_states = BTreeMap::new();
        let state_for = |region: &str| {
            if store.is_region_blackout(region) {
                RegionHealthState::Blackout
            } else {
                RegionHealthState::Healthy
            }
        };

        let local = store.local_region();
        initial_states.insert(local.to_owned(), state_for(local));
        for members in store.topology().groups().values() {
            for region in members {
                initial_states.insert(region.clone(), state_for(region));
            }
        }
        for peer in store.peer_regions() {
            let state = state_for(&peer);
            initial_states.insert(peer, state);
        }

        Self {
            store,
            registry,
            live_roots,
            volume_roots,
            families: None,
            sweep_gate,
            region_states: RwLock::new(initial_states),
        }
    }

    /// Attach a [`FamilyRegistry`] and [`FamilyArenaStore`] so planned evacuations include
    /// active family `base_image`, profile hints, shared snapshots, and any shared-store
    /// blobs referenced through family-arena-scoped snapshots.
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

    /// Return the shared [`SweepGate`].
    pub fn sweep_gate(&self) -> &Arc<SweepGate> {
        &self.sweep_gate
    }

    /// Return the underlying [`ReplicatedRegionStore`].
    pub fn store(&self) -> &Arc<ReplicatedRegionStore> {
        &self.store
    }

    /// Return a snapshot of replication topology, per-region health states, blackout fencing,
    /// sweep-pause state, and live replication statistics.
    pub fn status(&self) -> ReplicationStatus {
        let groups = self
            .store
            .topology()
            .groups()
            .iter()
            .map(|(group, members)| (group.clone(), members.iter().cloned().collect()))
            .collect();
        let region_states = self
            .region_states
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        ReplicationStatus {
            local_region: self.store.local_region().to_owned(),
            groups,
            same_group_peers: self.store.same_group_peers().to_vec(),
            region_states,
            blackout_regions: self.store.blackout_regions(),
            sweep_paused: self.sweep_gate.is_paused(),
            sweep_pause_reason: self.sweep_gate.pause_reason(),
            stats: self.store.stats(),
        }
    }

    /// Transition `region` to `state`, synchronizing blackout fencing on the underlying
    /// [`ReplicatedRegionStore`].
    pub fn set_region_state(
        &self,
        region: &str,
        state: RegionHealthState,
    ) -> Result<RegionStateTransition, RegistryError> {
        let mut states = self
            .region_states
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = states.get_mut(region) else {
            return Err(RegistryError::NotFound(format!(
                "unknown region '{region}'"
            )));
        };
        let previous_state = *entry;
        *entry = state;

        match state {
            RegionHealthState::Blackout => self.store.mark_region_blackout(region),
            RegionHealthState::Healthy
            | RegionHealthState::Degraded
            | RegionHealthState::Recovering => self.store.clear_region_blackout(region),
        }

        let blackout = self.store.is_region_blackout(region);
        Ok(RegionStateTransition {
            region: region.to_owned(),
            previous_state,
            state,
            blackout,
        })
    }

    /// Fail-closed collection of all live shared-store root [`BlobId`]s across:
    /// 1. [`ManifestRegistry`] committed roots (strict) and uploaded pre-upload reservation pins,
    /// 2. [`LiveRootSource::live_job_roots`],
    /// 3. [`VolumeRootSource::live_volume_roots`], and
    /// 4. optional [`FamilyRegistry::global_roots_at`] (resolving family-arena-only index blobs
    ///    via [`FamilyArenaStore`] to discover their shared-store descendants).
    ///
    /// Returns a deterministically sorted, deduplicated list of shared-store root [`BlobId`]s.
    pub fn gather_all_live_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let now = self.registry.clock().now_unix_ms();
        let (committed, reserved) = self.registry.collect_committed_and_reserved(now);
        let live_job_roots = self.live_roots.live_job_roots()?;
        let volume_roots = self.volume_roots.live_volume_roots()?;

        let local_store = self.store.local_store();
        let mut roots = BTreeSet::new();
        roots.extend(committed);
        for id in reserved {
            if local_store.head(&id)?.is_some() {
                roots.insert(id);
            }
        }
        roots.extend(live_job_roots);
        roots.extend(volume_roots.iter_all());
        if let Some(fa) = &self.families {
            resolve_family_roots(local_store.as_ref(), fa, now, &mut roots)?;
        }
        Ok(roots.into_iter().collect())
    }

    /// Execute a repeatable planned region-evacuation closure copy from `source_region` to
    /// `target_region`, holding a strict GC sweep pause across all passes.
    pub fn evacuate_region(
        &self,
        source_region: &str,
        target_region: &str,
        cfg: &EvacuationConfig,
    ) -> Result<EvacuationReport, RegistryError> {
        if source_region != self.store.local_region() {
            return Err(RegistryError::InvalidInput(format!(
                "source region '{source_region}' does not match local region '{}'",
                self.store.local_region()
            )));
        }
        if target_region.is_empty() {
            return Err(RegistryError::InvalidInput(
                "evacuation target_region must not be empty".into(),
            ));
        }
        if target_region == source_region {
            return Err(RegistryError::InvalidInput(format!(
                "cannot evacuate region '{source_region}' to itself"
            )));
        }

        {
            let states = self.region_states.read().unwrap_or_else(|e| e.into_inner());
            let Some(&target_state) = states.get(target_region) else {
                return Err(RegistryError::NotFound(format!(
                    "unknown target region '{target_region}'"
                )));
            };
            if target_state == RegionHealthState::Blackout
                || self.store.is_region_blackout(target_region)
            {
                return Err(RegistryError::RegionBlackout {
                    region: target_region.to_owned(),
                });
            }
        }

        if !self.store.has_peer_store(target_region) {
            return Err(RegistryError::InvalidInput(format!(
                "target region '{target_region}' has no configured peer store"
            )));
        }

        if let Err(err) = cfg.validate() {
            return Err(RegistryError::InvalidInput(err.to_string()));
        }

        let _pause = self
            .sweep_gate
            .acquire_sweep_pause(format!("evacuate {source_region} -> {target_region}"));

        let mut root_err: Option<RegistryError> = None;
        let res = self.store.evacuate_to_region(
            target_region,
            |_pass_index| match self.gather_all_live_roots() {
                Ok(roots) => Ok(roots),
                Err(err) => {
                    let msg = err.to_string();
                    root_err = Some(err);
                    Err(BlobError::InvalidConfig(msg))
                }
            },
            cfg,
        );

        if let Some(err) = root_err {
            return Err(err);
        }

        res.map_err(|err| {
            if self.store.is_region_blackout(target_region) {
                RegistryError::RegionBlackout {
                    region: target_region.to_owned(),
                }
            } else {
                RegistryError::Blob(err)
            }
        })
    }
}

fn resolve_family_roots(
    local_store: &dyn BlobStore,
    fa: &FamilyArenas,
    now: u64,
    shared_roots: &mut BTreeSet<BlobId>,
) -> Result<(), RegistryError> {
    let family_roots = fa.registry.global_roots_at(now);
    if family_roots.is_empty() {
        return Ok(());
    }

    let family_ids = fa.registry.family_ids();
    let mut family_of: HashMap<BlobId, FamilyId> = HashMap::new();
    let mut visited_arena: HashSet<BlobId> = HashSet::new();
    let mut worklist: VecDeque<(Option<BlobId>, BlobId)> = VecDeque::new();

    for root in family_roots {
        if local_store.head(&root)?.is_some() {
            shared_roots.insert(root);
            continue;
        }
        if root.tag.class() == BlobClass::Index {
            if visited_arena.insert(root) {
                worklist.push_back((None, root));
            }
        } else if find_in_family_arenas(fa, &family_ids, None, &root)?.is_none() {
            return Err(RegistryError::MarkAborted {
                dangling_refs: vec![DanglingRef {
                    parent: None,
                    missing: root,
                    reason: DanglingReason::MissingDataBlob,
                }],
            });
        }
    }

    while let Some((parent, id)) = worklist.pop_front() {
        let hint = match parent {
            Some(p) => family_of.get(&p).copied(),
            None => fa
                .registry
                .get_snapshot_lease(&id)
                .and_then(|lease| lease.family_id),
        };

        let Some((fid, bytes)) = fetch_from_family_arenas(fa, &family_ids, hint, &id)? else {
            return Err(RegistryError::MarkAborted {
                dangling_refs: vec![DanglingRef {
                    parent,
                    missing: id,
                    reason: DanglingReason::MissingIndexBlob,
                }],
            });
        };
        family_of.insert(id, fid);

        let (_kind, refs) =
            IndexEnvelope::parse_refs(&bytes).map_err(|err| RegistryError::MarkAborted {
                dangling_refs: vec![DanglingRef {
                    parent,
                    missing: id,
                    reason: DanglingReason::InvalidIndexEnvelope(err.to_string()),
                }],
            })?;

        for child in refs {
            if local_store.head(&child)?.is_some() {
                shared_roots.insert(child);
            } else if child.tag.class() == BlobClass::Index && visited_arena.insert(child) {
                worklist.push_back((Some(id), child));
            }
        }
    }

    Ok(())
}

fn fetch_from_family_arenas(
    fa: &FamilyArenas,
    family_ids: &[FamilyId],
    hint: Option<FamilyId>,
    id: &BlobId,
) -> Result<Option<(FamilyId, Vec<u8>)>, RegistryError> {
    for fid in hint
        .into_iter()
        .chain(family_ids.iter().copied().filter(|&f| Some(f) != hint))
    {
        if !fa.arena.family_dir(fid).try_exists()? {
            continue;
        }
        match fa.arena.family_store(fid)?.get(id) {
            Ok(bytes) => return Ok(Some((fid, bytes))),
            Err(BlobError::NotFound(_)) => {}
            Err(other) => return Err(RegistryError::Blob(other)),
        }
    }
    Ok(None)
}

fn find_in_family_arenas(
    fa: &FamilyArenas,
    family_ids: &[FamilyId],
    hint: Option<FamilyId>,
    id: &BlobId,
) -> Result<Option<FamilyId>, RegistryError> {
    for fid in hint
        .into_iter()
        .chain(family_ids.iter().copied().filter(|&f| Some(f) != hint))
    {
        if !fa.arena.family_dir(fid).try_exists()? {
            continue;
        }
        if fa.arena.family_store(fid)?.head(id)?.is_some() {
            return Ok(Some(fid));
        }
    }
    Ok(None)
}
