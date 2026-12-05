#[cfg(test)]
use super::store::compute_replica_request_id;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use crate::routes::{generate_request_id, now_unix_ms};
use rvisor_protocol::{JobId, ProjectId, RequestId};

use crate::function_store::{FunctionBackingError, MAX_FUNCTION_CAS_RETRIES};
use crate::variant_pools::{
    MAX_VARIANT_POOLS_PER_TEMPLATE, ResolvedVariantRouting, ServerTemplateSpec, VariantPoolError,
    VariantPoolSpec,
};

use super::model::{
    CachedEntryLookup, FunctionPoolEntry, FunctionPoolError, FunctionPoolRecord,
    FunctionPoolUpdate, FunctionRevision, QueueSample, RevisionQueueState, StoredRevision,
    WarmAdmissionOutcome, normalize_optional_string,
};
use super::store::{
    CasEntryError, CasModifyAction, FunctionPoolStore, apply_retire_to_entry,
    apply_rollback_to_entry, apply_update_to_entry, derive_queue_object_id,
};

impl FunctionPoolStore {
    pub(super) fn get_last_sample(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Option<QueueSample> {
        let guard = self.last_samples.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(tenant_id, name.to_owned(), revision))
            .map(|state| state.sample)
    }

    pub(super) fn set_last_sample(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
        sample: QueueSample,
        received_at_unix_ms: u64,
    ) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            (tenant_id, name.to_owned(), revision),
            RevisionQueueState {
                sample,
                received_at_unix_ms,
                admitted_since_sample: 0,
            },
        );
    }

    /// Estimate queued depth (`last_sample.queued + admitted_since_sample`) when the revision has
    /// a sample received within `stale_ms` on the API's clock. Returns `None` when no fresh
    /// sample is available because the API has no data client and will not guess.
    ///
    /// Both the sample and `admitted_since_sample` live in memory per API process: with several
    /// API processes, `max_queued` can be exceeded by what the others admitted between samples,
    /// and an admission racing a new sample (`set_last_sample`) may not be counted against it.
    pub(super) fn fresh_estimated_queued(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
        now_ms: u64,
        stale_ms: u64,
    ) -> Option<u64> {
        let guard = self.last_samples.read().unwrap_or_else(|e| e.into_inner());
        let state = guard.get(&(tenant_id, name.to_owned(), revision))?;
        state.fresh_queued(now_ms, stale_ms)
    }

    pub(super) fn record_admitted_since_sample(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
        count: u64,
    ) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.get_mut(&(tenant_id, name.to_owned(), revision)) {
            state.admitted_since_sample = state.admitted_since_sample.saturating_add(count);
        }
    }

    /// Re-validate the warm fast-path snapshot against this process's cache, verify `max_queued`
    /// against any fresh sample, and record `count` as admitted (or `rejected` on `429`).
    ///
    /// Lock order: `cache` (read) -> `last_samples` (write) -> `admission_counters` (write).
    /// Returns `Stale` without recording anything when the cached function is absent, changed
    /// generation/slot seed or current revision, or any counted active replica is no longer
    /// tracked or has been marked `stopping`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_record_warm_admission(
        &self,
        tenant_id: ProjectId,
        name: &str,
        generation: u64,
        slot_seed: RequestId,
        revision: u64,
        counted_replicas: &[JobId],
        max_queued: Option<u64>,
        count: u64,
        now_ms: u64,
        stale_ms: u64,
    ) -> WarmAdmissionOutcome {
        let cache_key = (tenant_id, name.to_owned());
        let cache_guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let valid = cache_guard.entries.get(&cache_key).is_some_and(|cached| {
            cached.generation == generation
                && cached.slot_seed == slot_seed
                && cached.current.revision == revision
                && cached.revisions.get(&revision).is_some_and(|cached_rev| {
                    !counted_replicas.is_empty()
                        && counted_replicas.iter().all(|&job_id| {
                            cached_rev
                                .replicas
                                .iter()
                                .any(|r| r.job_id == job_id && !r.stopping)
                        })
                })
        });
        if !valid {
            return WarmAdmissionOutcome::Stale;
        }

        let rev_key = (tenant_id, name.to_owned(), revision);
        let mut samples_guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        let mut rejected_queued = None;
        if let Some(state) = samples_guard.get_mut(&rev_key) {
            if let Some(limit) = max_queued
                && let Some(queued) = state.fresh_queued(now_ms, stale_ms)
                && queued.saturating_add(count) > limit
            {
                rejected_queued = Some(queued);
            } else {
                state.admitted_since_sample = state.admitted_since_sample.saturating_add(count);
            }
        }
        let mut counters_guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = counters_guard.entry(rev_key).or_default();
        if let Some(queued) = rejected_queued {
            entry.rejected = entry.rejected.saturating_add(count);
            return WarmAdmissionOutcome::QueueFull(queued);
        }
        entry.accepted = entry.accepted.saturating_add(count);
        WarmAdmissionOutcome::Admitted
    }

    /// Re-validate against this process's cache and record `count` in `rejected` on the
    /// lock-free `429 queue_full` fast path.
    ///
    /// Lock order: `cache` (read) -> `admission_counters` (write). Returns `false` without
    /// recording anything when the function is no longer present in the cache with the same
    /// generation/slot seed and current revision.
    pub(super) fn try_record_fast_rejected(
        &self,
        tenant_id: ProjectId,
        name: &str,
        generation: u64,
        slot_seed: RequestId,
        revision: u64,
        count: u64,
    ) -> bool {
        let cache_key = (tenant_id, name.to_owned());
        let cache_guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let valid = cache_guard.entries.get(&cache_key).is_some_and(|cached| {
            cached.generation == generation
                && cached.slot_seed == slot_seed
                && cached.current.revision == revision
                && cached.revisions.contains_key(&revision)
        });
        if !valid {
            return false;
        }
        let mut counters_guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = counters_guard
            .entry((tenant_id, name.to_owned(), revision))
            .or_default();
        entry.rejected = entry.rejected.saturating_add(count);
        true
    }

    pub(super) fn get_admission_counters(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> (u64, u64) {
        let guard = self
            .admission_counters
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(tenant_id, name.to_owned(), revision))
            .map_or((0, 0), |c| (c.accepted, c.rejected))
    }

    pub(super) fn record_accepted(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
        count: u64,
    ) {
        let mut guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry((tenant_id, name.to_owned(), revision))
            .or_default();
        entry.accepted = entry.accepted.saturating_add(count);
    }

    pub(super) fn record_rejected(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
        count: u64,
    ) {
        let mut guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry((tenant_id, name.to_owned(), revision))
            .or_default();
        entry.rejected = entry.rejected.saturating_add(count);
    }

    pub(super) fn remove_last_sample(&self, tenant_id: ProjectId, name: &str, revision: u64) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(tenant_id, name.to_owned(), revision));
        drop(guard);
        let mut cguard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        cguard.remove(&(tenant_id, name.to_owned(), revision));
    }

    pub(super) fn remove_all_last_samples(&self, tenant_id: ProjectId, name: &str) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(tid, n, _), _| !(*tid == tenant_id && n == name));
        drop(guard);
        let mut cguard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        cguard.retain(|(tid, n, _), _| !(*tid == tenant_id && n == name));
    }

    /// Validate and insert a new function pool record for `(record.tenant_id, record.name)`.
    pub fn create(
        &self,
        record: FunctionPoolRecord,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        self.create_entry(record).map(|e| e.current)
    }

    pub(super) fn create_entry(
        &self,
        mut record: FunctionPoolRecord,
    ) -> Result<FunctionPoolEntry, FunctionPoolError> {
        normalize_optional_string(&mut record.image);
        normalize_optional_string(&mut record.spec_digest);
        normalize_optional_string(&mut record.init_snapshot_id);
        normalize_optional_string(&mut record.base_snapshot_id);
        let slot_seed = generate_request_id();
        record.revision = 1;
        // Validate all caller-supplied fields (name, image, replicas, etc.) before
        // provisioning any durable queue in `rvisor-infra-data` so invalid requests
        // never create orphaned or malformed queues.
        record.queue_object_id = 1;
        record.validate()?;
        record.queue_object_id =
            match self
                .backing
                .provision_queue(record.tenant_id, &record.name, 1)
            {
                Ok(Some(qid)) if qid != 0 => qid,
                Ok(_) => derive_queue_object_id(record.tenant_id, &record.name, &slot_seed, 1, 0),
                Err(FunctionBackingError::Unavailable(msg)) => {
                    return Err(FunctionPoolError::Unavailable(msg));
                }
                Err(FunctionBackingError::CasMismatch { .. }) => {
                    return Err(FunctionPoolError::Internal(
                        "unexpected compare-and-set error provisioning function queue".to_owned(),
                    ));
                }
            };

        let now = now_unix_ms();
        if record.created_at_unix_ms == 0 {
            record.created_at_unix_ms = now;
        }
        if record.updated_at_unix_ms == 0 {
            record.updated_at_unix_ms = record.created_at_unix_ms;
        }

        let initial_rev = FunctionRevision {
            revision: 1,
            image: record.image.clone(),
            spec_digest: record.spec_digest.clone(),
            init_snapshot_id: record.init_snapshot_id.clone(),
            queue_object_id: record.queue_object_id,
            created_at_unix_ms: record.created_at_unix_ms,
        };
        let tenant_id = record.tenant_id;
        let name = record.name.clone();
        let entry = FunctionPoolEntry {
            generation: self.next_pool_gen.fetch_add(1, Ordering::Relaxed),
            slot_seed,
            current: record,
            highest_revision: 1,
            revisions: BTreeMap::from([(1, StoredRevision::new(initial_rev))]),
        };

        for _ in 0..MAX_FUNCTION_CAS_RETRIES {
            match self.cas_entry(tenant_id, &name, None, Some(&entry)) {
                Ok(_) => {
                    self.remove_all_last_samples(tenant_id, &name);
                    return Ok(entry);
                }
                Err(CasEntryError::CasMismatch { current: Some(_) }) => {
                    return Err(FunctionPoolError::AlreadyExists { tenant_id, name });
                }
                Err(CasEntryError::CasMismatch { current: None }) => continue,
                Err(CasEntryError::Unavailable(msg)) => {
                    return Err(FunctionPoolError::Unavailable(msg));
                }
                Err(CasEntryError::Encode(msg)) => {
                    return Err(FunctionPoolError::Internal(msg));
                }
            }
        }
        Err(FunctionPoolError::Conflict(
            "exhausted compare-and-set retries creating function pool".to_owned(),
        ))
    }

    /// Look up one function pool owned by `tenant_id`.
    pub fn get(&self, tenant_id: ProjectId, name: &str) -> Option<FunctionPoolRecord> {
        match self.get_entry_cached(tenant_id, name).0 {
            CachedEntryLookup::Found(e) => Some(e.current),
            CachedEntryLookup::Missing | CachedEntryLookup::Undecodable => None,
        }
    }

    pub(super) fn get_entry_cached(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> (CachedEntryLookup, Option<u64>) {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let age = guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64);
        let key = (tenant_id, name.to_owned());
        let lookup = if let Some(entry) = guard.entries.get(&key) {
            CachedEntryLookup::Found(Box::new(entry.clone()))
        } else if guard.undecodable.contains_key(&key) {
            CachedEntryLookup::Undecodable
        } else {
            CachedEntryLookup::Missing
        };
        (lookup, age)
    }

    /// Return all retained revisions for `(tenant_id, name)` sorted ascending by revision number.
    pub fn revisions(&self, tenant_id: ProjectId, name: &str) -> Option<Vec<FunctionRevision>> {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        guard
            .entries
            .get(&(tenant_id, name.to_owned()))
            .map(|e| e.revisions.values().map(|r| r.meta.clone()).collect())
    }

    /// List all function pools owned by `tenant_id`, sorted deterministically by name.
    pub fn list_for_tenant(&self, tenant_id: ProjectId) -> Vec<FunctionPoolRecord> {
        self.list_entries_for_tenant_cached(tenant_id)
            .0
            .into_iter()
            .map(|e| e.current)
            .collect()
    }

    pub(super) fn list_entries_for_tenant_cached(
        &self,
        tenant_id: ProjectId,
    ) -> (Vec<FunctionPoolEntry>, Option<u64>) {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let age = guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64);
        let entries = guard
            .entries
            .iter()
            .filter(|((tid, _), _)| *tid == tenant_id)
            .map(|(_, entry)| entry.clone())
            .collect();
        (entries, age)
    }

    /// List all function pools across every tenant, sorted deterministically by
    /// `(tenant_id, name)`.
    pub fn list_all(&self) -> Vec<FunctionPoolRecord> {
        self.list_all_entries_cached()
            .0
            .into_iter()
            .map(|e| e.current)
            .collect()
    }

    pub(super) fn list_all_entries_cached(&self) -> (Vec<FunctionPoolEntry>, Option<u64>) {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let age = guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64);
        let entries = guard.entries.values().cloned().collect();
        (entries, age)
    }

    /// Provision (or look up) the durable queue for `(tenant_id, name, revision)` on the
    /// backing store, returning `Ok(None)` when running against the in-memory backing.
    pub(super) fn provision_revision_queue(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Result<Option<u64>, FunctionPoolError> {
        match self.backing.provision_queue(tenant_id, name, revision) {
            Ok(Some(qid)) if qid != 0 => Ok(Some(qid)),
            Ok(_) => Ok(None),
            Err(FunctionBackingError::Unavailable(msg)) => Err(FunctionPoolError::Unavailable(msg)),
            Err(FunctionBackingError::CasMismatch { .. }) => Err(FunctionPoolError::Internal(
                "unexpected compare-and-set error provisioning function queue".to_owned(),
            )),
        }
    }

    /// Atomically apply `patch` to `(tenant_id, name)`, re-validate all invariants, and bump
    /// `updated_at_unix_ms`. Leaves the existing record untouched if validation fails.
    pub fn update(
        &self,
        tenant_id: ProjectId,
        name: &str,
        patch: FunctionPoolUpdate,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        self.update_entry(tenant_id, name, patch).map(|e| e.current)
    }

    pub(super) fn update_entry(
        &self,
        tenant_id: ProjectId,
        name: &str,
        patch: FunctionPoolUpdate,
    ) -> Result<FunctionPoolEntry, FunctionPoolError> {
        self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries updating function pool",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::Abort(FunctionPoolError::NotFound),
                Some(entry) => {
                    let preview = apply_update_to_entry(entry, &patch, None);
                    let candidate = match preview {
                        Ok(mut cand) => {
                            if cand.current.revision != entry.current.revision {
                                match self.backing.provision_queue(
                                    tenant_id,
                                    name,
                                    cand.current.revision,
                                ) {
                                    Ok(Some(qid)) if qid != 0 => {
                                        cand.current.queue_object_id = qid;
                                        if let Some(rev) =
                                            cand.revisions.get_mut(&cand.current.revision)
                                        {
                                            rev.meta.queue_object_id = qid;
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(FunctionBackingError::Unavailable(msg)) => {
                                        return CasModifyAction::Abort(
                                            FunctionPoolError::Unavailable(msg),
                                        );
                                    }
                                    Err(FunctionBackingError::CasMismatch { .. }) => {
                                        return CasModifyAction::Abort(
                                            FunctionPoolError::Internal(
                                                "unexpected compare-and-set error provisioning function queue"
                                                    .to_owned(),
                                            ),
                                        );
                                    }
                                }
                            }
                            cand
                        }
                        Err(err) => return CasModifyAction::Abort(err),
                    };
                    CasModifyAction::Write {
                        next: Some(Box::new(candidate.clone())),
                        value: candidate,
                    }
                }
            },
        )
    }

    /// Roll `(tenant_id, name)` back to a remembered revision without creating a new revision.
    ///
    /// Replaces `revision`, `image`, `spec_digest`, and `queue_object_id` while leaving scaling
    /// settings intact and remembering the outgoing revision. Rolling back to the current
    /// revision is a no-op success.
    pub fn rollback(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        self.rollback_entry(tenant_id, name, revision)
            .map(|e| e.current)
    }

    pub(super) fn rollback_entry(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Result<FunctionPoolEntry, FunctionPoolError> {
        if revision == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`revision` must be >= 1".to_owned(),
            ));
        }
        self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries rolling back function pool",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::Abort(FunctionPoolError::NotFound),
                Some(entry) if entry.current.revision == revision => {
                    CasModifyAction::NoWrite(entry.clone())
                }
                Some(entry) => match apply_rollback_to_entry(entry, revision) {
                    Ok(candidate) => CasModifyAction::Write {
                        next: Some(Box::new(candidate.clone())),
                        value: candidate,
                    },
                    Err(err) => CasModifyAction::Abort(err),
                },
            },
        )
    }

    /// Forget a remembered non-current revision of `(tenant_id, name)`.
    pub fn retire_revision(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Result<(), FunctionPoolError> {
        if revision == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`revision` must be >= 1".to_owned(),
            ));
        }
        self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries retiring function revision",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::Abort(FunctionPoolError::NotFound),
                Some(entry) => match apply_retire_to_entry(entry, revision) {
                    Ok(candidate) => CasModifyAction::Write {
                        next: Some(Box::new(candidate)),
                        value: (),
                    },
                    Err(err) => CasModifyAction::Abort(err),
                },
            },
        )?;
        self.remove_last_sample(tenant_id, name, revision);
        Ok(())
    }

    /// Delete `(tenant_id, name)` and all its retained revisions. Returns `true` if removed.
    pub fn delete(&self, tenant_id: ProjectId, name: &str) -> bool {
        self.delete_entry(tenant_id, name).unwrap_or(false)
    }

    pub(super) fn delete_entry(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<bool, FunctionPoolError> {
        let removed = self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries deleting function pool",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::NoWrite(false),
                Some(_) => CasModifyAction::Write {
                    next: None,
                    value: true,
                },
            },
        )?;
        if removed {
            self.remove_all_last_samples(tenant_id, name);
        }
        Ok(removed)
    }

    pub(super) fn lock_function(&self, tenant_id: ProjectId, name: &str) -> Arc<Mutex<()>> {
        let mut map = self.op_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, w| w.strong_count() > 0);
        let key = (tenant_id, name.to_owned());
        if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let arc = Arc::new(Mutex::new(()));
        map.insert(key, Arc::downgrade(&arc));
        arc
    }

    #[cfg(test)]
    pub(super) fn replica_request_id(
        &self,
        pool_gen: u64,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
        slot: u64,
    ) -> RequestId {
        compute_replica_request_id(self.slot_seed, pool_gen, tenant_id, name, revision, slot)
    }

    pub(super) fn prune_exited_replicas_best_effort(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
        exited: &[JobId],
    ) {
        if exited.is_empty() {
            return;
        }
        let _ = self.cas_modify(
            tenant_id,
            name,
            4,
            "prune exited replicas",
            |e| e,
            |existing| {
                let Some(entry) = existing else {
                    return CasModifyAction::NoWrite(());
                };
                let mut candidate = entry.clone();
                let Some(rev) = candidate.revisions.get_mut(&revision) else {
                    return CasModifyAction::NoWrite(());
                };
                let before = rev.replicas.len();
                rev.replicas.retain(|r| !exited.contains(&r.job_id));
                if rev.replicas.len() == before {
                    CasModifyAction::NoWrite(())
                } else {
                    CasModifyAction::Write {
                        next: Some(Box::new(candidate)),
                        value: (),
                    }
                }
            },
        );
    }

    // ========================================================================
    // ServerTemplate & Multi-Variant Pool Operations (stored in FunctionPoolRecord.variants[])
    // ========================================================================

    fn check_service_id_conflict(
        &self,
        tenant_id: ProjectId,
        template_name: &str,
        service_id: &str,
    ) -> Result<(), VariantPoolError> {
        for other in self.list_for_tenant(tenant_id) {
            if other.name != template_name
                && other.is_server_template()
                && other.effective_service_id() == service_id
            {
                return Err(VariantPoolError::ServiceIdConflict {
                    service_id: service_id.to_owned(),
                    existing_template: other.name,
                });
            }
        }
        Ok(())
    }

    fn build_record_from_template(spec: &ServerTemplateSpec) -> FunctionPoolRecord {
        let mut rec = FunctionPoolRecord::new(spec.tenant_id, spec.name.clone(), 1);
        rec.image = spec.base_image.clone();
        rec.base_snapshot_id = spec.base_snapshot_id.clone();
        rec.init_snapshot = spec.init_snapshot;
        rec.service_id = Some(spec.effective_service_id().to_owned());
        rec.default_variant = spec.default_variant.clone();
        rec.variant_rules = spec.variant_rules.clone();
        rec.created_at_unix_ms = spec.created_at_unix_ms;
        rec.updated_at_unix_ms = spec.updated_at_unix_ms;
        rec
    }

    /// Create a new `ServerTemplate` backed by a [`FunctionPoolRecord`] in this store, failing
    /// with [`VariantPoolError::AlreadyExists`] if `(spec.tenant_id, spec.name)` already exists.
    pub fn create_template(
        &self,
        mut spec: ServerTemplateSpec,
    ) -> Result<ServerTemplateSpec, VariantPoolError> {
        spec.normalize_and_validate()?;
        let new_service_id = spec.effective_service_id().to_owned();
        self.check_service_id_conflict(spec.tenant_id, &spec.name, &new_service_id)?;

        let record = Self::build_record_from_template(&spec);
        let entry = self.create_entry(record).map_err(|err| match err {
            FunctionPoolError::AlreadyExists { name, .. } => VariantPoolError::AlreadyExists(name),
            FunctionPoolError::InvalidInput(msg) => VariantPoolError::InvalidInput(msg),
            other => VariantPoolError::InvalidInput(other.to_string()),
        })?;
        Ok(ServerTemplateSpec::from_record(&entry.current))
    }

    /// Create or update a `ServerTemplate` backed by a [`FunctionPoolRecord`] in this store.
    ///
    /// Returns `(saved_spec, created)` where `created` is `true` on initial creation.
    /// Existing attached variant pools (`FunctionPoolRecord.variants`) are preserved across updates.
    pub fn upsert_template(
        &self,
        mut spec: ServerTemplateSpec,
    ) -> Result<(ServerTemplateSpec, bool), VariantPoolError> {
        spec.normalize_and_validate()?;
        let tenant_id = spec.tenant_id;
        let name = spec.name.clone();
        let new_service_id = spec.effective_service_id().to_owned();
        self.check_service_id_conflict(tenant_id, &name, &new_service_id)?;

        for _ in 0..2 {
            let updated = self.cas_modify(
                tenant_id,
                &name,
                MAX_FUNCTION_CAS_RETRIES,
                "exhausted compare-and-set retries updating server template",
                |err| VariantPoolError::InvalidInput(err.to_string()),
                |existing| {
                    let Some(entry) = existing else {
                        return CasModifyAction::NoWrite(None);
                    };
                    let mut candidate = entry.clone();
                    let now = now_unix_ms();
                    candidate.current.image = spec.base_image.clone();
                    candidate.current.base_snapshot_id = spec.base_snapshot_id.clone();
                    candidate.current.init_snapshot = spec.init_snapshot;
                    candidate.current.service_id = Some(new_service_id.clone());
                    candidate.current.default_variant = spec.default_variant.clone();
                    candidate.current.variant_rules = spec.variant_rules.clone();
                    candidate.current.updated_at_unix_ms =
                        now.max(candidate.current.updated_at_unix_ms);
                    if let Some(cur_rev) = candidate.revisions.get_mut(&candidate.current.revision)
                    {
                        cur_rev.meta.image = candidate.current.image.clone();
                    }
                    if let Err(err) = candidate.current.validate() {
                        return CasModifyAction::Abort(VariantPoolError::InvalidInput(
                            err.to_string(),
                        ));
                    }
                    let projected = ServerTemplateSpec::from_record(&candidate.current);
                    CasModifyAction::Write {
                        next: Some(Box::new(candidate)),
                        value: Some(projected),
                    }
                },
            )?;
            if let Some(saved) = updated {
                return Ok((saved, false));
            }
            let record = Self::build_record_from_template(&spec);
            match self.create_entry(record) {
                Ok(entry) => return Ok((ServerTemplateSpec::from_record(&entry.current), true)),
                Err(FunctionPoolError::AlreadyExists { .. }) => continue,
                Err(FunctionPoolError::InvalidInput(msg)) => {
                    return Err(VariantPoolError::InvalidInput(msg));
                }
                Err(other) => return Err(VariantPoolError::InvalidInput(other.to_string())),
            }
        }
        Err(VariantPoolError::InvalidInput(
            "concurrent conflict upserting server template".to_owned(),
        ))
    }

    /// Look up one `ServerTemplate` and its attached variant pools (`FunctionPoolRecord.variants`)
    /// for `tenant_id`.
    pub fn get_template(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Option<(ServerTemplateSpec, Vec<VariantPoolSpec>)> {
        let rec = self.get(tenant_id, name)?;
        let spec = ServerTemplateSpec::from_record(&rec);
        Some((spec, rec.variants))
    }

    /// List all `ServerTemplate`s owned by `tenant_id`, sorted deterministically by name.
    pub fn list_templates(
        &self,
        tenant_id: ProjectId,
    ) -> Vec<(ServerTemplateSpec, Vec<VariantPoolSpec>)> {
        self.list_for_tenant(tenant_id)
            .into_iter()
            .filter(FunctionPoolRecord::is_server_template)
            .map(|rec| {
                let spec = ServerTemplateSpec::from_record(&rec);
                (spec, rec.variants)
            })
            .collect()
    }

    /// Delete `(tenant_id, name)` and all of its attached variant pools.
    ///
    /// Returns `true` if a pool existed and was removed.
    pub fn delete_template(&self, tenant_id: ProjectId, name: &str) -> bool {
        self.delete(tenant_id, name)
    }

    /// Create or update a named variant pool inside `FunctionPoolRecord.variants` for
    /// `(spec.tenant_id, spec.template_name)`.
    ///
    /// Returns `(saved_pool, created)` where `created` is `true` on initial creation.
    pub fn upsert_variant_pool(
        &self,
        mut spec: VariantPoolSpec,
    ) -> Result<(VariantPoolSpec, bool), VariantPoolError> {
        spec.normalize_and_validate()?;
        let tenant_id = spec.tenant_id;
        let template_name = spec.template_name.clone();
        let variant = spec.variant.clone();

        self.cas_modify(
            tenant_id,
            &template_name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries updating variant pool",
            |err| VariantPoolError::InvalidInput(err.to_string()),
            |existing| {
                let Some(entry) = existing else {
                    return CasModifyAction::Abort(VariantPoolError::TemplateNotFound(
                        template_name.clone(),
                    ));
                };
                let mut candidate = entry.clone();
                let now = now_unix_ms();
                let mut next_spec = spec.clone();
                let created = if let Some(slot) = candidate
                    .current
                    .variants
                    .iter_mut()
                    .find(|vp| vp.variant == variant)
                {
                    next_spec.created_at_unix_ms = slot.created_at_unix_ms;
                    next_spec.updated_at_unix_ms = now.max(slot.updated_at_unix_ms);
                    *slot = next_spec.clone();
                    false
                } else {
                    if candidate.current.variants.len() >= MAX_VARIANT_POOLS_PER_TEMPLATE {
                        return CasModifyAction::Abort(VariantPoolError::LimitExceeded(format!(
                            "server template `{template_name}` already has {MAX_VARIANT_POOLS_PER_TEMPLATE} variant pools"
                        )));
                    }
                    if next_spec.created_at_unix_ms == 0 {
                        next_spec.created_at_unix_ms = now;
                    }
                    if next_spec.updated_at_unix_ms == 0 {
                        next_spec.updated_at_unix_ms = next_spec.created_at_unix_ms;
                    }
                    candidate.current.variants.push(next_spec.clone());
                    candidate
                        .current
                        .variants
                        .sort_by(|a, b| a.variant.cmp(&b.variant));
                    true
                };
                candidate.current.updated_at_unix_ms =
                    now.max(candidate.current.updated_at_unix_ms);
                if let Err(err) = candidate.current.validate() {
                    return CasModifyAction::Abort(VariantPoolError::InvalidInput(err.to_string()));
                }
                CasModifyAction::Write {
                    next: Some(Box::new(candidate)),
                    value: (next_spec, created),
                }
            },
        )
    }

    /// Look up one variant pool on `(tenant_id, template_name)`.
    pub fn get_variant_pool(
        &self,
        tenant_id: ProjectId,
        template_name: &str,
        variant: &str,
    ) -> Option<VariantPoolSpec> {
        self.get(tenant_id, template_name)?
            .variants
            .into_iter()
            .find(|vp| vp.variant == variant)
    }

    /// List all variant pools attached to `(tenant_id, template_name)`, sorted by variant name.
    ///
    /// Returns `None` if the pool/template does not exist for `tenant_id`.
    pub fn list_variant_pools(
        &self,
        tenant_id: ProjectId,
        template_name: &str,
    ) -> Option<Vec<VariantPoolSpec>> {
        self.get(tenant_id, template_name).map(|rec| rec.variants)
    }

    /// Remove a variant pool from `(tenant_id, template_name)`.
    pub fn delete_variant_pool(
        &self,
        tenant_id: ProjectId,
        template_name: &str,
        variant: &str,
    ) -> Result<(), VariantPoolError> {
        self.cas_modify(
            tenant_id,
            template_name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries deleting variant pool",
            |err| VariantPoolError::InvalidInput(err.to_string()),
            |existing| {
                let Some(entry) = existing else {
                    return CasModifyAction::Abort(VariantPoolError::TemplateNotFound(
                        template_name.to_owned(),
                    ));
                };
                let mut candidate = entry.clone();
                let before = candidate.current.variants.len();
                candidate
                    .current
                    .variants
                    .retain(|vp| vp.variant != variant);
                if candidate.current.variants.len() == before {
                    return CasModifyAction::Abort(VariantPoolError::VariantNotFound {
                        template_name: template_name.to_owned(),
                        variant: variant.to_owned(),
                    });
                }
                candidate.current.updated_at_unix_ms =
                    now_unix_ms().max(candidate.current.updated_at_unix_ms);
                CasModifyAction::Write {
                    next: Some(Box::new(candidate)),
                    value: (),
                }
            },
        )
    }

    /// Resolve multi-variant routing configuration bound to `(tenant_id, service_id)` from
    /// `FunctionPoolRecord.variants[]` for `GET /internal/v1/ingress/lookup`.
    ///
    /// Returns `None` when no pool binds `service_id` for `tenant_id`, or when the bound pool
    /// has no variant pools, no rules, and no `default_variant` configured.
    pub fn lookup_variant_routing_for_service(
        &self,
        tenant_id: ProjectId,
        service_id: &str,
    ) -> Option<ResolvedVariantRouting> {
        let trimmed = service_id.trim();
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entries.values().find(|e| {
            e.current.tenant_id == tenant_id
                && e.current.is_server_template()
                && e.current.effective_service_id() == trimmed
        })?;
        let rec = &entry.current;
        if rec.variants.is_empty() && rec.variant_rules.is_empty() && rec.default_variant.is_none()
        {
            return None;
        }
        Some(ResolvedVariantRouting {
            template_name: rec.name.clone(),
            default_variant: rec.default_variant.clone(),
            variant_rules: rec.variant_rules.clone(),
            variants: rec.variants.clone(),
        })
    }

    /// Look up a per-variant `init_snapshot_id` for a backing function pool whose `service_id`
    /// matches a [`VariantPoolSpec`] attached to any template owned by `tenant_id`.
    pub(crate) fn lookup_variant_init_snapshot_id(
        &self,
        tenant_id: ProjectId,
        service_id: &str,
    ) -> Option<String> {
        let trimmed = service_id.trim();
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        for entry in guard.entries.values() {
            if entry.current.tenant_id != tenant_id {
                continue;
            }
            if let Some(vp) = entry
                .current
                .variants
                .iter()
                .find(|vp| vp.service_id == trimmed && vp.init_snapshot_id.is_some())
            {
                return vp.init_snapshot_id.clone();
            }
        }
        None
    }
}
