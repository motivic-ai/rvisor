//! Per-worker connection session loop, lease renewals, telemetry, and spawn/RPC handlers.

mod handlers;
mod telemetry;

#[cfg(test)]
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitReason, FRAME_MAGIC, FrameHeader, JoinResponse, LeaseTerm, WorkerId, WorkerMessage,
    format_worker_id, negotiate_protocol_version,
};

use crate::table::{DEFAULT_JOIN_SHAPE_CLASS, WorkerHostMeta, WorkerRow};
use crate::wire::{
    HANDSHAKE_TIMEOUT, WorkerIo, WorkerOutbound, decode_worker_payload,
    read_worker_frame_after_magic_deadline, read_worker_payload_polling, write_worker_frame_sync,
};

use super::exit_pipeline::{
    ClosePipeline, ExitPipeline, SessionItem, exit_to_commit, finish_departed_placements,
    submit_exit,
};
use super::loops::wait_until_deadline_or_stop;
use super::shared::SchedulerShared;
use super::state::WorkerEntry;
use super::{EXIT_REPORT, MAX_EXIT_BATCH, SLOW_RENEWAL_PATH, TERMINATE_RESPONSE};

#[cfg(test)]
#[allow(unused_imports)]
pub(super) use handlers::{
    handle_cancel_response, handle_drain_response, handle_spawn_admit_reply,
    handle_spawn_ready_event,
};
pub(super) use handlers::{handle_terminate_response, handle_worker_message};
pub(super) use telemetry::{apply_telemetry_internal, handle_lease_renew_request};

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
    peer_spiffe_uri: Option<String>,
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
            state
                .worker_table
                .set_worker_gpu_topology(worker_id, join_req.probe.gpu_topology);
            state.worker_table.set_worker_vivid_view(
                worker_id,
                join_req.probe.vivid_machine_view_digest,
                &join_req.probe.vivid_cpu_tags,
            );
            state.reservations.advance_lease_term(worker_id, lease_term);
            let now = Instant::now();
            state.session_leases.retain(|_, at| now < *at);
            state.extend_session_lease(worker_id, lease_term, lease_expires_at);

            let entry = WorkerEntry {
                worker_id,
                identity: join_req.identity,
                spiffe_uri: peer_spiffe_uri.unwrap_or_default(),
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
