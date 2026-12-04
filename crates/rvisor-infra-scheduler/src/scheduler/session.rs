//! Per-worker connection session loop, lease renewals, telemetry, and spawn/RPC handlers.

#[cfg(test)]
use std::io;
use std::panic::Location;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ReadyReport, stage_trace};
use rvisor_protocol::{
    AdmitDecision, CancelResponse, CancelStatus, DrainResponse, ExitReason, FRAME_MAGIC,
    FrameHeader, JoinResponse, LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm,
    ReadyOutcome, RefusalReason, SpawnAdmitReply, SpawnReadyEvent, TerminateResponse, WorkerId,
    WorkerMessage, format_worker_id, negotiate_protocol_version,
};

use crate::reservations::{ShardWatermark, TelemetryReconcileOutcome, WorkerTelemetryBatch};
use crate::table::{DEFAULT_JOIN_SHAPE_CLASS, WorkerHostMeta, WorkerRow};
use crate::wire::{
    HANDSHAKE_TIMEOUT, WorkerIo, WorkerOutbound, decode_worker_payload,
    read_worker_frame_after_magic_deadline, read_worker_payload_polling, write_worker_frame_sync,
};

use super::exit_pipeline::{
    ClosePipeline, ExitPipeline, SessionItem, claim_scheduler_exits, commit_exit, exit_to_commit,
    finish_departed_placements, placement_exit, submit_exit,
};
use super::loops::wait_until_deadline_or_stop;
use super::shared::{SchedulerShared, apply_retry_backoff};
use super::state::{ExclusionKind, JobPhase, ReplySlot, WorkerEntry};
use super::{
    EXIT_REPORT, MAX_EXIT_BATCH, SLOW_RENEWAL_PATH, TERMINATE_RESPONSE, unix_ms, unix_now_ms,
};

/// A worker frame as it waits for its session thread: its per-connection wire sequence number
/// paired with undecoded wire bytes, so that what it holds is its wire bytes and not whatever
/// those decode to.
pub(super) type QueuedFrame = (u64, FrameHeader, Vec<u8>);

pub(super) fn queued_bytes(payload: &Vec<u8>) -> usize {
    size_of::<QueuedFrame>() + payload.capacity()
}

/// The bytes of one worker's frames that wait for its session thread. The frames are in an
/// unbounded channel, which allocates as it fills; `budget` is its bound, but for one frame
/// larger than it in an empty queue.
pub(super) struct SessionBacklog {
    pub(super) budget: usize,
    pub(super) bytes: Mutex<usize>,
    pub(super) room: Condvar,
}

impl SessionBacklog {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            budget,
            bytes: Mutex::new(0),
            room: Condvar::new(),
        }
    }

    /// Counts a frame that fits the budget, or that is alone in the queue.
    pub(super) fn count(&self, bytes: &mut usize, frame: usize) -> bool {
        let room = *bytes == 0 || bytes.saturating_add(frame) <= self.budget;
        if room {
            *bytes += frame;
        }
        room
    }

    pub(super) fn try_add(&self, frame: usize) -> bool {
        self.count(
            &mut self.bytes.lock().unwrap_or_else(|e| e.into_inner()),
            frame,
        )
    }

    /// Waits for room and counts the frame; false, with nothing counted, once `go_on` is.
    pub(super) fn add(&self, frame: usize, go_on: impl Fn() -> bool) -> bool {
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        while !self.count(&mut bytes, frame) {
            if !go_on() {
                return false;
            }
            bytes = self
                .room
                .wait_timeout(bytes, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    pub(super) fn remove(&self, frame: usize) {
        *self.bytes.lock().unwrap_or_else(|e| e.into_inner()) -= frame;
        self.room.notify_one();
    }
}

pub(super) fn next_session_frame(
    rx: &mpsc::Receiver<QueuedFrame>,
    backlog: &SessionBacklog,
) -> Option<QueuedFrame> {
    let (frame_seq, hdr, payload) = rx.recv().ok()?;
    backlog.remove(queued_bytes(&payload));
    Some((frame_seq, hdr, payload))
}

/// What one worker's reader has waited for room in a full session backlog since the last
/// renewal it read: a steadily full backlog slows the reader to the session thread's pace
/// without any one hand-off being slow.
#[derive(Default)]
pub(super) struct BacklogWait {
    pub(super) waited: Duration,
    pub(super) frames: u64,
}

impl BacklogWait {
    pub(super) fn add(&mut self, waited: Duration) {
        self.waited += waited;
        self.frames += 1;
    }

    /// At a renewal: the frames and the wait to report, if any. The sum starts again.
    pub(super) fn take(&mut self) -> Option<(u64, Duration)> {
        let Self { waited, frames } = std::mem::take(self);
        (waited >= SLOW_RENEWAL_PATH).then_some((frames, waited))
    }
}

pub(super) fn handle_worker_connection(
    mut stream: WorkerIo,
    shared: Arc<SchedulerShared>,
    handshake_deadline: Instant,
) {
    // 1. First frame after `b"RVSP"` MUST be `WorkerMessage::JoinRequest` within handshake deadline.
    let Ok((hdr, WorkerMessage::JoinRequest(join_req))) = read_worker_frame_after_magic_deadline(
        &mut stream,
        FRAME_MAGIC,
        handshake_deadline,
        &shared.stop,
    ) else {
        return;
    };

    // 2. Negotiate protocol version; reject incompatible workers cleanly without registering.
    let Some(negotiated_version) =
        negotiate_protocol_version(join_req.min_protocol_version, join_req.max_protocol_version)
    else {
        return;
    };

    // 2b. Validate tunnel_addr before registering: non-empty values must parse as a socket
    //     address with a non-unspecified IP and a non-zero port so peers can send traffic to it.
    if let Err(msg) = rvisor_infra_membership::validate_tunnel_addr(&join_req.tunnel_addr) {
        shared.diagnostics.send(format!(
            "rvisor-infra-scheduler: refusing worker join (identity={:?}): {msg}",
            join_req.identity
        ));
        return;
    }

    // 3. Check shutdown & assign unique non-zero WorkerId + strictly monotonic LeaseTerm
    //    WITHOUT publishing to `state.workers` or evicting any older connection yet.
    let (worker_id, lease_term, lease_expires_at) = {
        let mut state = shared.lock_state();
        if state.shutdown || shared.is_shutdown() {
            return;
        }
        let wid = if !join_req.identity.is_empty() {
            if let Some(&existing_wid) = state.identity_to_worker_id.get(&join_req.identity) {
                existing_wid
            } else {
                let fresh = shared.next_worker_id.fetch_add(1, Ordering::Relaxed);
                state.prune_inactive_identities_if_needed();
                state
                    .identity_to_worker_id
                    .insert(join_req.identity.clone(), fresh);
                fresh
            }
        } else {
            shared.next_worker_id.fetch_add(1, Ordering::Relaxed)
        };
        let lt = LeaseTerm(shared.next_lease_term.fetch_add(1, Ordering::Relaxed));
        let Some(expires_at) =
            Instant::now().checked_add(Duration::from_millis(shared.lease_duration_ms))
        else {
            return;
        };
        (wid, lt, expires_at)
    };

    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: negotiated_version,
        worker_id,
        lease_term,
        lease_duration_ms: shared.lease_duration_ms,
        fence_margin_ms: shared.fence_margin_ms,
        tunnel_key: shared.tunnel_key,
        telemetry_interval_ms: shared.telemetry_interval_ms,
    });

    // 5. Write `JoinResponse` directly BEFORE inserting into `state.workers` or evicting
    //    any existing worker connection. If the write fails, neither `state.workers` nor
    //    the log directory is touched.
    if write_worker_frame_sync(
        &mut stream,
        negotiated_version,
        &join_resp,
        hdr.correlation_id,
        HANDSHAKE_TIMEOUT,
    )
    .is_err()
    {
        return;
    }

    let Ok((mut read_half, write_half)) = stream.into_split() else {
        return;
    };
    let Ok((outbound, writer_handle)) = WorkerOutbound::spawn_io_with_diagnostics(
        write_half,
        negotiated_version,
        Some(shared.diagnostics.clone()),
    ) else {
        return;
    };

    // 6. Atomically insert into `state.workers` ONLY if no newer `LeaseTerm` beat us,
    //    computing live reserved usage INSIDE the mutex right at insertion time.
    let (committed, initial_summary, superseded) = {
        let mut state = shared.lock_state();
        if state.shutdown || shared.is_shutdown() {
            (false, None, None)
        } else if state
            .workers
            .get(&worker_id)
            .is_some_and(|existing| existing.lease_term >= lease_term)
        {
            // Stale out-of-order concurrent join: reject without displacing newer session.
            (false, None, None)
        } else {
            let prev_meta = state
                .workers
                .get(&worker_id)
                .map(|w| (w.shape_class, w.locality));
            let shape_class = prev_meta.map_or(DEFAULT_JOIN_SHAPE_CLASS, |(sc, _)| sc);
            let locality = prev_meta
                .map(|(_, loc)| loc)
                .or_else(|| state.worker_table.locality_of(worker_id))
                .unwrap_or_default();
            let row = WorkerRow::from_probe(
                worker_id,
                lease_term,
                shape_class,
                locality,
                &join_req.probe,
            );
            let host_meta = WorkerHostMeta::from_probe(&join_req.probe, lease_expires_at);
            state.worker_table.upsert(row, host_meta);
            state.worker_table.set_worker_gpu_classes(
                worker_id,
                join_req.probe.gpu_count,
                &join_req.probe.gpu_classes,
            );
            state.reservations.advance_lease_term(worker_id, lease_term);
            let now = Instant::now();
            state.session_leases.retain(|_, at| now < *at);
            state.extend_session_lease(worker_id, lease_term, lease_expires_at);

            let entry = WorkerEntry {
                worker_id,
                identity: join_req.identity,
                listen_addr: join_req.listen_addr,
                tunnel_addr: join_req.tunnel_addr,
                probe: join_req.probe,
                shape_class,
                locality,
                lease_term,
                lease_expires_at,
                lease_reap_signaled: false,
                draining: false,
                last_renew_frame_seq: 0,
                outbound: Arc::clone(&outbound),
            };
            let summary = entry.to_summary(&state.worker_table, &state.reservations);
            let latest = state.latest_session.entry(worker_id).or_insert(lease_term);
            *latest = (*latest).max(lease_term);
            let superseded = if let Some(old) = state.workers.insert(worker_id, entry) {
                let rpcs = state.drain_rpcs_for_session(worker_id, old.lease_term);
                Some((old.outbound, rpcs))
            } else {
                None
            };
            shared.lease_cv.notify_one();
            (true, Some(summary), superseded)
        }
    };

    if !committed {
        outbound.shutdown();
        let _ = writer_handle.join();
        return;
    }

    if let Some((old_outbound, old_rpcs)) = superseded {
        old_outbound.shutdown();
        old_rpcs.notify_all();
    }

    if let Some(summary) = initial_summary {
        let _ = shared.log.register_worker(summary);
    }

    // Wake placement loop immediately so queued pending creates place onto this worker
    // in microseconds (never waiting for periodic telemetry).
    shared.placement_cv.notify_all();

    // 7. Persistent reader loop: renewals are answered here, every other frame goes in order to a
    //    session thread, so a renewal never waits behind the log appends those frames cause.
    let (tx, rx) = mpsc::channel::<QueuedFrame>();
    let backlog = Arc::new(SessionBacklog::new(shared.session_backlog_bytes));
    let session = {
        let shared = Arc::clone(&shared);
        let outbound = Arc::clone(&outbound);
        let backlog = Arc::clone(&backlog);
        thread::Builder::new()
            .name("rvisor-sched-session".into())
            .spawn(move || {
                let pipeline = ExitPipeline::default();
                let serial = shared.serial_exits.load(Ordering::Acquire);
                thread::scope(|scope| {
                    let finish = || {
                        let _close = ClosePipeline(&pipeline);
                        // Wake an idle reader too if waiting or finishing panics.
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            pipeline.finish(&shared, &outbound, worker_id, lease_term);
                        }));
                        if let Err(panic) = result {
                            outbound.shutdown();
                            let queued = {
                                let mut state = pipeline.state.lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                state.closed = true;
                                std::mem::take(&mut state.queued)
                            };
                            drop(queued);
                            std::panic::resume_unwind(panic);
                        }
                    };
                    let start = || {
                        thread::Builder::new()
                            .name("rvisor-sched-exit".into())
                            .spawn_scoped(scope, finish)
                    };
                    #[cfg(test)]
                    let start = || {
                        if shared.fail_finisher_start {
                            Err(io::Error::other("injected thread creation failure"))
                        } else {
                            start()
                        }
                    };
                    if let Err(err) = start() {
                        shared.diagnostics.send(format!(
                            "rvisor-infra-scheduler: cannot start exit finisher for worker {worker_id}: {err}"
                        ));
                        outbound.shutdown();
                        return;
                    }
                    let _close = ClosePipeline(&pipeline);
                    while pipeline.until(&shared, |s| s.outstanding < MAX_EXIT_BATCH)
                        && let Some((frame_seq, hdr, payload)) = next_session_frame(&rx, &backlog)
                    {
                        if !matches!(hdr.msg_type, EXIT_REPORT | TERMINATE_RESPONSE)
                            && !pipeline.until(&shared, |s| s.outstanding == 0)
                        {
                            break;
                        }
                        let corr = hdr.correlation_id;
                        #[cfg(test)]
                        if let Some(hook) = &shared.before_session_decode {
                            hook(corr);
                        }
                        let Ok(msg) = decode_worker_payload(&hdr, &payload) else {
                            continue;
                        };
                        drop(payload);
                        match msg {
                            WorkerMessage::ExitReport(report) => {
                                if report.record.worker_id != worker_id {
                                    continue;
                                }
                                let id = report.record.job_id;
                                let mut state = shared.after_exit(shared.lock_state(), id);
                                if state.exits_in_flight.contains(&id) {
                                    break;
                                }
                                let flight = submit_exit(&shared, &mut state, id);
                                drop(state);
                                if let Some((rec, result)) = exit_to_commit(&flight, report) {
                                    let write = flight.write(rec, result);
                                    if !pipeline.push(SessionItem::Exit(corr, rec, write, flight)) {
                                        break;
                                    }
                                    if (rec.reason == ExitReason::Moved || serial)
                                        && !pipeline.until(&shared, |s| s.outstanding == 0)
                                    {
                                        break;
                                    }
                                }
                            }
                            WorkerMessage::TerminateResponse(resp) => {
                                if !pipeline.push(SessionItem::Reply(corr, resp)) {
                                    handle_terminate_response(
                                        &shared, worker_id, lease_term, corr, resp,
                                    );
                                }
                            }
                            msg => handle_worker_message(
                                &shared,
                                worker_id,
                                lease_term,
                                corr,
                                frame_seq,
                                msg,
                            ),
                        }
                    }
                });
            })
    };
    let session = session.ok();
    let budget = backlog.budget;
    let mut backlog_wait = BacklogWait::default();
    let mut frame_seq: u64 = 0;
    while let Some(session) = &session
        && !shared.is_shutdown()
    {
        let Ok(Some((hdr, payload))) = read_worker_payload_polling(&mut read_half, &shared.stop)
        else {
            break;
        };
        // Decoded here too, so a frame that does not decode ends the connection as it arrives.
        let Ok(msg) = decode_worker_payload(&hdr, &payload) else {
            break;
        };
        frame_seq = frame_seq.saturating_add(1);
        if let WorkerMessage::LeaseRenewRequest(req) = msg {
            let corr = hdr.correlation_id;
            handle_lease_renew_request(
                &shared, worker_id, lease_term, frame_seq, &outbound, corr, req,
            );
            if let Some((frames, waited)) = backlog_wait.take() {
                shared.diagnostics.send(format!(
                    "rvisor-infra-scheduler: worker {worker_id}: a lease renewal was read after {frames} frames ahead of it waited {waited:?} in all for room in its full session backlog of {budget} bytes"
                ));
            }
            continue;
        }
        drop(msg);
        // A full backlog stops this thread, and no other reads this worker's renewals.
        let frame = queued_bytes(&payload);
        let full_since = (!backlog.try_add(frame)).then(Instant::now);
        if full_since.is_some() {
            #[cfg(test)]
            if let (Some(started), Some(full_since)) = (&shared.stall_started, full_since) {
                let _ = started.send(full_since);
            }
            let session_runs = || !shared.is_shutdown() && !session.is_finished();
            if !backlog.add(frame, session_runs) {
                break;
            }
        }
        if tx.send((frame_seq, hdr, payload)).is_err() {
            break;
        }
        if let Some(full_since) = full_since {
            let waited = full_since.elapsed();
            backlog_wait.add(waited);
            if waited >= SLOW_RENEWAL_PATH {
                shared.diagnostics.send(format!(
                    "rvisor-infra-scheduler: worker {worker_id}: handing a frame to its full session backlog of {budget} bytes took {waited:?}; no lease renewal was read meanwhile"
                ));
            }
        }
    }

    // Stop placing on this session before its queued frames drain; their RPC waiters fail after.
    let retired = retire_worker_session(&shared, worker_id, lease_term);
    if retired.is_some() && !shared.is_shutdown() {
        let _ = shared.log.unregister_worker(worker_id);
    }
    outbound.shutdown();
    drop(tx);
    let session = session.map(JoinHandle::join);
    let _ = writer_handle.join();
    cleanup_worker_disconnect(&shared, worker_id, lease_term);
    // Armed at the lease as last renewed, once the queued frames (exit reports among them) have
    // been handled, so every placement on this session still reaches a terminal record.
    if let Some(lease_expires_at) = retired
        && !shared.is_shutdown()
    {
        arm_departure_sweep(&shared, worker_id, lease_term, lease_expires_at);
    }
    if let Some(Err(panic)) = session {
        std::panic::resume_unwind(panic);
    }
}

/// Removes `(worker_id, lease_term)` from the worker set if it is still the current session,
/// returning when that session's lease ends (renewals included); `None` if it was not current.
pub(super) fn retire_worker_session(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
) -> Option<Instant> {
    let mut state = shared.lock_state();
    if state
        .workers
        .get(&worker_id)
        .is_some_and(|w| w.lease_term == lease_term)
    {
        state.worker_table.remove(worker_id);
        state.workers.remove(&worker_id).map(|w| w.lease_expires_at)
    } else {
        None
    }
}

/// Once the session's lease has lapsed, the worker has fenced itself: end its placements,
/// unless a later session has joined since (it keeps them, and its own lapse sweeps them).
pub(super) fn arm_departure_sweep(
    shared: &Arc<SchedulerShared>,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    lease_expires_at: Instant,
) {
    let scheduler = Arc::clone(shared);
    let sweep = move || {
        wait_until_deadline_or_stop(lease_expires_at, &scheduler.stop);
        let later_session = scheduler
            .lock_state()
            .latest_session
            .get(&worker_id)
            .is_some_and(|&t| t > lease_term);
        if !later_session && !scheduler.is_shutdown() {
            finish_departed_placements(&scheduler, worker_id, lease_term);
        }
    };
    if let Err(err) = thread::Builder::new()
        .name("departure-sweep".into())
        .spawn(sweep)
    {
        shared.diagnostics.send(format!(
            "rvisor-infra-scheduler: cannot arm departure sweep for worker {}: {err}",
            format_worker_id(worker_id)
        ));
    }
}

pub(super) fn handle_worker_message(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    corr: u64,
    frame_seq: u64,
    msg: WorkerMessage,
) {
    match msg {
        WorkerMessage::SpawnAdmitReply(reply) => {
            handle_spawn_admit_reply(shared, worker_id, lease_term, reply);
        }
        WorkerMessage::SpawnReadyEvent(ev) => {
            handle_spawn_ready_event(shared, worker_id, lease_term, ev);
        }
        WorkerMessage::CancelResponse(resp) => {
            handle_cancel_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::DrainResponse(resp) => {
            handle_drain_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::TerminateResponse(resp) => {
            handle_terminate_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::TelemetryBatch(tb)
            if tb.worker_id == worker_id && tb.lease_term == lease_term =>
        {
            let batch = WorkerTelemetryBatch {
                worker_id,
                lease_term,
                telemetry_seq: 0,
                observed_at_ms: unix_now_ms(),
                free_cpu_millis: tb.free_cpu_millis,
                free_memory_mib: tb.free_memory_mib,
                active_jobs: tb.active_jobs,
                draining: tb.draining,
                reclaim_notice_ms: if tb.reclaim_notice_received {
                    u32::try_from(tb.reclaim_deadline_ms).unwrap_or(u32::MAX)
                } else {
                    0
                },
                shard_watermarks: tb
                    .watermarks
                    .into_iter()
                    .map(|w| ShardWatermark {
                        shard_id: w.shard_id,
                        last_applied_sequence: w.last_applied_sequence,
                    })
                    .collect(),
            };
            let _ = apply_telemetry_internal(shared, batch, tb.pending_exits, Some(frame_seq));
        }
        _ => {
            // Ignore unexpected message directions on an established worker session.
        }
    }
}

pub(super) fn apply_telemetry_internal(
    shared: &SchedulerShared,
    batch: WorkerTelemetryBatch,
    pending_exits_count: u32,
    frame_seq: Option<u64>,
) -> TelemetryReconcileOutcome {
    let (outcome, updated_summary, stale_exits) = {
        let reconcile_prior = batch.active_jobs == 0 && pending_exits_count == 0;
        let mut state = if reconcile_prior {
            shared.after_worker_exits(batch.worker_id, |term| term < batch.lease_term)
        } else {
            shared.lock_state()
        };
        if state.shutdown {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        }
        let Some(current_lt) = state.workers.get(&batch.worker_id).map(|w| w.lease_term) else {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        };
        let outcome = state.reservations.reconcile_telemetry(&batch, current_lt);
        if matches!(outcome, TelemetryReconcileOutcome::Applied { .. }) {
            let effective_draining = if let Some(w) = state.workers.get_mut(&batch.worker_id) {
                if frame_seq.is_some_and(|seq| seq < w.last_renew_frame_seq) {
                    w.draining
                } else {
                    w.draining = batch.draining;
                    batch.draining
                }
            } else {
                batch.draining
            };
            state.worker_table.apply_telemetry_snapshot(
                batch.worker_id,
                batch.observed_at_ms,
                batch.free_cpu_millis,
                batch.free_memory_mib,
                batch.active_jobs,
                effective_draining,
                batch.reclaim_notice_ms,
            );

            // Clear transient `NoCapacity` exclusions early when fresh telemetry shows
            // sufficient free capacity for the job (`Issue #521`). Never clear `InvalidSpec`.
            if !effective_draining {
                let (free_cpu, free_mem, _) = state.reservations.apply_to_capacity(
                    batch.worker_id,
                    batch.free_cpu_millis,
                    batch.free_memory_mib,
                    batch.active_jobs,
                );
                for job in state.jobs.values_mut() {
                    if job.phase != JobPhase::Pending || job.exiting {
                        continue;
                    }
                    if job
                        .excluded_workers
                        .get(&batch.worker_id)
                        .is_some_and(|e| e.kind == ExclusionKind::NoCapacity)
                        && free_cpu >= job.request.cpu_millis
                        && free_mem >= job.request.memory_mib
                    {
                        job.excluded_workers.remove(&batch.worker_id);
                        job.all_excluded_since = None;
                    }
                }
            }

            // Reconcile prior-term placements when a rejoined worker reports zero active jobs
            // and zero pending exits (e.g. lost journal after restart, `Issue #520`).
            let mut exits = Vec::new();
            if reconcile_prior {
                for (&job_id, job) in state.jobs.iter_mut() {
                    if job.exiting {
                        continue;
                    }
                    let Some(a) = job.active_placement.as_ref() else {
                        continue;
                    };
                    if a.worker_id == batch.worker_id
                        && a.lease_term < batch.lease_term
                        && !a.committing
                    {
                        let reason = if a.ready {
                            ExitReason::Killed
                        } else {
                            ExitReason::Failed
                        };
                        let rec = placement_exit(job_id, a, reason);
                        let msg = (reason == ExitReason::Failed).then(|| {
                            format!(
                                "worker {} rejoined under lease {} with zero active jobs",
                                format_worker_id(batch.worker_id),
                                batch.lease_term.0
                            )
                        });
                        job.exiting = true;
                        exits.push((rec, msg));
                    }
                }
            }

            let summary = state.worker_summary(batch.worker_id);
            shared.placement_cv.notify_all();
            (
                outcome,
                summary,
                claim_scheduler_exits(shared, &mut state, exits),
            )
        } else {
            (outcome, None, Vec::new())
        }
    };
    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    for (flight, rec, msg) in stale_exits {
        commit_exit(flight, rec, msg, false);
    }
    outcome
}

/// Renews only the live lease of this session's current term, and never one that has lapsed here.
///
/// The worker counts its new lease from the moment it sent this request and fences
/// `fence_margin_ms` before it ends; the scheduler counts from the later moment it handles the
/// request and frees the lease only after the full `lease_duration_ms`, so the scheduler's view
/// always ends after the worker has fenced, never before.
pub(super) fn handle_lease_renew_request(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    frame_seq: u64,
    outbound: &WorkerOutbound,
    correlation_id: u64,
    req: LeaseRenewRequest,
) {
    let asked = Instant::now();
    #[cfg(test)]
    if let Some(started) = &shared.stall_started {
        let _ = started.send(asked);
    }
    let slow_wait;
    let renewed = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let waited = now.duration_since(asked);
        slow_wait = (waited >= SLOW_RENEWAL_PATH).then(|| {
            let (since, site) = state.taken;
            (waited, now.duration_since(since), site)
        });
        state.taken = (now, Location::caller());
        let expires_at = now.checked_add(Duration::from_millis(shared.lease_duration_ms));
        let worker = state.workers.get_mut(&worker_id).filter(|w| {
            req.worker_id == worker_id
                && req.current_lease_term == lease_term
                && w.lease_term == lease_term
                && !w.lease_reap_signaled
                && now < w.lease_expires_at
        });
        match (worker, expires_at) {
            (Some(worker), Some(expires_at)) => {
                worker.lease_expires_at = expires_at;
                worker.last_renew_frame_seq = frame_seq;
                let draining_changed = worker.draining != req.draining;
                worker.draining = req.draining;
                state
                    .worker_table
                    .set_lease_expires_at(worker_id, expires_at);
                state.extend_session_lease(worker_id, lease_term, expires_at);
                if draining_changed {
                    state.worker_table.set_draining(worker_id, req.draining);
                    if !req.draining {
                        shared.placement_cv.notify_all();
                    }
                }
                Some(
                    draining_changed
                        .then(|| state.worker_summary(worker_id))
                        .flatten(),
                )
            }
            _ => None,
        }
    };
    let reply = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
        worker_id: req.worker_id,
        lease_term,
        lease_duration_ms: shared.lease_duration_ms,
        fence_margin_ms: shared.fence_margin_ms,
        accepted: renewed.is_some(),
    });
    let _ = outbound.enqueue_urgent(&reply, correlation_id);
    if let Some((waited, age, site)) = slow_wait {
        shared.diagnostics.send(format!(
            "rvisor-infra-scheduler: worker {worker_id}: a lease renewal waited {waited:?} for the scheduler's state; its last recorded acquisition was {age:?} earlier at {site}"
        ));
    }
    if let Some(Some(summary)) = renewed {
        let _ = shared.log.register_worker(summary);
    }
}

pub(super) fn cleanup_worker_disconnect(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
) {
    // Always fail pending RPCs bound to THIS `(worker_id, lease_term)` session,
    // even if a newer re-join has already superseded `state.workers[worker_id]`.
    let rpcs = shared
        .lock_state()
        .drain_rpcs_for_session(worker_id, lease_term);
    rpcs.notify_all();
}

pub(super) fn handle_spawn_admit_reply(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    reply: SpawnAdmitReply,
) {
    let mut updated_summary: Option<WorkerSummary> = None;
    let mut stale_leader_ctx: Option<(LeaderTerm, u64)> = None;
    let mut refused_for_good = None;

    {
        let mut state = shared.after_exit(shared.lock_state(), reply.job_id);
        if state.shutdown {
            return;
        }
        let others: Vec<WorkerId> = match reply.decision {
            AdmitDecision::Refused(RefusalReason::InvalidSpec) => state
                .workers
                .keys()
                .copied()
                .filter(|&w| w != worker_id)
                .collect(),
            _ => Vec::new(),
        };
        let Some(job) = state.jobs.get_mut(&reply.job_id) else {
            return;
        };
        if job.request.request_id != reply.request_id {
            return;
        }
        let matches = job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == reply.attempt
                && !a.committing
        });
        if !matches {
            return;
        }

        match reply.decision {
            AdmitDecision::Admitted => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                }
                job.all_excluded_since = None;
                job.excluded_workers.clear();
            }
            // No worker will start it: every live worker has refused its spec (a worker also
            // says `InvalidSpec` for a local read error), or the worker tombstoned the placement
            // (expired request, cancelled, or terminated before spawn arrived — issue #522).
            AdmitDecision::Refused(reason)
                if (reason == RefusalReason::InvalidSpec
                    && others.iter().all(|w| {
                        job.excluded_workers
                            .get(w)
                            .is_some_and(|e| e.kind == ExclusionKind::InvalidSpec)
                    }))
                    || reason == RefusalReason::Tombstoned =>
            {
                if !job.exiting
                    && let Some(a) = job
                        .active_placement
                        .as_ref()
                        .filter(|a| !a.admitted && !a.ready)
                {
                    let exit_reason = if reason == RefusalReason::Tombstoned
                        && job.request.deadline_unix_ms > unix_ms()
                    {
                        ExitReason::Killed
                    } else {
                        ExitReason::Failed
                    };
                    let rec = placement_exit(reply.job_id, a, exit_reason);
                    job.exiting = true;
                    refused_for_good =
                        Some((submit_exit(shared, &mut state, rec.job_id), rec, reason));
                }
            }
            AdmitDecision::Refused(reason) => {
                // Safe re-placement invariant: NEVER re-place an already-admitted or
                // ready job on a duplicate/buggy Refused frame!
                if job.exiting
                    || job
                        .active_placement
                        .as_ref()
                        .is_some_and(|a| a.admitted || a.ready)
                {
                    return;
                }

                let active = job.active_placement.take().expect("checked above");
                let create_log_index = job.create_log_index;
                job.phase = JobPhase::Pending;

                if reason != RefusalReason::StaleLeaderTerm {
                    job.retry_after = None;
                }

                let excl_kind = match reason {
                    RefusalReason::NoCapacity => Some(ExclusionKind::NoCapacity),
                    RefusalReason::InvalidSpec => Some(ExclusionKind::InvalidSpec),
                    RefusalReason::StaleLeaderTerm => None,
                    RefusalReason::Draining
                    | RefusalReason::StaleLeaseTerm
                    | RefusalReason::Tombstoned
                    | RefusalReason::UnsupportedBuild => Some(ExclusionKind::Transient),
                };
                if let Some(kind) = excl_kind {
                    state.exclude_worker_for_job(reply.job_id, worker_id, kind, Instant::now());
                }

                // Release capacity regardless of whether the worker rejoined with a
                // newer lease_term (live usage carried over on re-join).
                if active.reserved {
                    updated_summary = state.release_active_reservation(
                        worker_id,
                        active.reservation_seq,
                        reply.job_id,
                    );
                }

                // Only apply session-specific draining/expiry flags if `lease_term` still matches.
                let mut session_matched = false;
                if let Some(worker) = state
                    .workers
                    .get_mut(&worker_id)
                    .filter(|w| w.lease_term == lease_term)
                {
                    if reason == RefusalReason::Draining {
                        worker.draining = true;
                        session_matched = true;
                    }
                    if reason == RefusalReason::StaleLeaseTerm {
                        worker.lease_expires_at = Instant::now();
                        session_matched = true;
                    }
                }
                if session_matched {
                    if reason == RefusalReason::Draining {
                        state.worker_table.set_draining(worker_id, true);
                    }
                    if reason == RefusalReason::StaleLeaseTerm {
                        state
                            .worker_table
                            .set_lease_expires_at(worker_id, Instant::now());
                    }
                    updated_summary = state.worker_summary(worker_id);
                }

                if reason == RefusalReason::StaleLeaderTerm {
                    // Defer re-enqueue until `log.ping()` refreshes `leader_term` so we
                    // never amplify WAL placements against a worker ahead of the log term.
                    stale_leader_ctx = Some((active.leader_term, create_log_index));
                } else {
                    state.enqueue_pending_front(reply.job_id);
                    shared.placement_cv.notify_all();
                }
                shared.commit_cv.notify_all();
            }
        }
    }

    if let Some((flight, rec, reason)) = refused_for_good {
        let msg = format!(
            "worker {} refused the spawn: {reason:?}",
            format_worker_id(worker_id)
        );
        commit_exit(flight, rec, Some(msg), false);
        return;
    }

    if let Some((refused_leader_term, create_log_index)) = stale_leader_ctx {
        let ping_res = shared.log.ping();
        let mut state = shared.lock_state();
        if state.shutdown {
            return;
        }
        let mut advanced_term = false;
        if let Ok((_, log_term, _)) = ping_res {
            state.leader_term = log_term;
            advanced_term = log_term > refused_leader_term;
        }
        if let Some(job) = state.jobs.get_mut(&reply.job_id)
            && job.create_log_index == create_log_index
            && job.phase == JobPhase::Pending
        {
            if advanced_term {
                job.retry_after = None;
                state.enqueue_pending_front(reply.job_id);
            } else {
                // Log did not advance past the term the worker rejected; exclude this
                // worker and apply backoff so we do not loop committing WAL records.
                apply_retry_backoff(job);
                state.exclude_worker_for_job(
                    reply.job_id,
                    worker_id,
                    ExclusionKind::Transient,
                    Instant::now(),
                );
                state.enqueue_pending_back(reply.job_id);
            }
            shared.placement_cv.notify_all();
        }
    }

    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
}

pub(super) fn handle_spawn_ready_event(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    ev: SpawnReadyEvent,
) {
    let (report, updated_summary) = {
        let mut state = shared.lock_state();
        if state.shutdown {
            return;
        }
        let Some(job) = state.jobs.get_mut(&ev.job_id) else {
            return;
        };
        if job.request.request_id != ev.request_id {
            return;
        }
        let matches = job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == ev.attempt
                && a.epoch == ev.epoch
                && !a.committing
        });
        if !matches {
            // Ignore stale readiness events from superseded attempts, epochs, or leases.
            return;
        }

        match ev.outcome {
            ReadyOutcome::Ready { control_endpoint } => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                    active.ready = true;
                    active.control_endpoint = Some(control_endpoint.clone());
                }
                job.all_excluded_since = None;
                job.excluded_workers.clear();
                (
                    ReadyReport {
                        job_id: ev.job_id,
                        attempt: ev.attempt,
                        epoch: ev.epoch,
                        ready: true,
                        control_endpoint,
                        error_code: 0,
                        error_message: String::new(),
                    },
                    None,
                )
            }
            ReadyOutcome::Failed { code, message } => {
                let release_res = job.active_placement.as_mut().and_then(|active| {
                    if active.reserved {
                        active.reserved = false;
                        Some(active.reservation_seq)
                    } else {
                        None
                    }
                });
                let summary = release_res.and_then(|res_seq| {
                    state.release_active_reservation(worker_id, res_seq, ev.job_id)
                });
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                (
                    ReadyReport {
                        job_id: ev.job_id,
                        attempt: ev.attempt,
                        epoch: ev.epoch,
                        ready: false,
                        control_endpoint: String::new(),
                        error_code: code,
                        error_message: message,
                    },
                    summary,
                )
            }
        }
    };

    let (job_id, ready) = (report.job_id, report.ready);
    if shared.log.report_ready(report).is_ok() && ready {
        stage_trace::emit("ready_committed", job_id);
    }
    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
}

pub(super) fn handle_cancel_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: CancelResponse,
) {
    let slots: Vec<Arc<ReplySlot<CancelStatus>>> = {
        let state = shared.lock_state();
        if let Some(pending) = state
            .pending_cancels
            .get(&(worker_id, lease_term, correlation_id))
            && pending.request_id == resp.request_id
            && pending.attempt == resp.attempt
        {
            vec![Arc::clone(&pending.slot)]
        } else {
            // Fallback for mocks that do not echo correlation_id: match strictly on
            // `(worker_id, lease_term, request_id, attempt)`.
            state
                .pending_cancels
                .iter()
                .filter(|((wid, lt, _), pending)| {
                    *wid == worker_id
                        && *lt == lease_term
                        && pending.request_id == resp.request_id
                        && pending.attempt == resp.attempt
                })
                .map(|(_, pending)| Arc::clone(&pending.slot))
                .collect()
        }
    };
    for slot in slots {
        slot.deliver(resp.status);
    }
}

pub(super) fn handle_drain_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: DrainResponse,
) {
    let (slot, summary) = {
        let mut state = shared.lock_state();
        let summary = if resp.accepted {
            let matched = state
                .workers
                .get_mut(&worker_id)
                .filter(|w| w.lease_term == lease_term)
                .map(|w| {
                    w.draining = true;
                })
                .is_some();
            if matched {
                state.worker_table.set_draining(worker_id, true);
                state.worker_summary(worker_id)
            } else {
                None
            }
        } else {
            None
        };
        let slot = state
            .pending_drains
            .get(&(worker_id, lease_term, correlation_id))
            .cloned();
        (slot, summary)
    };
    if let Some(summary) = summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}

pub(super) fn handle_terminate_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: TerminateResponse,
) {
    let slot = {
        let state = shared.lock_state();
        state
            .pending_terminates
            .get(&(worker_id, lease_term, correlation_id))
            .cloned()
    };
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}
