#![forbid(unsafe_code)]

//! Durable [`FamilyRegistry`] integration for [`SnapshotCommittedHook`].
//!
//! Bridges `rvisor-worker`'s off-loop snapshot-commit notification seam into
//! storage's crash-safe [`FamilyRegistry`] (`rvisor-infra-registry`), allocating
//! one [`FamilyId`] per job on first snapshot (unless pre-bound via
//! [`FamilyRegistrySnapshotHook::bind_job_family`] for clone/resume) and
//! registering a leased [`rvisor_infra_registry::SnapshotLease`] for every
//! committed snapshot manifest.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::FamilyId;
use rvisor_infra_registry::{FamilyRegistry, MAX_LEASE_TTL_MS, RegistryError};
use rvisor_protocol::{JobId, SnapshotMode};

use crate::hooks::{SnapshotCommitEvent, SnapshotCommittedHook};

/// Default snapshot lease TTL (24 hours in milliseconds), well within
/// [`MAX_LEASE_TTL_MS`].
pub const DEFAULT_SNAPSHOT_LEASE_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// Observability snapshot returned by [`FamilyRegistrySnapshotHook::stats`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FamilyHookStats {
    /// Total committed snapshots successfully registered in [`FamilyRegistry`].
    pub registered: u64,
    /// Total snapshot registration attempts that failed with a [`RegistryError`].
    pub errors: u64,
    /// Most recent error message recorded by the hook, if any.
    pub last_error: Option<String>,
}

/// [`SnapshotCommittedHook`] implementation that durably registers committed
/// snapshot manifests in storage's [`FamilyRegistry`].
///
/// Lock discipline: `job_families` is NEVER held across disk I/O in
/// [`FamilyRegistry::try_create_family`] or
/// [`FamilyRegistry::register_leased_snapshot`]. Concurrent first-snapshot
/// calls for the same [`JobId`] converge cleanly onto a single [`FamilyId`].
pub struct FamilyRegistrySnapshotHook {
    registry: Arc<FamilyRegistry>,
    default_lease_ttl_ms: u64,
    job_families: Mutex<HashMap<JobId, FamilyId>>,
    registered: AtomicU64,
    errors: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl fmt::Debug for FamilyRegistrySnapshotHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tracked_jobs = self
            .job_families
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("FamilyRegistrySnapshotHook")
            .field("default_lease_ttl_ms", &self.default_lease_ttl_ms)
            .field("tracked_jobs", &tracked_jobs)
            .field("registered", &self.registered.load(Ordering::Relaxed))
            .field("errors", &self.errors.load(Ordering::Relaxed))
            .field("registry", &self.registry)
            .finish()
    }
}

impl FamilyRegistrySnapshotHook {
    /// Create a new hook registering committed snapshots with `default_lease_ttl_ms`.
    ///
    /// Rejects `default_lease_ttl_ms == 0` or values exceeding [`MAX_LEASE_TTL_MS`]
    /// with [`RegistryError::InvalidInput`].
    pub fn new(
        registry: Arc<FamilyRegistry>,
        default_lease_ttl_ms: u64,
    ) -> Result<Self, RegistryError> {
        if default_lease_ttl_ms == 0 || default_lease_ttl_ms > MAX_LEASE_TTL_MS {
            return Err(RegistryError::InvalidInput(format!(
                "snapshot lease ttl_ms must be in 1..={MAX_LEASE_TTL_MS}, got {default_lease_ttl_ms}"
            )));
        }
        Ok(Self {
            registry,
            default_lease_ttl_ms,
            job_families: Mutex::new(HashMap::new()),
            registered: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            last_error: Mutex::new(None),
        })
    }

    /// Create a new hook using [`DEFAULT_SNAPSHOT_LEASE_TTL_MS`] (24 hours).
    pub fn with_default_ttl(registry: Arc<FamilyRegistry>) -> Self {
        Self::new(registry, DEFAULT_SNAPSHOT_LEASE_TTL_MS)
            .expect("DEFAULT_SNAPSHOT_LEASE_TTL_MS is strictly within 1..=MAX_LEASE_TTL_MS")
    }

    /// Pre-bind `job_id` to an existing [`FamilyId`] (for example when resuming
    /// or cloning a sandbox from an existing family).
    pub fn bind_job_family(&self, job_id: JobId, family_id: FamilyId) {
        self.job_families
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id, family_id);
    }

    /// Return the [`FamilyId`] currently associated with `job_id`, if any.
    pub fn family_for_job(&self, job_id: JobId) -> Option<FamilyId> {
        self.job_families
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&job_id)
            .copied()
    }

    /// Remove `job_id` from the in-memory job-to-family map without touching
    /// any existing snapshot leases or family records in [`FamilyRegistry`].
    pub fn unbind_job(&self, job_id: JobId) -> Option<FamilyId> {
        self.job_families
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id)
    }

    /// Return the underlying [`FamilyRegistry`] handle.
    pub fn registry(&self) -> &Arc<FamilyRegistry> {
        &self.registry
    }

    /// Return a point-in-time snapshot of hook observability counters and last error.
    pub fn stats(&self) -> FamilyHookStats {
        let last_error = self
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        FamilyHookStats {
            registered: self.registered.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            last_error,
        }
    }

    fn resolve_or_create_family(&self, job_id: JobId) -> Result<FamilyId, RegistryError> {
        if let Some(existing) = self.family_for_job(job_id) {
            return Ok(existing);
        }

        // Perform durable family allocation strictly outside `job_families` lock.
        let created = self.registry.try_create_family(None)?;

        // Re-acquire lock and converge onto any family concurrently inserted by
        // another snapshot thread or by `bind_job_family`. An unused `created`
        // family has zero live snapshots and is reclaimed after `grace_period_ms`.
        let mut guard = self.job_families.lock().unwrap_or_else(|e| e.into_inner());
        let family_id = *guard.entry(job_id).or_insert(created);
        Ok(family_id)
    }

    fn record_error(&self, event: &SnapshotCommitEvent, err: &RegistryError) {
        let msg = format!(
            "family_hook registration failed for job {}:{} manifest {:?} mode {:?}: {err}",
            event.job_id.shard, event.job_id.sequence, event.manifest_blob_id, event.mode
        );
        self.errors.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
        eprintln!("rvisor-worker: {msg}");
    }

    fn lease_ttl_for_mode(&self, mode: SnapshotMode) -> u64 {
        // Every committed snapshot mode keeps a family-scoped lease until GC/expiry:
        // - `Fork`: branches a live sandbox into a reusable checkpoint whose delta chain
        //   must remain rooted until explicitly pinned, dropped, or expired.
        // - `Stop`: checkpoints a stopping sandbox so a subsequent resume can restore it
        //   without racing GC.
        // - `Pass`: background pre-copy / spot-exposure pass; rooting the manifest ensures
        //   reclaim/failover can restore from the latest pass while superseded passes expire.
        // - `Move`: live-migration handoff checkpoint; rooting the manifest protects the
        //   transfer across the source-to-destination handoff window.
        match mode {
            SnapshotMode::Fork => self.default_lease_ttl_ms,
            SnapshotMode::Stop => self.default_lease_ttl_ms,
            SnapshotMode::Pass => self.default_lease_ttl_ms,
            SnapshotMode::Move => self.default_lease_ttl_ms,
        }
    }
}

impl SnapshotCommittedHook for FamilyRegistrySnapshotHook {
    fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
        let ttl_ms = self.lease_ttl_for_mode(event.mode);
        let family_id = match self.resolve_or_create_family(event.job_id) {
            Ok(fid) => fid,
            Err(err) => {
                self.record_error(&event, &err);
                return;
            }
        };

        // `SnapshotCommitEvent` does not carry `bytes_written`; pass `0` for
        // `added_delta_bytes`.
        match self.registry.register_leased_snapshot(
            event.manifest_blob_id,
            Some(family_id),
            ttl_ms,
            0,
        ) {
            Ok(()) => {
                self.registered.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                self.record_error(&event, &err);
            }
        }
    }
}
