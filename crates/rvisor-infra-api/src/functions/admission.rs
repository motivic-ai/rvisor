use rvisor_protocol::JobId;

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, parse_idempotency_key_header, parse_json_body_object};
use crate::tenancy::AuthIdentity;

use super::cas_loop::{
    HandlerStep, StepCas, count_replica_states, query_live_replicas, reserve_and_spawn_slots,
    resolve_revision_spawn_digests, run_handler_cas_loop, try_cas_step,
};
use super::handlers::map_store_error;
use super::json_codec::{bad_request, not_found};
use super::model::{
    ADMISSION_HOLD_REFRESH_DIVISOR, MAX_ADMISSION_COUNT, QueueSample, TrackedReplica,
    WarmAdmissionOutcome,
};
use super::scale::effective_admission_hold_until;
use super::store::function_queue_name;

#[cfg(test)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum FastAdmissionHookPoint {
    BeforeFastReject,
    BeforeWarmRevalidate,
}

#[cfg(test)]
pub(super) type FastAdmissionHook = Box<dyn FnMut(FastAdmissionHookPoint)>;

#[cfg(test)]
thread_local! {
    pub(super) static FAST_ADMISSION_HOOK: std::cell::RefCell<Option<FastAdmissionHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn run_fast_admission_hook(point: FastAdmissionHookPoint) {
    let hook = FAST_ADMISSION_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = hook {
        hook(point);
        FAST_ADMISSION_HOOK.with(|slot| {
            if slot.borrow().is_none() {
                *slot.borrow_mut() = Some(hook);
            }
        });
    }
}

pub(super) fn handle_admit_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    if let Err(resp) = parse_idempotency_key_header(req) {
        return resp;
    }
    let tenant_id = match super::handlers::resolve_existing_function_tenant(auth, req, state, name)
    {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    for key in obj.keys() {
        if key != "count" {
            return bad_request(&format!("unknown field `{key}`"));
        }
    }
    let Some(count) = obj.get("count").and_then(JsonValue::as_u64) else {
        return bad_request("`count` is required and must be a positive integer");
    };
    if count == 0 || count > MAX_ADMISSION_COUNT {
        return bad_request(&format!("`count` must be in 1..={MAX_ADMISSION_COUNT}"));
    }

    let hold_ms = u64::try_from(state.admission_hold.as_millis()).unwrap_or(u64::MAX);
    let refresh_step_ms = hold_ms / ADMISSION_HOLD_REFRESH_DIVISOR;
    let stale_ms = u64::try_from(state.admission_sample_stale.as_millis()).unwrap_or(u64::MAX);

    // Lock-free fast path for `429 queue_full` and warm no-write admissions:
    // load the entry, check `max_queued`, and if warm with no exited replicas and no hold
    // refresh needed (> hold / 4), re-validate against this process's cache and answer
    // without taking `_op_guard` or writing the store.
    'fast_path: {
        let loaded = match state.functions.load_entry_fresh(tenant_id, name) {
            Ok(Some(l)) => l,
            Ok(None) => return not_found("function pool not found"),
            Err(err) => return map_store_error(err),
        };
        let entry = &loaded.entry;
        let revision = entry.current.revision;
        let Some(stored_rev) = entry.revisions.get(&revision) else {
            return not_found("function revision not found");
        };
        let pool = &entry.current;
        let now_ms = state.now_unix_ms();

        if let Some(max_queued) = pool.max_queued
            && let Some(queued) = state
                .functions
                .fresh_estimated_queued(tenant_id, name, revision, now_ms, stale_ms)
            && queued.saturating_add(count) > max_queued
        {
            #[cfg(test)]
            run_fast_admission_hook(FastAdmissionHookPoint::BeforeFastReject);
            if state.functions.try_record_fast_rejected(
                tenant_id,
                name,
                entry.generation,
                entry.slot_seed,
                revision,
                count,
            ) {
                return queue_full_response(queued, max_queued, count);
            }
            break 'fast_path;
        }

        let desired_hold = now_ms.saturating_add(hold_ms);
        let effective_stored_hold = effective_admission_hold_until(
            stored_rev.admission_hold_until_unix_ms,
            now_ms,
            hold_ms,
        );
        let hold_needs_clamp = effective_stored_hold < stored_rev.admission_hold_until_unix_ms;
        let hold_needs_refresh =
            hold_ms > 0 && desired_hold.saturating_sub(effective_stored_hold) > refresh_step_ms;
        let hold_needs_write = hold_needs_clamp || hold_needs_refresh;

        if !entry.has_unresolved_intents() && !hold_needs_write && !stored_rev.replicas.is_empty() {
            let (live, exited) = match query_live_replicas(state, &stored_rev.replicas) {
                Ok(res) => res,
                Err(resp) => return resp,
            };
            let (starting, ready, _stopping) = count_replica_states(&live);
            if starting.saturating_add(ready) > 0 && exited.is_empty() {
                let counted_replicas: Vec<JobId> = live
                    .iter()
                    .filter(|(rep, _)| !rep.stopping)
                    .map(|(rep, _)| rep.job_id)
                    .collect();
                #[cfg(test)]
                run_fast_admission_hook(FastAdmissionHookPoint::BeforeWarmRevalidate);
                match state.functions.try_record_warm_admission(
                    tenant_id,
                    name,
                    entry.generation,
                    entry.slot_seed,
                    revision,
                    &counted_replicas,
                    pool.max_queued,
                    count,
                    now_ms,
                    stale_ms,
                ) {
                    WarmAdmissionOutcome::Admitted => {
                        return admit_ok_response(
                            name,
                            revision,
                            ready,
                            starting,
                            state.admission_valid_ms,
                        );
                    }
                    WarmAdmissionOutcome::QueueFull(queued) => {
                        return queue_full_response(queued, pool.max_queued.unwrap_or(0), count);
                    }
                    WarmAdmissionOutcome::Stale => {}
                }
            }
        }
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut skipped_slots: u32 = 0;

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries admitting function work",
        |loaded| {
            let entry = &loaded.entry;
            let revision = entry.current.revision;
            let Some(stored_rev) = entry.revisions.get(&revision) else {
                return Err(not_found("function revision not found"));
            };
            let pool = &entry.current;
            let now_ms = state.now_unix_ms();

            if let Some(max_queued) = pool.max_queued
                && let Some(queued) = state
                    .functions
                    .fresh_estimated_queued(tenant_id, name, revision, now_ms, stale_ms)
                && queued.saturating_add(count) > max_queued
            {
                state
                    .functions
                    .record_rejected(tenant_id, name, revision, count);
                return Ok(HandlerStep::Done(queue_full_response(
                    queued, max_queued, count,
                )));
            }

            let desired_hold = now_ms.saturating_add(hold_ms);
            let effective_stored_hold = effective_admission_hold_until(
                stored_rev.admission_hold_until_unix_ms,
                now_ms,
                hold_ms,
            );
            let hold_needs_clamp = effective_stored_hold < stored_rev.admission_hold_until_unix_ms;
            let hold_needs_refresh =
                hold_ms > 0 && desired_hold.saturating_sub(effective_stored_hold) > refresh_step_ms;
            let hold_needs_write = hold_needs_clamp || hold_needs_refresh;

            let (mut live, exited) = query_live_replicas(state, &stored_rev.replicas)?;
            let (starting, ready, _stopping) = count_replica_states(&live);
            let active_count = starting.saturating_add(ready);

            if active_count > 0 {
                if hold_needs_write || !exited.is_empty() {
                    let mut candidate = entry.clone();
                    if let Some(rev_mut) = candidate.revisions.get_mut(&revision) {
                        rev_mut.replicas = live.iter().map(|(r, _)| *r).collect();
                        rev_mut.admission_hold_until_unix_ms = desired_hold;
                    }
                    if matches!(
                        try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                        StepCas::Mismatch(_)
                    ) {
                        return Ok(HandlerStep::RetryCas);
                    }
                }
                state
                    .functions
                    .record_accepted(tenant_id, name, revision, count);
                state
                    .functions
                    .record_admitted_since_sample(tenant_id, name, revision, count);
                return Ok(HandlerStep::Done(admit_ok_response(
                    name,
                    revision,
                    ready,
                    starting,
                    state.admission_valid_ms,
                )));
            }

            if pool.max_replicas == 0 {
                return Err(HttpResponse::error(
                    true,
                    409,
                    "Conflict",
                    "max_replicas_zero",
                    "function pool has `max_replicas` 0; cannot start replicas",
                ));
            }

            let (spec_digest, manifest_digest) =
                resolve_revision_spawn_digests(state, pool, &stored_rev.meta)?;
            let target_desired = stored_rev.desired_replicas.max(1).min(pool.max_replicas);
            let Some(outcome) = reserve_and_spawn_slots(
                state,
                tenant_id,
                name,
                revision,
                &loaded,
                live.iter().map(|(r, _)| *r).collect(),
                target_desired,
                true,
                1,
                spec_digest,
                manifest_digest,
                &mut skipped_slots,
                |done_entry, active_after| {
                    if active_after >= 1 {
                        let mut final_entry = done_entry.clone();
                        if let Some(rev_mut) = final_entry.revisions.get_mut(&revision) {
                            rev_mut.admission_hold_until_unix_ms = desired_hold;
                        }
                        Ok(Some(final_entry))
                    } else {
                        Ok(None)
                    }
                },
            )?
            else {
                return Ok(HandlerStep::RetryCas);
            };

            if !outcome.finished {
                return Ok(HandlerStep::Continue);
            }
            state
                .functions
                .record_accepted(tenant_id, name, revision, count);
            state
                .functions
                .record_admitted_since_sample(tenant_id, name, revision, count);
            for (job_id, is_ready) in outcome.created {
                if !live.iter().any(|(r, _)| r.job_id == job_id) {
                    live.push((
                        TrackedReplica {
                            job_id,
                            stopping: false,
                            terminate_delivered: false,
                        },
                        Some(is_ready),
                    ));
                }
            }
            let (starting_after, ready_after, _stopping_after) = count_replica_states(&live);
            Ok(HandlerStep::Done(admit_ok_response(
                name,
                revision,
                ready_after,
                starting_after,
                state.admission_valid_ms,
            )))
        },
    )
}

fn queue_full_response(queued: u64, max_queued: u64, count: u64) -> HttpResponse {
    let msg =
        format!("function queue depth {queued} plus {count} exceeds `max_queued` {max_queued}");
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from("queue_full"));
    obj.insert("message".into(), JsonValue::from(msg));
    obj.insert("queued".into(), JsonValue::from(queued));
    obj.insert("max_queued".into(), JsonValue::from(max_queued));
    HttpResponse::json(429, "Too Many Requests", &JsonValue::Object(obj))
        .with_header("Retry-After", "1")
}

fn admit_ok_response(
    name: &str,
    revision: u64,
    ready_replicas: u32,
    starting_replicas: u32,
    admission_valid_ms: u64,
) -> HttpResponse {
    let valid_for_ms = if ready_replicas > 0 {
        admission_valid_ms
    } else {
        0
    };
    let mut resp = JsonObject::new();
    resp.insert("revision".into(), JsonValue::from(revision));
    resp.insert(
        "queue_name".into(),
        JsonValue::from(function_queue_name(name, revision)),
    );
    resp.insert("ready_replicas".into(), JsonValue::from(ready_replicas));
    resp.insert(
        "starting_replicas".into(),
        JsonValue::from(starting_replicas),
    );
    resp.insert("valid_for_ms".into(), JsonValue::from(valid_for_ms));
    HttpResponse::json(200, "OK", &JsonValue::Object(resp))
}

pub(super) fn parse_queue_sample(obj: &JsonObject) -> Result<QueueSample, String> {
    let sample_obj = obj
        .get("sample")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "`sample` is required and must be a JSON object".to_owned())?;
    let req_u64 = |field: &str| -> Result<u64, String> {
        sample_obj
            .get(field)
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                format!("`sample.{field}` is required and must be a non-negative integer")
            })
    };
    Ok(QueueSample {
        queued: req_u64("queued")?,
        in_flight: req_u64("in_flight")?,
        oldest_queued_age_ms: req_u64("oldest_queued_age_ms")?,
        sampled_at_unix_ms: req_u64("sampled_at_unix_ms")?,
    })
}
