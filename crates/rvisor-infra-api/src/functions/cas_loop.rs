use rvisor_infra_log::JobState;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, Digest, HashAlgorithm,
    JobCreateRequest, JobId, JobKind, JobTier, ProjectId, RECORD_VERSION, RequestId,
    TerminateStatus,
};

use crate::function_store::{MAX_ENCODED_REPLICAS_PER_REVISION, MAX_FUNCTION_CAS_RETRIES};
use crate::http::HttpResponse;
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_TERMINATE_GRACE_MS, OPERATOR_TENANT_ID,
    RoutedCreateError, TerminateOpError, backend_unavailable_response, compose_error_response,
    execute_terminate, get_non_null, now_unix_ms, parse_digest, submit_routed_create,
    terminate_error_response,
};
use crate::spec::{ComposedSpec, InlineSpec, parse_argv, parse_env};
use crate::tenancy::{AuthIdentity, encode_hex};

use super::handlers::map_store_error;
use super::json_codec::{
    bad_request, internal_error_response, not_found, store_conflict_response,
    store_unavailable_response,
};
use super::model::{
    FunctionPoolEntry, FunctionPoolRecord, FunctionRevision, MAX_REPLICA_SLOT_SKIPS,
    StoredRevision, TrackedReplica,
};
use super::store::{CasEntryError, LoadedEntry, compute_replica_request_id};

pub(super) enum PendingSlotOutcome {
    Created { job_id: JobId, is_ready: bool },
    SkipSlot,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_one_replica_slot(
    state: &ApiState,
    pool: &FunctionPoolRecord,
    slot_seed: RequestId,
    pool_gen: u64,
    revision: u64,
    slot: u64,
    spec_digest: Digest,
    manifest_digest: Digest,
) -> Result<PendingSlotOutcome, HttpResponse> {
    let auth = if pool.tenant_id == OPERATOR_TENANT_ID {
        AuthIdentity::Admin
    } else {
        AuthIdentity::Tenant(pool.tenant_id)
    };
    let now_ms = now_unix_ms();
    let request_id = compute_replica_request_id(
        slot_seed,
        pool_gen,
        pool.tenant_id,
        &pool.name,
        revision,
        slot,
    );
    let job_req =
        build_function_replica_create(pool, spec_digest, manifest_digest, request_id, now_ms);
    let res = match submit_routed_create(
        state,
        auth,
        job_req,
        now_ms,
        true,
        None,
        spec_digest,
        |_, _, _, _, _| Ok(()),
    ) {
        Ok(res) => res,
        Err(RoutedCreateError::RequestExpired(_)) => return Ok(PendingSlotOutcome::SkipSlot),
        Err(RoutedCreateError::ResumeMissingManifest(resp) | RoutedCreateError::Response(resp)) => {
            return Err(resp);
        }
    };
    if res
        .verified_dedup_status
        .as_ref()
        .is_some_and(|st| !st.found || st.state == JobState::Exited)
    {
        return Ok(PendingSlotOutcome::SkipSlot);
    }
    let is_ready = res
        .verified_dedup_status
        .is_some_and(|st| st.ready || st.state == JobState::Running);
    Ok(PendingSlotOutcome::Created {
        job_id: res.outcome.job_id,
        is_ready,
    })
}

/// Terminate one replica job idempotently. Returns `Ok(true)` if the job is already exited
/// (or absent from the log) and can be pruned, `Ok(false)` if termination was delivered and
/// the job is still draining, or `Err(HttpResponse)` on a transient/placement failure.
pub(super) fn terminate_one_replica(
    state: &ApiState,
    job_id: JobId,
    auth: AuthIdentity,
) -> Result<bool, HttpResponse> {
    let status = state
        .backend
        .query_job(job_id)
        .map_err(|err| backend_unavailable_response(&err, true))?;
    if !status.found || status.state == JobState::Exited {
        return Ok(true);
    }
    match execute_terminate(job_id, DEFAULT_TERMINATE_GRACE_MS, auth, state, None) {
        Ok(success) => {
            let exited_now = matches!(success.status, TerminateStatus::AlreadyExited)
                || state
                    .backend
                    .query_job(job_id)
                    .is_ok_and(|q| !q.found || q.state == JobState::Exited);
            Ok(exited_now)
        }
        Err(TerminateOpError::NotFound) => Ok(true),
        Err(err) => Err(terminate_error_response(err, job_id, true)),
    }
}

pub(super) type LiveReplica = (TrackedReplica, Option<bool>);

pub(super) fn query_live_replicas(
    state: &ApiState,
    replicas: &[TrackedReplica],
) -> Result<(Vec<LiveReplica>, Vec<JobId>), HttpResponse> {
    let mut live = Vec::with_capacity(replicas.len());
    let mut exited = Vec::new();
    for &rep in replicas {
        let status = state
            .backend
            .query_job(rep.job_id)
            .map_err(|err| backend_unavailable_response(&err, true))?;
        if !status.found || status.state == JobState::Exited {
            exited.push(rep.job_id);
            continue;
        }
        let is_ready = status.ready || status.state == JobState::Running;
        live.push((rep, Some(is_ready)));
    }
    Ok((live, exited))
}

pub(super) fn terminate_stopping_replicas_in_rev(
    state: &ApiState,
    rev_mut: &mut StoredRevision,
    auth: AuthIdentity,
) -> Option<HttpResponse> {
    let mut idx = rev_mut.replicas.len();
    while idx > 0 {
        idx -= 1;
        let rep = rev_mut.replicas[idx];
        if !rep.stopping || rep.terminate_delivered {
            continue;
        }
        match terminate_one_replica(state, rep.job_id, auth) {
            Ok(true) => {
                rev_mut.replicas.remove(idx);
            }
            Ok(false) => {
                rev_mut.replicas[idx].terminate_delivered = true;
            }
            Err(resp) => return Some(resp),
        }
    }
    None
}

pub(super) enum StepCas {
    Ok(Option<Vec<u8>>),
    Mismatch(Option<Box<LoadedEntry>>),
}

pub(super) fn try_cas_step(
    state: &ApiState,
    tenant_id: ProjectId,
    name: &str,
    expected_raw: &[u8],
    new_value: Option<&FunctionPoolEntry>,
) -> Result<StepCas, HttpResponse> {
    match state
        .functions
        .cas_entry(tenant_id, name, Some(expected_raw), new_value)
    {
        Ok(new_raw) => Ok(StepCas::Ok(new_raw)),
        Err(CasEntryError::CasMismatch { current }) => Ok(StepCas::Mismatch(current)),
        Err(CasEntryError::Unavailable(msg)) => Err(store_unavailable_response(&msg)),
        Err(CasEntryError::Encode(msg)) => Err(internal_error_response(&msg)),
    }
}

pub(super) enum HandlerStep {
    Done(HttpResponse),
    RetryCas,
    Continue,
}

pub(super) fn run_handler_cas_loop<F>(
    state: &ApiState,
    tenant_id: ProjectId,
    name: &str,
    conflict_msg: &str,
    mut step: F,
) -> HttpResponse
where
    F: FnMut(LoadedEntry) -> Result<HandlerStep, HttpResponse>,
{
    let mut cas_conflicts = 0usize;
    loop {
        let loaded = match resolve_intents(state, tenant_id, name) {
            Ok(Some(l)) => l,
            Ok(None) => return not_found("function pool not found"),
            Err(resp) => return resp,
        };
        match step(loaded) {
            Ok(HandlerStep::Done(resp)) => return resp,
            Ok(HandlerStep::Continue) => {}
            Ok(HandlerStep::RetryCas) => {
                cas_conflicts += 1;
                if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                    return store_conflict_response(conflict_msg);
                }
            }
            Err(resp) => return resp,
        }
    }
}

pub(super) fn is_created_job_wanted(
    orig_entry: &FunctionPoolEntry,
    fresh: Option<&FunctionPoolEntry>,
    rev: u64,
    slot: u64,
    job_id: JobId,
) -> bool {
    fresh.is_some_and(|fresh| {
        fresh.slot_seed == orig_entry.slot_seed
            && fresh.generation == orig_entry.generation
            && fresh.revisions.get(&rev).is_some_and(|fresh_rev| {
                fresh_rev.replicas.iter().any(|r| r.job_id == job_id)
                    || fresh_rev.pending_slots.contains(&slot)
            })
    })
}

/// Stop jobs created for pending slots by a process whose compare-and-set lost, whenever the
/// re-read entry neither tracks the job nor still lists its slot as pending (or the pool/revision
/// was replaced or removed). Used only to stop orphans, never to attach; slot numbers are never
/// reused, so an unwanted job cannot become wanted later.
///
/// When `terminate_one_replica` returns `Err`, records the job on its revision as
/// `TrackedReplica { job_id, stopping: true, terminate_delivered: false }` by compare-and-set
/// against `fresh` (retrying on CAS mismatch up to `MAX_FUNCTION_CAS_RETRIES`) so `resolve_intents`
/// and the background poll finish the stop. When there is nowhere to record it (entry gone,
/// different Function, retired revision, or replica list at `MAX_ENCODED_REPLICAS_PER_REVISION`),
/// retries the terminate once more and returns.
pub(super) fn cleanup_unwanted_created_jobs(
    state: &ApiState,
    orig_entry: &FunctionPoolEntry,
    mut fresh: Option<LoadedEntry>,
    created_jobs: &[(u64, u64, JobId)],
) -> Result<Option<LoadedEntry>, HttpResponse> {
    if created_jobs.is_empty() {
        return Ok(fresh);
    }
    let tenant_id = orig_entry.current.tenant_id;
    let name = &orig_entry.current.name;
    let mut first_recorded_err: Option<HttpResponse> = None;

    for &(rev, slot, job_id) in created_jobs {
        let mut cas_conflicts = 0usize;
        loop {
            if is_created_job_wanted(
                orig_entry,
                fresh.as_ref().map(|l| &l.entry),
                rev,
                slot,
                job_id,
            ) {
                break;
            }
            let term_err = match terminate_one_replica(state, job_id, AuthIdentity::Admin) {
                Ok(_) => break,
                Err(resp) => resp,
            };

            let record_candidate = fresh.as_ref().and_then(|loaded| {
                let entry = &loaded.entry;
                if entry.slot_seed != orig_entry.slot_seed
                    || entry.generation != orig_entry.generation
                {
                    return None;
                }
                let stored_rev = entry.revisions.get(&rev)?;
                if stored_rev.replicas.iter().any(|r| r.job_id == job_id)
                    || stored_rev.pending_slots.contains(&slot)
                    || stored_rev.replicas.len() >= MAX_ENCODED_REPLICAS_PER_REVISION
                {
                    return None;
                }
                let mut next = entry.clone();
                next.revisions.get_mut(&rev)?.replicas.push(TrackedReplica {
                    job_id,
                    stopping: true,
                    terminate_delivered: false,
                });
                Some((loaded.raw.as_slice(), next))
            });

            let Some((expected_raw, candidate)) = record_candidate else {
                // Nowhere to record the stop (entry deleted/recreated, revision retired, or
                // replica list full): try the terminate once more and return.
                let _ = terminate_one_replica(state, job_id, AuthIdentity::Admin);
                break;
            };

            match state
                .functions
                .cas_entry(tenant_id, name, Some(expected_raw), Some(&candidate))
            {
                Ok(Some(new_raw)) => {
                    fresh = Some(LoadedEntry {
                        entry: candidate,
                        raw: new_raw,
                    });
                    if first_recorded_err.is_none() {
                        first_recorded_err = Some(term_err);
                    }
                    break;
                }
                Ok(None) => unreachable!(),
                Err(CasEntryError::CasMismatch { current }) => {
                    fresh = current.map(|b| *b);
                    cas_conflicts += 1;
                    if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                        break;
                    }
                }
                Err(CasEntryError::Unavailable(_) | CasEntryError::Encode(_)) => {
                    let _ = terminate_one_replica(state, job_id, AuthIdentity::Admin);
                    break;
                }
            }
        }
    }

    match first_recorded_err {
        Some(err_resp) => Err(err_resp),
        None => Ok(fresh),
    }
}

/// Resolve any durable start (`pending_slots`) or undelivered stop
/// (`stopping && !terminate_delivered`) intents recorded in the entry for `(tenant_id, name)`.
///
/// Resolving a pending slot never stops anything: an existing or newly created job is attached
/// as a non-stopping tracked replica, `SkipSlot` drops the slot, and an error leaves that slot
/// and the rest pending. Only replicas already marked `stopping && !terminate_delivered` in the
/// stored entry are terminated. Safe to run concurrently from multiple API processes: every
/// effect is idempotent, one compare-and-set wins, and any loser stops jobs it created that the
/// re-read entry neither tracks nor keeps pending.
pub(super) fn resolve_intents(
    state: &ApiState,
    tenant_id: ProjectId,
    name: &str,
) -> Result<Option<LoadedEntry>, HttpResponse> {
    let mut current = state
        .functions
        .load_entry_fresh(tenant_id, name)
        .map_err(map_store_error)?;
    let mut cas_conflicts = 0usize;

    loop {
        let Some(loaded) = current else {
            return Ok(None);
        };
        if !loaded.entry.has_unresolved_intents() {
            return Ok(Some(loaded));
        }

        let entry = &loaded.entry;
        let mut candidate = entry.clone();
        let mut created_jobs: Vec<(u64, u64, JobId)> = Vec::new();
        let mut step_err: Option<HttpResponse> = None;

        // 1. Resolve pending_slots across all retained revisions (attach only, never stop).
        for (&rev_num, stored_rev) in &entry.revisions {
            if stored_rev.pending_slots.is_empty() {
                continue;
            }
            let (spec_digest, manifest_digest) =
                match resolve_revision_spawn_digests(state, &entry.current, &stored_rev.meta) {
                    Ok(digests) => digests,
                    Err(resp) => {
                        step_err = Some(resp);
                        break;
                    }
                };
            let (live, _exited) = match query_live_replicas(state, &stored_rev.replicas) {
                Ok(res) => res,
                Err(resp) => {
                    step_err = Some(resp);
                    break;
                }
            };
            let mut next_replicas: Vec<TrackedReplica> = live.iter().map(|(r, _)| *r).collect();
            let mut remaining_pending = Vec::new();

            for (idx, &slot) in stored_rev.pending_slots.iter().enumerate() {
                match spawn_one_replica_slot(
                    state,
                    &entry.current,
                    entry.slot_seed,
                    entry.generation,
                    rev_num,
                    slot,
                    spec_digest,
                    manifest_digest,
                ) {
                    Ok(PendingSlotOutcome::SkipSlot) => {}
                    Ok(PendingSlotOutcome::Created { job_id, .. }) => {
                        created_jobs.push((rev_num, slot, job_id));
                        if !next_replicas.iter().any(|r| r.job_id == job_id) {
                            next_replicas.push(TrackedReplica {
                                job_id,
                                stopping: false,
                                terminate_delivered: false,
                            });
                        }
                    }
                    Err(resp) => {
                        remaining_pending.extend_from_slice(&stored_rev.pending_slots[idx..]);
                        step_err = Some(resp);
                        break;
                    }
                }
            }

            if let Some(rev_mut) = candidate.revisions.get_mut(&rev_num) {
                rev_mut.replicas = next_replicas;
                rev_mut.pending_slots = remaining_pending;
            }
            if step_err.is_some() {
                break;
            }
        }

        // 2. Terminate only replicas the stored entry already marks `stopping && !terminate_delivered`.
        if step_err.is_none() {
            for rev_mut in candidate.revisions.values_mut() {
                if let Some(err_resp) =
                    terminate_stopping_replicas_in_rev(state, rev_mut, AuthIdentity::Admin)
                {
                    step_err = Some(err_resp);
                    break;
                }
            }
        }

        if let Some(err_resp) = step_err {
            if candidate != *entry
                && let Err(CasEntryError::CasMismatch { current: fresh }) = state
                    .functions
                    .cas_entry(tenant_id, name, Some(&loaded.raw), Some(&candidate))
            {
                let _ =
                    cleanup_unwanted_created_jobs(state, entry, fresh.map(|b| *b), &created_jobs);
            }
            return Err(err_resp);
        }

        // 3. Commit the resolved state with one compare-and-set.
        match state
            .functions
            .cas_entry(tenant_id, name, Some(&loaded.raw), Some(&candidate))
        {
            Ok(Some(new_raw)) => {
                return Ok(Some(LoadedEntry {
                    entry: candidate,
                    raw: new_raw,
                }));
            }
            Ok(None) => unreachable!(),
            Err(CasEntryError::CasMismatch { current: next }) => {
                let next =
                    cleanup_unwanted_created_jobs(state, entry, next.map(|b| *b), &created_jobs)?;
                cas_conflicts += 1;
                if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                    return Err(store_conflict_response(
                        "exhausted compare-and-set retries resolving function intents",
                    ));
                }
                current = next;
            }
            Err(CasEntryError::Unavailable(msg)) => {
                return Err(store_unavailable_response(&msg));
            }
            Err(CasEntryError::Encode(msg)) => {
                return Err(internal_error_response(&msg));
            }
        }
    }
}

pub(super) struct SpawnBatchResult {
    pub(super) drop_from_pending: Vec<u64>,
    pub(super) created: Vec<(u64, JobId, bool)>,
    pub(super) skipped: u32,
    pub(super) error: Option<HttpResponse>,
}

pub(super) fn spawn_slots_step_b(
    state: &ApiState,
    entry: &FunctionPoolEntry,
    revision: u64,
    slots: &[u64],
    spec_digest: Digest,
    manifest_digest: Digest,
    prior_skipped: u32,
) -> SpawnBatchResult {
    let mut drop_from_pending = Vec::with_capacity(slots.len());
    let mut created = Vec::with_capacity(slots.len());
    let mut skipped = 0u32;
    let mut error = None;

    for (idx, &slot) in slots.iter().enumerate() {
        match spawn_one_replica_slot(
            state,
            &entry.current,
            entry.slot_seed,
            entry.generation,
            revision,
            slot,
            spec_digest,
            manifest_digest,
        ) {
            Ok(PendingSlotOutcome::Created { job_id, is_ready }) => {
                drop_from_pending.push(slot);
                created.push((slot, job_id, is_ready));
            }
            Ok(PendingSlotOutcome::SkipSlot) => {
                drop_from_pending.push(slot);
                skipped = skipped.saturating_add(1);
                if prior_skipped.saturating_add(skipped) > MAX_REPLICA_SLOT_SKIPS {
                    drop_from_pending.extend_from_slice(&slots[idx + 1..]);
                    break;
                }
            }
            Err(resp) => {
                if resp.status < 500 {
                    // Definite pre-append refusal (e.g. 403 quota/rate limit): neither this slot
                    // nor any later slot reached the log, so drop them from pending_slots.
                    drop_from_pending.extend_from_slice(&slots[idx..]);
                } else {
                    // Ambiguous 5xx: keep `slot` in pending_slots so the next process recovers
                    // any committed job; drop only the unattempted tail.
                    drop_from_pending.extend_from_slice(&slots[idx + 1..]);
                }
                error = Some(resp);
                break;
            }
        }
    }

    SpawnBatchResult {
        drop_from_pending,
        created,
        skipped,
        error,
    }
}

pub(super) fn apply_spawn_batch_to_revision(rev: &mut StoredRevision, batch: &SpawnBatchResult) {
    rev.pending_slots
        .retain(|s| !batch.drop_from_pending.contains(s));
    for &(_, job_id, _) in &batch.created {
        if !rev.replicas.iter().any(|r| r.job_id == job_id) {
            rev.replicas.push(TrackedReplica {
                job_id,
                stopping: false,
                terminate_delivered: false,
            });
        }
    }
}

pub(super) struct SpawnCommitOutcome {
    pub(super) entry: FunctionPoolEntry,
    pub(super) created: Vec<(JobId, bool)>,
    pub(super) finished: bool,
}

/// Shared three-step replica start sequence for `scale` and `rollback`:
/// (a) CAS `pending_slots` intent, `desired_replicas`, and `next_replica_slot`,
/// (b) idempotent log creates,
/// (c) CAS cleared `pending_slots` + tracked jobs (and optional final transition).
/// Returns `Ok(None)` when either CAS loses so the caller retries from `resolve_intents`;
/// on a lost Step (c) CAS, any created job that is neither tracked nor still pending in the
/// re-read entry is stopped before returning.
#[allow(clippy::too_many_arguments)]
pub(super) fn reserve_and_spawn_slots<F>(
    state: &ApiState,
    tenant_id: ProjectId,
    name: &str,
    revision: u64,
    loaded: &LoadedEntry,
    live_replicas: Vec<TrackedReplica>,
    new_desired: u32,
    restore_desired_on_error: bool,
    needed: usize,
    spec_digest: Digest,
    manifest_digest: Digest,
    skipped_slots: &mut u32,
    finalize: F,
) -> Result<Option<SpawnCommitOutcome>, HttpResponse>
where
    F: FnOnce(&FunctionPoolEntry, u32) -> Result<Option<FunctionPoolEntry>, HttpResponse>,
{
    let Some(stored_rev) = loaded.entry.revisions.get(&revision) else {
        return Err(not_found("function revision not found"));
    };
    let orig_desired = stored_rev.desired_replicas;
    let start_slot = stored_rev.next_replica_slot;
    let Some(end_slot) = start_slot.checked_add(needed as u64) else {
        return Err(bad_request("replica slot counter overflow"));
    };
    if stored_rev.pending_slots.len().saturating_add(needed) > MAX_ENCODED_REPLICAS_PER_REVISION {
        return Err(bad_request("pending replica slot limit exceeded"));
    }
    let slots: Vec<u64> = (start_slot..end_slot).collect();

    // Step (a): persist start intent and target desired_replicas before calling the log.
    let mut intent_entry = loaded.entry.clone();
    if let Some(rev_mut) = intent_entry.revisions.get_mut(&revision) {
        rev_mut.replicas = live_replicas;
        rev_mut.desired_replicas = new_desired;
        rev_mut.pending_slots.extend_from_slice(&slots);
        rev_mut.next_replica_slot = end_slot;
    }
    let StepCas::Ok(Some(intent_raw)) =
        try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry))?
    else {
        return Ok(None);
    };

    // Step (b): execute idempotent log creates for the reserved slots.
    let batch = spawn_slots_step_b(
        state,
        &intent_entry,
        revision,
        &slots,
        spec_digest,
        manifest_digest,
        *skipped_slots,
    );
    *skipped_slots = skipped_slots.saturating_add(batch.skipped);

    // Step (c): clear resolved slots and record created jobs.
    let mut done_entry = intent_entry.clone();
    if let Some(rev_mut) = done_entry.revisions.get_mut(&revision) {
        apply_spawn_batch_to_revision(rev_mut, &batch);
    }
    if let Some(err_resp) = batch.error {
        if restore_desired_on_error
            && let Some(rev_mut) = done_entry.revisions.get_mut(&revision)
            && rev_mut.pending_slots.is_empty()
        {
            rev_mut.desired_replicas = orig_desired;
        }
        if done_entry != intent_entry
            && let Err(CasEntryError::CasMismatch { current: fresh }) =
                state
                    .functions
                    .cas_entry(tenant_id, name, Some(&intent_raw), Some(&done_entry))
        {
            let created_jobs: Vec<(u64, u64, JobId)> = batch
                .created
                .iter()
                .map(|&(slot, job_id, _)| (revision, slot, job_id))
                .collect();
            let _ = cleanup_unwanted_created_jobs(
                state,
                &intent_entry,
                fresh.map(|b| *b),
                &created_jobs,
            );
        }
        return Err(err_resp);
    }

    let active_after = done_entry.revisions.get(&revision).map_or(0, |r| {
        r.replicas.iter().filter(|x| !x.stopping).count() as u32
    });
    let (mut final_entry, finished) = if *skipped_slots <= MAX_REPLICA_SLOT_SKIPS {
        match finalize(&done_entry, active_after)? {
            Some(e) => (e, true),
            None => (done_entry, false),
        }
    } else {
        (done_entry, false)
    };
    if !finished
        && restore_desired_on_error
        && batch.created.is_empty()
        && let Some(rev_mut) = final_entry.revisions.get_mut(&revision)
        && rev_mut.pending_slots.is_empty()
    {
        rev_mut.desired_replicas = orig_desired;
    }

    if let StepCas::Mismatch(fresh) =
        try_cas_step(state, tenant_id, name, &intent_raw, Some(&final_entry))?
    {
        let created_jobs: Vec<(u64, u64, JobId)> = batch
            .created
            .iter()
            .map(|&(slot, job_id, _)| (revision, slot, job_id))
            .collect();
        cleanup_unwanted_created_jobs(state, &intent_entry, fresh.map(|b| *b), &created_jobs)?;
        return Ok(None);
    }
    if *skipped_slots > MAX_REPLICA_SLOT_SKIPS {
        return Err(HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "replica_spawn_exhausted",
            "exceeded replica creation attempt limit after skipped slots",
        )
        .with_header("Retry-After", "1"));
    }
    Ok(Some(SpawnCommitOutcome {
        entry: final_entry,
        created: batch
            .created
            .into_iter()
            .map(|(_, job_id, is_ready)| (job_id, is_ready))
            .collect(),
        finished,
    }))
}

pub(super) fn resolve_revision_spec_digest(rev: &FunctionRevision) -> Result<Digest, HttpResponse> {
    let Some(raw) = rev.spec_digest.as_deref() else {
        return Err(HttpResponse::error(
            true,
            409,
            "Conflict",
            "missing_spec_digest",
            "function revision has no `spec_digest`; cannot start replicas",
        ));
    };
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    let digest = parse_digest(hex, "spec_digest")
        .map_err(|msg| HttpResponse::error(true, 409, "Conflict", "invalid_spec_digest", &msg))?;
    if digest == [0u8; 32] {
        return Err(HttpResponse::error(
            true,
            409,
            "Conflict",
            "invalid_spec_digest",
            "`spec_digest` must be non-zero",
        ));
    }
    Ok(digest)
}

/// Environment variable automatically injected into function replicas naming their revision queue.
const ENV_FUNCTION_QUEUE: &str = "RVISOR_FUNCTION_QUEUE";

/// `command` and `env` beside `image` say what a replica runs. Composes and validates the cold-boot
/// spec as a sandbox create does it without writing to the blob store yet; the caller writes the
/// returned [`ComposedSpec`] only after all request and store validation passes.
pub(super) fn compose_inline_spec(
    obj: &JsonObject,
    auth: AuthIdentity,
    tenant_id: u64,
    queue_name: &str,
    state: &ApiState,
) -> Result<Option<(ComposedSpec, String)>, HttpResponse> {
    if obj.contains_key("argv") {
        return Err(bad_request("use `command` instead of `argv`"));
    }
    let (command, env) = (get_non_null(obj, "command"), get_non_null(obj, "env"));
    if command.is_none() && env.is_none() {
        return Ok(None);
    }
    if obj.contains_key("spec_digest") {
        return Err(bad_request(
            "`command` and `env` compose the spec; give them or `spec_digest`, not both",
        ));
    }
    let Some(specs) = &state.spec_store else {
        return Err(HttpResponse::error(
            true,
            501,
            "Not Implemented",
            "inline_spec_unavailable",
            "image composition is not configured on this server",
        ));
    };
    let argv = command
        .map(parse_argv)
        .transpose()
        .map_err(|m| bad_request(&m))?;
    let Some(argv) = argv.filter(|argv| !argv.is_empty()) else {
        return Err(bad_request(
            "`command` must name the command a replica runs",
        ));
    };
    let mut parsed_env = env
        .map(parse_env)
        .transpose()
        .map_err(|m| bad_request(&m))?
        .unwrap_or_default();
    let queue_prefix = format!("{ENV_FUNCTION_QUEUE}=");
    parsed_env.retain(|entry| !entry.starts_with(&queue_prefix));
    parsed_env.push(format!("{ENV_FUNCTION_QUEUE}={queue_name}"));
    let inline = InlineSpec {
        image: get_non_null(obj, "image")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        argv,
        env: parsed_env,
        tty: false,
        net_policy: None,
        ..InlineSpec::default()
    };
    let raw_id_allowed = !matches!(auth, AuthIdentity::Tenant(_));
    let spec = specs
        .compose(
            inline,
            raw_id_allowed,
            |id| state.image_builds.tenant_owns_built_image(tenant_id, id),
            |opaque| {
                state
                    .image_builds
                    .resolve_built_image(tenant_id, opaque)
                    .or_else(|| {
                        raw_id_allowed
                            .then(|| state.image_builds.resolve_built_image_any(opaque))
                            .flatten()
                    })
            },
        )
        .map_err(|err| compose_error_response(err, true))?;
    let digest = encode_hex(&spec.id.digest);
    Ok(Some((spec, digest)))
}

/// Resolve the optional `init_snapshot_id` for a function revision (checking the revision's own
/// `init_snapshot_id` first, then any attached variant pool in `FunctionPoolStore` whose
/// `service_id` matches `pool.effective_service_id()`) into a 32-byte manifest digest owned by
/// `pool.tenant_id`.
///
/// - When no `init_snapshot_id` is configured, returns `Ok([0u8; 32])` (cold boot).
/// - When an `init_snapshot_id` is configured, resolves it via `state.snapshots` and verifies
///   tenant ownership via `state.backend.manifest_owned`, failing closed with a clear error if
///   the snapshot cannot be resolved or is not owned by `pool.tenant_id`.
pub(super) fn resolve_revision_init_snapshot_digest(
    state: &ApiState,
    pool: &FunctionPoolRecord,
    rev: &FunctionRevision,
) -> Result<Digest, HttpResponse> {
    let effective_snap_id = rev
        .init_snapshot_id
        .as_deref()
        .map(str::to_owned)
        .or_else(|| {
            state
                .functions
                .lookup_variant_init_snapshot_id(pool.tenant_id, pool.effective_service_id())
        });
    let Some(snap_id) = effective_snap_id else {
        return Ok([0u8; 32]);
    };
    if pool.runtime == rvisor_protocol::JobRuntime::Bare {
        return Err(bad_request(
            "`init_snapshot_id` is not supported on runtime `bare`",
        ));
    }
    let Some(digest) = state.snapshots.resolve(pool.tenant_id, &snap_id) else {
        return Err(HttpResponse::error(
            true,
            404,
            "Not Found",
            "init_snapshot_not_found",
            &format!(
                "init_snapshot_id `{snap_id}` could not be resolved for tenant {}",
                pool.tenant_id
            ),
        ));
    };
    if digest == [0u8; 32] {
        return Err(HttpResponse::error(
            true,
            409,
            "Conflict",
            "invalid_init_snapshot",
            &format!("init_snapshot_id `{snap_id}` resolved to an empty manifest digest"),
        ));
    }
    match state.backend.manifest_owned(pool.tenant_id, digest) {
        Ok(true) => Ok(digest),
        Ok(false) => Err(HttpResponse::error(
            true,
            404,
            "Not Found",
            "init_snapshot_not_found",
            &format!(
                "init_snapshot_id `{snap_id}` manifest is not owned by tenant {}",
                pool.tenant_id
            ),
        )),
        Err(err) => Err(backend_unavailable_response(&err, true)),
    }
}

/// Resolve `(spec_digest, manifest_digest)` for spawning replicas of `rev`.
///
/// When an `init_snapshot_id` resolves to a non-zero `manifest_digest`, `spec_digest` is optional
/// (defaults to `[0u8; 32]`) because the replica boots from the snapshot manifest. When cold
/// booting (`manifest_digest == [0u8; 32]`), a non-zero `spec_digest` is required.
pub(super) fn resolve_revision_spawn_digests(
    state: &ApiState,
    pool: &FunctionPoolRecord,
    rev: &FunctionRevision,
) -> Result<(Digest, Digest), HttpResponse> {
    let manifest_digest = resolve_revision_init_snapshot_digest(state, pool, rev)?;
    let spec_digest = if manifest_digest != [0u8; 32] && rev.spec_digest.is_none() {
        [0u8; 32]
    } else {
        resolve_revision_spec_digest(rev)?
    };
    Ok((spec_digest, manifest_digest))
}

pub(super) fn build_function_replica_create(
    pool: &FunctionPoolRecord,
    spec_digest: Digest,
    manifest_digest: Digest,
    request_id: RequestId,
    now_ms: u64,
) -> JobCreateRequest {
    let preemption_outcome = crate::routes::default_preemption(pool.runtime);
    let batch_start_deadline_unix_ms = if pool.tier == JobTier::Batch {
        now_ms
    } else {
        0
    };
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Function,
        runtime: pool.runtime,
        shape_class: pool.shape_class,
        tenant_id: pool.tenant_id,
        request_id,
        manifest_digest,
        spec_digest,
        cpu_millis: pool.cpu_millis,
        memory_mib: pool.memory_mib,
        deadline_unix_ms: now_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS),
        flags: CreateFlags::new(CreateMode::Create, pool.tier, preemption_outcome, false),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

pub(super) fn count_replica_states(live: &[(TrackedReplica, Option<bool>)]) -> (u32, u32, u32) {
    let mut starting = 0u32;
    let mut ready = 0u32;
    let mut stopping = 0u32;
    for (rep, ready_opt) in live {
        if rep.stopping {
            stopping += 1;
        } else if ready_opt.unwrap_or(false) {
            ready += 1;
        } else {
            starting += 1;
        }
    }
    (starting, ready, stopping)
}
