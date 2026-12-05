use std::collections::BTreeMap;

use crate::internal::IngressWakeupError;
use crate::tenancy::AuthIdentity;
use rvisor_protocol::{JobId, ProjectId};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, parse_json_body_object, parse_json_u32};

use super::admission::parse_queue_sample;
use super::cas_loop::{
    HandlerStep, LiveReplica, StepCas, count_replica_states, query_live_replicas,
    reserve_and_spawn_slots, resolve_revision_spawn_digests, run_handler_cas_loop,
    terminate_stopping_replicas_in_rev, try_cas_step,
};
use super::json_codec::{bad_request, not_found};
use super::model::TrackedReplica;

pub(super) fn effective_admission_hold_until(stored_until: u64, now_ms: u64, hold_ms: u64) -> u64 {
    stored_until.min(now_ms.saturating_add(hold_ms))
}

/// Admin-only `POST /v1/internal/functions/scale` handler for `rvisor-infra-autoscaler`.
///
/// Caller has already been verified as `AuthIdentity::Admin` by
/// `internal_ingress::dispatch_internal_admin`.
pub(crate) fn handle_internal_scale_function(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.method != "POST" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let Some(tenant_id) = obj.get("tenant_id").and_then(JsonValue::as_u64) else {
        return bad_request("`tenant_id` is required and must be a non-negative integer");
    };
    let Some(name) = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
    else {
        return bad_request("`name` is required and must be a non-empty string");
    };
    let Some(revision) = obj.get("revision").and_then(JsonValue::as_u64) else {
        return bad_request("`revision` is required and must be >= 1");
    };
    if revision == 0 {
        return bad_request("`revision` must be >= 1");
    }
    let desired_replicas = match obj.get("desired_replicas") {
        Some(v) => match parse_json_u32(v, "desired_replicas") {
            Ok(n) => n,
            Err(msg) => return bad_request(&msg),
        },
        None => return bad_request("`desired_replicas` is required"),
    };
    let sample = match parse_queue_sample(&obj) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut skipped_slots: u32 = 0;

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries scaling function",
        |loaded| {
            let entry = &loaded.entry;
            let Some(stored_rev) = entry.revisions.get(&revision) else {
                return Err(not_found("function revision not found"));
            };

            let pool = &entry.current;
            let min_bound = if pool.revision == revision {
                pool.min_replicas
            } else {
                0
            };
            let base_desired = desired_replicas.clamp(min_bound, pool.max_replicas);
            let now_ms = state.now_unix_ms();
            let hold_ms = u64::try_from(state.admission_hold.as_millis()).unwrap_or(u64::MAX);
            let effective_hold_until = effective_admission_hold_until(
                stored_rev.admission_hold_until_unix_ms,
                now_ms,
                hold_ms,
            );
            let needs_hold_clamp = effective_hold_until < stored_rev.admission_hold_until_unix_ms;
            let admission_held = pool.revision == revision
                && now_ms < effective_hold_until
                && base_desired < 1
                && pool.max_replicas >= 1;
            let clamped_desired = if admission_held { 1 } else { base_desired };

            let (mut live, exited) = query_live_replicas(state, &stored_rev.replicas)?;
            let active_count = live.iter().filter(|(r, _)| !r.stopping).count() as u32;

            if active_count == clamped_desired {
                if !exited.is_empty()
                    || stored_rev.desired_replicas != clamped_desired
                    || needs_hold_clamp
                {
                    let mut candidate = entry.clone();
                    if let Some(rev_mut) = candidate.revisions.get_mut(&revision) {
                        rev_mut.replicas = live.iter().map(|(r, _)| *r).collect();
                        rev_mut.desired_replicas = clamped_desired;
                        if needs_hold_clamp {
                            rev_mut.admission_hold_until_unix_ms = effective_hold_until;
                        }
                    }
                    if matches!(
                        try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                        StepCas::Mismatch(_)
                    ) {
                        return Ok(HandlerStep::RetryCas);
                    }
                }
                state.functions.set_last_sample(
                    tenant_id,
                    name,
                    revision,
                    sample,
                    state.now_unix_ms(),
                );
                return Ok(HandlerStep::Done(scale_ok_response(
                    revision,
                    clamped_desired,
                    &live,
                    admission_held,
                )));
            }

            if clamped_desired > active_count {
                let (spec_digest, manifest_digest) =
                    resolve_revision_spawn_digests(state, pool, &stored_rev.meta)?;
                let needed = (clamped_desired - active_count) as usize;
                let Some(outcome) = reserve_and_spawn_slots(
                    state,
                    tenant_id,
                    name,
                    revision,
                    &loaded,
                    live.iter().map(|(r, _)| *r).collect(),
                    clamped_desired,
                    false,
                    needed,
                    spec_digest,
                    manifest_digest,
                    &mut skipped_slots,
                    |done_entry, _| {
                        if needs_hold_clamp {
                            let mut clamped = done_entry.clone();
                            if let Some(rev_mut) = clamped.revisions.get_mut(&revision) {
                                rev_mut.admission_hold_until_unix_ms = rev_mut
                                    .admission_hold_until_unix_ms
                                    .min(effective_hold_until);
                            }
                            Ok(Some(clamped))
                        } else {
                            Ok(None)
                        }
                    },
                )?
                else {
                    return Ok(HandlerStep::RetryCas);
                };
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
                let active_after = live.iter().filter(|(r, _)| !r.stopping).count() as u32;
                if active_after == clamped_desired {
                    state.functions.set_last_sample(
                        tenant_id,
                        name,
                        revision,
                        sample,
                        state.now_unix_ms(),
                    );
                    return Ok(HandlerStep::Done(scale_ok_response(
                        revision,
                        clamped_desired,
                        &live,
                        admission_held,
                    )));
                }
                Ok(HandlerStep::Continue)
            } else {
                // Scale down: mark the newest `drop_count` non-stopping replicas as `stopping`.
                let drop_count = (active_count - clamped_desired) as usize;
                let ready_by_id: BTreeMap<JobId, Option<bool>> =
                    live.iter().map(|(r, rdy)| (r.job_id, *rdy)).collect();
                let mut intent_entry = entry.clone();
                if let Some(rev_mut) = intent_entry.revisions.get_mut(&revision) {
                    rev_mut.replicas = live.iter().map(|(r, _)| *r).collect();
                    rev_mut.desired_replicas = clamped_desired;
                    if needs_hold_clamp {
                        rev_mut.admission_hold_until_unix_ms = effective_hold_until;
                    }
                    let mut remaining = drop_count;
                    for rep in rev_mut.replicas.iter_mut().rev() {
                        if !rep.stopping && remaining > 0 {
                            rep.stopping = true;
                            rep.terminate_delivered = false;
                            remaining -= 1;
                        }
                    }
                }
                let StepCas::Ok(Some(intent_raw)) =
                    try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry))?
                else {
                    return Ok(HandlerStep::RetryCas);
                };

                // Step (b) & (c): execute idempotent terminates newest-first and commit progress.
                let mut done_entry = intent_entry.clone();
                if let Some(rev_mut) = done_entry.revisions.get_mut(&revision)
                    && let Some(err_resp) =
                        terminate_stopping_replicas_in_rev(state, rev_mut, AuthIdentity::Admin)
                {
                    if done_entry != intent_entry {
                        let _ = state.functions.cas_entry(
                            tenant_id,
                            name,
                            Some(&intent_raw),
                            Some(&done_entry),
                        );
                    }
                    return Err(err_resp);
                }
                if matches!(
                    try_cas_step(state, tenant_id, name, &intent_raw, Some(&done_entry))?,
                    StepCas::Mismatch(_)
                ) {
                    return Ok(HandlerStep::RetryCas);
                }
                let final_live: Vec<LiveReplica> = done_entry
                    .revisions
                    .get(&revision)
                    .map(|rev| {
                        rev.replicas
                            .iter()
                            .map(|&r| (r, ready_by_id.get(&r.job_id).copied().flatten()))
                            .collect()
                    })
                    .unwrap_or_default();
                state.functions.set_last_sample(
                    tenant_id,
                    name,
                    revision,
                    sample,
                    state.now_unix_ms(),
                );
                Ok(HandlerStep::Done(scale_ok_response(
                    revision,
                    clamped_desired,
                    &final_live,
                    admission_held,
                )))
            }
        },
    )
}

fn scale_ok_response(
    revision: u64,
    clamped_desired: u32,
    live: &[LiveReplica],
    admission_held: bool,
) -> HttpResponse {
    let (starting, ready, stopping) = count_replica_states(live);
    let mut resp = JsonObject::new();
    resp.insert("revision".into(), JsonValue::from(revision));
    resp.insert("desired".into(), JsonValue::from(clamped_desired));
    resp.insert("starting".into(), JsonValue::from(starting));
    resp.insert("ready".into(), JsonValue::from(ready));
    resp.insert("stopping".into(), JsonValue::from(stopping));
    resp.insert("admission_held".into(), JsonValue::from(admission_held));
    HttpResponse::json(200, "OK", &JsonValue::Object(resp))
}

/// Wake-on-demand scale-up hook (`#1375`) invoked by `POST /v1/internal/ingress/wakeup`
/// when `delta_to_start > 0` and no custom `IngressWakeupHandler` override is installed.
///
/// Scales the active revision of `(tenant_id, name)` monotonically UP to `desired_replicas`
/// (clamped to `min_replicas..=max_replicas`, never scaling down) and sets an admission hold
/// so the autoscaler does not immediately scale the freshly woken pool back down to zero.
///
/// Returns `Ok(directory_version)` unchanged when `(tenant_id, name)` is a non-function
/// `ReplicaPool` route not backed by [`crate::functions::FunctionPoolStore`].
pub(crate) fn scale_function_pool_for_wakeup(
    state: &ApiState,
    tenant_id: ProjectId,
    name: &str,
    desired_replicas: u32,
) -> Result<u64, IngressWakeupError> {
    if state.functions.get(tenant_id, name).is_none() {
        return Ok(state.ingress.directory_version());
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut skipped_slots: u32 = 0;

    let resp = run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries scaling function for wakeup",
        |loaded| {
            let entry = &loaded.entry;
            let pool = &entry.current;
            let revision = pool.revision;
            let Some(stored_rev) = entry.revisions.get(&revision) else {
                return Err(not_found("function revision not found"));
            };

            let clamped_desired = desired_replicas.clamp(pool.min_replicas, pool.max_replicas);
            let now_ms = state.now_unix_ms();
            let hold_ms = u64::try_from(state.admission_hold.as_millis()).unwrap_or(u64::MAX);
            let hold_until = now_ms.saturating_add(hold_ms);

            let (mut live, exited) = query_live_replicas(state, &stored_rev.replicas)?;
            let active_count = live.iter().filter(|(r, _)| !r.stopping).count() as u32;
            // Wake-on-demand only ever scales up; never terminate existing replicas here.
            let target_desired = clamped_desired.max(active_count);

            if target_desired <= active_count {
                if !exited.is_empty()
                    || stored_rev.desired_replicas < target_desired
                    || stored_rev.admission_hold_until_unix_ms < hold_until
                {
                    let mut candidate = entry.clone();
                    if let Some(rev_mut) = candidate.revisions.get_mut(&revision) {
                        rev_mut.replicas = live.iter().map(|(r, _)| *r).collect();
                        rev_mut.desired_replicas = rev_mut.desired_replicas.max(target_desired);
                        rev_mut.admission_hold_until_unix_ms =
                            rev_mut.admission_hold_until_unix_ms.max(hold_until);
                    }
                    if matches!(
                        try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                        StepCas::Mismatch(_)
                    ) {
                        return Ok(HandlerStep::RetryCas);
                    }
                }
                return Ok(HandlerStep::Done(scale_ok_response(
                    revision,
                    target_desired,
                    &live,
                    true,
                )));
            }

            let (spec_digest, manifest_digest) =
                resolve_revision_spawn_digests(state, &loaded.entry.current, &stored_rev.meta)?;
            let needed = (target_desired - active_count) as usize;
            let Some(outcome) = reserve_and_spawn_slots(
                state,
                tenant_id,
                name,
                revision,
                &loaded,
                live.iter().map(|(r, _)| *r).collect(),
                target_desired,
                false,
                needed,
                spec_digest,
                manifest_digest,
                &mut skipped_slots,
                |done_entry, _| {
                    let mut held = done_entry.clone();
                    if let Some(rev_mut) = held.revisions.get_mut(&revision) {
                        rev_mut.admission_hold_until_unix_ms =
                            rev_mut.admission_hold_until_unix_ms.max(hold_until);
                    }
                    Ok(Some(held))
                },
            )?
            else {
                return Ok(HandlerStep::RetryCas);
            };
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
            let active_after = live.iter().filter(|(r, _)| !r.stopping).count() as u32;
            if active_after >= target_desired {
                return Ok(HandlerStep::Done(scale_ok_response(
                    revision,
                    target_desired,
                    &live,
                    true,
                )));
            }
            Ok(HandlerStep::Continue)
        },
    );

    if resp.status == 200 {
        Ok(state.ingress.directory_version())
    } else {
        Err(IngressWakeupError::Unavailable {
            message: format!(
                "wake-on-demand scale failed for service `{name}` (status {})",
                resp.status
            ),
            directory_version: state.ingress.directory_version(),
            retry_after_secs: Some(1),
        })
    }
}
