//! Batched `SpawnBatch` admission, fencing, capacity reservation, and supervisor launch.

use std::env;
use std::io;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use rvisor_protocol::{
    AdmitDecision, JobRuntime, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PreemptionOutcome,
    ReadyOutcome, RefusalReason, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnReadyEvent,
    SpawnSource, WorkerMessage,
};

use crate::bare;
use crate::console::Console;
use crate::hooks::validate_sealed_spawn_secrets;
use crate::journal::{ActiveSandboxRecord, now_unix_ms};
use crate::supervisor::{FreshLaunchSpec, SandboxControl, spawn_fresh_supervisor};
use crate::wire::FrameWriter;

use super::shared::WorkerShared;
use super::state::{ActiveSandboxEntry, RequestOutcome, WorkerState};

pub(super) fn handle_spawn_batch(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    batch: SpawnBatch,
) -> io::Result<()> {
    if batch.items.is_empty() {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if !state.self_fenced
            && batch.lease_term == state.lease_term
            && !state.lease_expired(now)
            && batch.leader_term > state.highest_leader_term
        {
            let prev = state.highest_leader_term;
            state.highest_leader_term = batch.leader_term;
            if let Err(err) = shared.persist_locked(&state) {
                state.highest_leader_term = prev;
                return Err(err);
            }
        }
        return Ok(());
    }

    // Process each item independently and emit `SpawnAdmitReply` immediately
    // without waiting for other items in the batch or for warden startup.
    // Lease and leader term fencing are re-verified inside the mutex per item
    // so concurrent term updates or lease expiration cannot race across items.
    for item in batch.items {
        crate::stage_trace::emit("worker_recv", item.job_id);
        if let Some(handle) = process_single_spawn_item(
            shared,
            writer,
            correlation_id,
            batch.leader_term,
            batch.lease_term,
            item,
        )? {
            shared.track_session_thread(handle);
        }
    }
    Ok(())
}

pub(super) enum ItemAdmission {
    Refuse(RefusalReason),
    IdempotentAdmitted(Option<SpawnReadyEvent>),
    Launch(Box<FreshLaunchSpec>),
}

/// Evaluate lease/leader fencing, tombstones, and idempotent retries under `state`.
/// Returns `Ok(Some(admission))` if already resolved, or `Ok(None)` if this is a fresh item.
pub(super) fn check_locked_fence_or_existing(
    shared: &WorkerShared,
    state: &mut WorkerState,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
    now: Instant,
    now_ms: u64,
    item: &SpawnItem,
) -> io::Result<Option<ItemAdmission>> {
    // Check LeaseTerm, self-fence, & lease expiration FIRST; never mutate
    // highest_leader_term or placement watermarks when fenced or stale.
    if state.self_fenced || lease_term != state.lease_term || state.lease_expired(now) {
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::StaleLeaseTerm)));
    }
    if leader_term < state.highest_leader_term {
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::StaleLeaderTerm)));
    }
    if state.shutdown {
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::Draining)));
    }

    state.prune_expired_entries(now_ms);
    let key = (item.request_id, item.attempt);
    let prev_leader_term = state.highest_leader_term;
    let leader_term_advanced = leader_term > prev_leader_term;

    if state.tombstones.contains_key(&key)
        || state
            .terminate_tombstones
            .contains(&(item.job_id, item.epoch))
    {
        if leader_term_advanced {
            state.highest_leader_term = leader_term;
            if let Err(err) = shared.persist_locked(state) {
                state.highest_leader_term = prev_leader_term;
                return Err(err);
            }
        }
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::Tombstoned)));
    }

    if let Some(existing) = state.request_index.get(&key).cloned() {
        if leader_term_advanced {
            state.highest_leader_term = leader_term;
            if let Err(err) = shared.persist_locked(state) {
                state.highest_leader_term = prev_leader_term;
                return Err(err);
            }
        }
        let ready_replay = match existing {
            RequestOutcome::Starting | RequestOutcome::Exited { .. } => None,
            RequestOutcome::Running {
                job_id,
                epoch,
                control_endpoint,
            } => Some(SpawnReadyEvent {
                request_id: item.request_id,
                job_id,
                attempt: item.attempt,
                epoch,
                outcome: ReadyOutcome::Ready { control_endpoint },
            }),
            RequestOutcome::Failed {
                job_id,
                epoch,
                code,
                message,
                ..
            } => Some(SpawnReadyEvent {
                request_id: item.request_id,
                job_id,
                attempt: item.attempt,
                epoch,
                outcome: ReadyOutcome::Failed { code, message },
            }),
        };
        return Ok(Some(ItemAdmission::IdempotentAdmitted(ready_replay)));
    }

    Ok(None)
}

pub(super) fn process_single_spawn_item(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
    item: SpawnItem,
) -> io::Result<Option<JoinHandle<()>>> {
    let request_id = item.request_id;
    let job_id = item.job_id;
    let attempt = item.attempt;
    let admission = if let Some(ref validator) = shared.spec_validator {
        // Phase 1: check fencing, tombstones, idempotency, deadline, and draining
        // before performing any spec lookup outside the worker state mutex.
        let pre_resolved = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let now_ms = now_unix_ms();
            if let Some(resolved) = check_locked_fence_or_existing(
                shared,
                &mut state,
                leader_term,
                lease_term,
                now,
                now_ms,
                &item,
            )? {
                Some(resolved)
            } else if item.deadline_unix_ms <= now_ms || shared.is_draining(&state) {
                let reason = if item.deadline_unix_ms <= now_ms {
                    RefusalReason::Tombstoned
                } else {
                    RefusalReason::Draining
                };
                let prev_leader_term = state.highest_leader_term;
                if leader_term > prev_leader_term {
                    state.highest_leader_term = leader_term;
                    if let Err(err) = shared.persist_locked(&state) {
                        state.highest_leader_term = prev_leader_term;
                        return Err(err);
                    }
                }
                Some(ItemAdmission::Refuse(reason))
            } else {
                None
            }
        };

        if let Some(resolved) = pre_resolved {
            resolved
        } else {
            // Phase 2: validate spec blob WITHOUT holding `shared.state` mutex so
            // background threads (`lease-monitor`, `worker-telemetry`, `exit-outbox`,
            // and sandbox supervisors) are never blocked on state contention. Because
            // this runs synchronously on `run_connection_loop`, `SpecValidatorHook`
            // implementations must remain fast, O(1), bounded local checks so
            // subsequent control-plane frames (e.g., `LeaseRenewResponse`) are not delayed.
            let spec_validation = validator.validate_spawn(&item);

            // Phase 3: re-acquire mutex and re-verify fencing, shutdown, tombstones,
            // and idempotency atomically before admitting or refusing.
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let now_ms = now_unix_ms();
            if let Some(resolved) = check_locked_fence_or_existing(
                shared,
                &mut state,
                leader_term,
                lease_term,
                now,
                now_ms,
                &item,
            )? {
                resolved
            } else {
                admit_fresh_item(
                    shared,
                    &mut state,
                    writer,
                    correlation_id,
                    leader_term,
                    now_ms,
                    spec_validation,
                    item,
                )?
            }
        }
    } else {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let now_ms = now_unix_ms();
        if let Some(resolved) = check_locked_fence_or_existing(
            shared,
            &mut state,
            leader_term,
            lease_term,
            now,
            now_ms,
            &item,
        )? {
            resolved
        } else {
            admit_fresh_item(
                shared,
                &mut state,
                writer,
                correlation_id,
                leader_term,
                now_ms,
                Ok(()),
                item,
            )?
        }
    };

    match admission {
        ItemAdmission::Refuse(reason) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id,
                job_id,
                attempt,
                decision: AdmitDecision::Refused(reason),
            });
            let _ = writer.send(&reply, correlation_id);
        }
        ItemAdmission::IdempotentAdmitted(ready_replay) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id,
                job_id,
                attempt,
                decision: AdmitDecision::Admitted,
            });
            let _ = writer.send(&reply, correlation_id);
            if let Some(ev) = ready_replay {
                let _ = writer.send(&WorkerMessage::SpawnReadyEvent(ev), correlation_id);
            }
        }
        ItemAdmission::Launch(launch_spec) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id,
                job_id,
                attempt,
                decision: AdmitDecision::Admitted,
            });
            let _ = writer.send(&reply, correlation_id);
            match spawn_fresh_supervisor(Arc::clone(shared), *launch_spec) {
                Ok(handle) => return Ok(Some(handle)),
                Err(err) => eprintln!("rvisor-worker: failed to spawn supervisor thread: {err}"),
            }
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn admit_fresh_item(
    shared: &WorkerShared,
    state: &mut WorkerState,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    leader_term: LeaderTerm,
    now_ms: u64,
    spec_validation: Result<(), RefusalReason>,
    item: SpawnItem,
) -> io::Result<ItemAdmission> {
    let prev_leader_term = state.highest_leader_term;
    let leader_term_advanced = leader_term > prev_leader_term;

    let initial_exposure_bytes = u64::from(item.limits.memory_mib).saturating_mul(1024 * 1024);
    let is_manifest = matches!(item.source, SpawnSource::Manifest { .. });
    let bare = matches!(item.source, SpawnSource::Bare { .. });
    let is_image_build = matches!(item.source, SpawnSource::ImageBuild { .. });
    let self_supervised = bare || is_image_build;
    let vivid = item.runtime == JobRuntime::Vivid;
    // An rvisor sandbox under a warden: the one kind with a pool, a console, a NIC, GPUs
    // and, so far, a snapshot.
    let warden = !self_supervised && !vivid;
    let gpu_count = item.gpu_count;
    let self_bin = if self_supervised && bare::SUPPORTED {
        env::current_exe().ok()
    } else {
        None
    };
    let outcome = if warden {
        PreemptionOutcome::Move
    } else {
        PreemptionOutcome::Terminate
    };

    let vivid_cpu_tag_unsupported = vivid
        && item
            .vivid_cpu_tag
            .as_deref()
            .is_some_and(|tag| !shared.vivid().is_some_and(|m| m.supports_cpu_tag(tag)));

    // Enforce the exact same `<= now_ms` cutoff used by `prune_expired_entries`
    // and `handle_cancel_request`: once a request's deadline has passed, its
    // tombstone or completed-request record may have been evicted, so a delayed
    // fresh SpawnBatch MUST be refused rather than bypassing cancellation or
    // re-executing a finished attempt.
    let refusal = if item.deadline_unix_ms <= now_ms {
        Some(RefusalReason::Tombstoned)
    } else if shared.is_draining(state) || state.shutdown {
        Some(RefusalReason::Draining)
    } else if let Err(reason) = spec_validation {
        Some(reason)
    } else if bare != (item.runtime == JobRuntime::Bare)
        || (is_image_build && vivid)
        || (gpu_count > 0 && !warden)
        || validate_sealed_spawn_secrets(
            &item,
            shared.secrets_seal_key.as_ref(),
            shared.egress_secret_hook.is_some(),
        )
        .is_err()
    {
        Some(RefusalReason::InvalidSpec)
    } else if (self_supervised && self_bin.is_none())
        || (vivid && shared.vivid.is_none())
        || vivid_cpu_tag_unsupported
    {
        Some(RefusalReason::UnsupportedBuild)
    } else if state.sandboxes.contains_key(&item.job_id) {
        Some(RefusalReason::InvalidSpec)
    } else if is_manifest
        && state
            .exited_sandboxes
            .get(&item.job_id)
            .is_some_and(|&exited| exited >= item.epoch)
    {
        Some(RefusalReason::Tombstoned)
    } else if (gpu_count > 0
        && (shared.gpu_broker.is_none()
            || shared.hooks.gpu_cleanup.cleanup_pending(item.job_id)
            || shared.hooks.gpu_cleanup.clean_slot_count(item.gpu_kind) < usize::from(gpu_count)))
        || !state.can_fit(item.limits)
        || !state.exposure.can_admit(initial_exposure_bytes, outcome)
    {
        Some(RefusalReason::NoCapacity)
    } else {
        None
    };

    if let Some(reason) = refusal {
        if leader_term_advanced {
            state.highest_leader_term = leader_term;
            if let Err(err) = shared.persist_locked(state) {
                state.highest_leader_term = prev_leader_term;
                return Err(err);
            }
        }
        return Ok(ItemAdmission::Refuse(reason));
    }

    // GPU jobs, self-supervised jobs (bare and image-build), and data-scoped
    // jobs must never consume an idle pre-started warden (data-scoped jobs
    // carry a per-tenant `--data-namespace` at warden spawn time).
    let prestarted = if !warden || gpu_count > 0 || shared.has_data_endpoint() {
        None
    } else {
        shared.pool.try_acquire()
    };
    let pool_stage = if prestarted.is_some() {
        "pool_hit"
    } else {
        "pool_miss"
    };
    crate::stage_trace::emit(pool_stage, item.job_id);
    let (socket_path, exit_journal_path) = if let Some(ref pre) = prestarted {
        (
            pre.socket_path().to_path_buf(),
            pre.exit_journal_path().to_path_buf(),
        )
    } else {
        shared.sandbox_paths(item.job_id, item.attempt, item.epoch)
    };
    let now = Instant::now();
    // Start fresh wardens at PROTOCOL_VERSION (v2) before Hello negotiation;
    // the supervisor upgrades rvisor wardens up to negotiated_protocol_version post-Ready.
    let warden_protocol_version = shared.negotiated_protocol_version.min(PROTOCOL_VERSION);
    let control = Arc::new(SandboxControl::new_with_version(warden_protocol_version));
    let key = (item.request_id, item.attempt);
    let runtime = if self_supervised {
        JobRuntime::Bare
    } else {
        item.runtime
    };
    let console = match runtime {
        JobRuntime::Warden => match &prestarted {
            Some(pre) => pre.console(),
            None => shared.consoles.as_ref().map(|_| Console::new()),
        },
        JobRuntime::Bare | JobRuntime::Vivid => None,
    };
    if !self_supervised && let Some(ref console) = console {
        console.attach_control(&control);
    }

    let record = ActiveSandboxRecord {
        job_id: item.job_id,
        request_id: item.request_id,
        attempt: item.attempt,
        epoch: item.epoch,
        worker_id: state.worker_id,
        limits: item.limits,
        deadline_unix_ms: item.deadline_unix_ms,
        control_socket_path: socket_path.clone(),
        exit_journal_path: exit_journal_path.clone(),
        runtime,
        is_image_build,
        process_pid: 0,
        process_start_ticks: 0,
    };

    let effective_vivid_cpu_tag = if vivid {
        if let Some(ref tag) = item.vivid_cpu_tag {
            Some(tag.clone())
        } else if matches!(item.source, SpawnSource::ColdBoot { .. }) {
            shared
                .vivid()
                .and_then(|m| m.default_cpu_tag().map(ToOwned::to_owned))
        } else {
            None
        }
    } else {
        None
    };

    if leader_term_advanced {
        state.highest_leader_term = leader_term;
    }
    state.reserve(item.limits);
    state.sandboxes.insert(
        item.job_id,
        ActiveSandboxEntry {
            record,
            control: Arc::clone(&control),
            console: console.clone(),
            tenant_id: item.tenant_id,
            is_checkpointable: !self_supervised,
            has_gpu: gpu_count > 0,
            gpu_vram_mib: 0,
            vivid_cpu_tag: effective_vivid_cpu_tag.clone(),
        },
    );
    state.request_index.insert(key, RequestOutcome::Starting);

    if let Err(err) = shared.persist_locked(state) {
        // Roll back all in-memory state and capacity; do not admit or launch a warden.
        // Any acquired `prestarted` warden is cleanly killed/reaped on drop.
        state.highest_leader_term = prev_leader_term;
        state.sandboxes.remove(&item.job_id);
        state.request_index.remove(&key);
        state.release(item.limits);
        drop(prestarted);
        return Err(err);
    }

    // Placement is durably admitted and accounted locally: advance per-shard
    // placement watermark and register initial exposure bytes and dataplane activity.
    state.watermarks.record_applied(item.job_id);
    state.job_activity.register(item.job_id, now_unix_ms());
    state
        .exposure
        .register_job(item.job_id, initial_exposure_bytes, outcome, now);
    // A Vivid job's directory is named in the spec once its supervisor has made it.
    let job_dir = self_supervised.then(|| bare::job_dir(&exit_journal_path));
    let warden_bin = match &shared.vivid {
        Some(monitor) if vivid => monitor.bin.clone(),
        _ => self_bin.unwrap_or_else(|| shared.warden_bin.clone()),
    };

    Ok(ItemAdmission::Launch(Box::new(FreshLaunchSpec {
        item,
        worker_id: state.worker_id,
        warden_protocol_version,
        max_warden_protocol_version: shared.negotiated_protocol_version,
        socket_path,
        exit_journal_path,
        runtime,
        warden_bin,
        job_dir,
        inherit_warden_stdout: shared.inherit_warden_stdout,
        blob_dir: shared.blob_dir.clone(),
        pager_sock: shared.pager_sock.clone(),
        correlation_id,
        reply_writer: Arc::clone(writer),
        control,
        prestarted,
        console,
        wait_for_guest_ready: false,
        vivid_cpu_tag: effective_vivid_cpu_tag,
    })))
}
