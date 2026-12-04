//! Cancel, terminate, console attach/read, drain, self-fence, and lease-renew handlers.

use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, CancelRequest, CancelResponse, CancelStatus, ConsoleAttachRequest,
    ConsoleAttachResponse, ConsoleReadRequest, ConsoleReadResponse, ConsoleStatus, DrainRequest,
    DrainResponse, ExitReason, JobId, LeaseRenewResponse, MaintenanceNoticeRequest,
    MaintenanceNoticeResponse, MaintenanceNoticeStatus, PROTOCOL_VERSION, PlacementEpoch,
    TerminateRequest, TerminateResponse, TerminateStatus, WorkerMessage,
};

use crate::console::RING_BYTES;
use crate::journal::now_unix_ms;
use crate::supervisor::{MaintenanceDelivery, SandboxControl, TerminateDelivery};
use crate::wire::FrameWriter;

use super::REWRITTEN_EXIT_ACK_WAIT;
use super::inbound::ConnectionReader;
use super::runtime_io;
use super::shared::WorkerShared;
use super::state::RequestOutcome;

pub(super) fn handle_cancel_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: CancelRequest,
) -> io::Result<()> {
    let status = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (req.request_id, req.attempt);
        let now = Instant::now();
        let now_ms = now_unix_ms();
        state.prune_expired_entries(now_ms);

        if state.self_fenced
            || req.lease_term != state.lease_term
            || state.lease_expired(now)
            || req.leader_term < state.highest_leader_term
        {
            // Do not mutate leader term or record a tombstone for a stale cancel.
            match state.request_index.get(&key) {
                Some(RequestOutcome::Exited { .. } | RequestOutcome::Failed { .. }) => {
                    CancelStatus::Exited
                }
                _ => CancelStatus::Running,
            }
        } else {
            let prev_leader_term = state.highest_leader_term;
            let leader_term_advanced = req.leader_term > prev_leader_term;
            if leader_term_advanced {
                state.highest_leader_term = req.leader_term;
            }

            match state.request_index.get(&key) {
                Some(RequestOutcome::Starting | RequestOutcome::Running { .. }) => {
                    if leader_term_advanced && let Err(err) = shared.persist_locked(&state) {
                        state.highest_leader_term = prev_leader_term;
                        return Err(err);
                    }
                    CancelStatus::Running
                }
                Some(RequestOutcome::Exited { .. } | RequestOutcome::Failed { .. }) => {
                    if leader_term_advanced && let Err(err) = shared.persist_locked(&state) {
                        state.highest_leader_term = prev_leader_term;
                        return Err(err);
                    }
                    CancelStatus::Exited
                }
                None => {
                    let prev_tombstone = state.tombstones.get(&key).copied();
                    let deadline = prev_tombstone
                        .map_or(req.deadline_unix_ms, |old| old.max(req.deadline_unix_ms));
                    let tombstone_changed = deadline > now_ms && prev_tombstone != Some(deadline);
                    if tombstone_changed {
                        state.tombstones.insert(key, deadline);
                    }
                    if (tombstone_changed || leader_term_advanced)
                        && let Err(err) = shared.persist_locked(&state)
                    {
                        state.highest_leader_term = prev_leader_term;
                        match prev_tombstone {
                            Some(old) => {
                                state.tombstones.insert(key, old);
                            }
                            None => {
                                state.tombstones.remove(&key);
                            }
                        }
                        return Err(err);
                    }
                    CancelStatus::Cancelled
                }
            }
        }
    };

    let resp = WorkerMessage::CancelResponse(CancelResponse {
        request_id: req.request_id,
        attempt: req.attempt,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
    Ok(())
}

/// An inbound `--listen` peer is unauthenticated, so its request never moves the worker's
/// leader term, and a wrong lease term is answered like an unknown job.
pub(super) fn handle_terminate_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: TerminateRequest,
    inbound: bool,
) -> io::Result<()> {
    enum Lookup {
        Immediate(TerminateStatus),
        Deliver(Arc<SandboxControl>),
    }

    let lookup = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if state.self_fenced || state.lease_expired(now) {
            Lookup::Immediate(TerminateStatus::StaleTerm)
        } else if inbound && req.lease_term != state.lease_term {
            Lookup::Immediate(TerminateStatus::NotFound)
        } else if req.lease_term != state.lease_term || req.leader_term < state.highest_leader_term
        {
            Lookup::Immediate(TerminateStatus::StaleTerm)
        } else {
            if !inbound && req.leader_term > state.highest_leader_term {
                let prev = state.highest_leader_term;
                state.highest_leader_term = req.leader_term;
                if let Err(err) = shared.persist_locked(&state) {
                    state.highest_leader_term = prev;
                    return Err(err);
                }
            }
            if let Some(entry) = state.sandboxes.get(&req.job_id) {
                if entry.record.epoch != req.epoch {
                    Lookup::Immediate(TerminateStatus::StaleTerm)
                } else {
                    Lookup::Deliver(Arc::clone(&entry.control))
                }
            } else if let Some(&exited_epoch) = state.exited_sandboxes.get(&req.job_id) {
                if exited_epoch == req.epoch {
                    Lookup::Immediate(TerminateStatus::AlreadyExited)
                } else {
                    Lookup::Immediate(TerminateStatus::StaleTerm)
                }
            } else {
                state.record_terminate_tombstone(req.job_id, req.epoch);
                Lookup::Immediate(TerminateStatus::NotFound)
            }
        }
    };

    let status = match lookup {
        Lookup::Immediate(TerminateStatus::AlreadyExited) => {
            cancel_moved_exit_in_outbox(shared, req.job_id, req.epoch, inbound)?;
            TerminateStatus::AlreadyExited
        }
        Lookup::Immediate(s) => s,
        Lookup::Deliver(control) => match control.request_terminate(req.grace_ms) {
            TerminateDelivery::Delivered => TerminateStatus::Delivered,
            TerminateDelivery::AlreadyGone => {
                cancel_moved_exit_in_outbox(shared, req.job_id, req.epoch, inbound)?;
                TerminateStatus::AlreadyExited
            }
        },
    };

    let resp = WorkerMessage::TerminateResponse(TerminateResponse {
        job_id: req.job_id,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
    Ok(())
}

/// Deliver a fenced [`MaintenanceNoticeRequest`] to the active sandbox matching
/// `(job_id, attempt, epoch)` and reply with [`WorkerMessage::MaintenanceNoticeResponse`].
pub(super) fn handle_maintenance_notice_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: MaintenanceNoticeRequest,
) {
    let control = {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .sandboxes
            .get(&req.job_id)
            .filter(|entry| entry.record.attempt == req.attempt && entry.record.epoch == req.epoch)
            .map(|entry| Arc::clone(&entry.control))
    };

    let status = match control {
        Some(control) => match control.notify_maintenance(req.notice) {
            MaintenanceDelivery::Delivered => MaintenanceNoticeStatus::Delivered,
            MaintenanceDelivery::AlreadyGone => MaintenanceNoticeStatus::NotFound,
            MaintenanceDelivery::Failed => MaintenanceNoticeStatus::Failed,
        },
        None => MaintenanceNoticeStatus::NotFound,
    };

    let resp = WorkerMessage::MaintenanceNoticeResponse(MaintenanceNoticeResponse {
        job_id: req.job_id,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
}

/// Answer a console attach and, if accepted, give the connection to the console
/// thread: from then on it carries console frames and this peer thread is done.
pub(super) fn handle_console_attach(
    shared: &WorkerShared,
    correlation_id: u64,
    req: ConsoleAttachRequest,
    authorized: bool,
    writer: &FrameWriter,
    stream: ConnectionReader,
) {
    let found = if !authorized {
        Err(ConsoleStatus::NotFound)
    } else {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.console_for(req.leader_term, req.lease_term, req.job_id, req.epoch)
    };
    let reserved = match (found, shared.consoles()) {
        (Ok(console), Some(hub)) if hub.reserve(&console) => Ok((hub, console)),
        (Ok(_), Some(_)) => Err(ConsoleStatus::Busy),
        (Ok(_), None) => Err(ConsoleStatus::NoConsole),
        (Err(status), _) => Err(status),
    };
    let reply = |status| {
        writer.send_with_version(
            PROTOCOL_VERSION,
            &WorkerMessage::ConsoleAttachResponse(ConsoleAttachResponse {
                job_id: req.job_id,
                status,
            }),
            correlation_id,
        )
    };
    match reserved {
        Ok((hub, console)) => {
            if reply(ConsoleStatus::Ok).is_ok() {
                match stream {
                    ConnectionReader::Plain(tcp) => hub.attach(&console, tcp, req.offset),
                    ConnectionReader::MtlsServer(mtls_reader) => {
                        runtime_io::relay_console_over_mtls(hub, &console, req.offset, mtls_reader);
                    }
                    ConnectionReader::MtlsClient(_) => {
                        hub.release(&console);
                    }
                }
            } else {
                hub.release(&console);
            }
        }
        Err(status) => {
            let _ = reply(status);
        }
    }
}

pub(super) fn handle_console_read(
    shared: &WorkerShared,
    correlation_id: u64,
    req: ConsoleReadRequest,
    authorized: bool,
    writer: &FrameWriter,
) {
    let found = if !authorized {
        Err(ConsoleStatus::NotFound)
    } else {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.console_for(req.leader_term, req.lease_term, req.job_id, req.epoch)
    };
    let (status, offset, data) = match found {
        Ok(console) => {
            let (offset, data) = console.read(req.offset, (req.max_len as usize).min(RING_BYTES));
            (ConsoleStatus::Ok, offset, data)
        }
        Err(status) => (status, 0, Vec::new()),
    };
    let _ = writer.send_with_version(
        PROTOCOL_VERSION,
        &WorkerMessage::ConsoleReadResponse(ConsoleReadResponse {
            job_id: req.job_id,
            status,
            offset,
            data,
        }),
        correlation_id,
    );
}

/// If a racing `Stop`/`Move` already finalized `ExitReason::Moved` into `exit_outbox`
/// for `(job_id, epoch)` and it has not yet been acknowledged by the scheduler, rewrite
/// it to `ExitReason::Killed`, persist the journal, wake the outbox flusher, and (for
/// inbound API callers on their own thread) wait for the scheduler's `ExitAck` so the
/// terminal exit is committed to the log before the caller observes `AlreadyExited`.
pub(super) fn cancel_moved_exit_in_outbox(
    shared: &WorkerShared,
    job_id: JobId,
    epoch: PlacementEpoch,
    inbound: bool,
) -> io::Result<()> {
    let wait_key = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let matching_key = state.exit_outbox.iter().find_map(|(&key, entry)| {
            (key.0 == job_id
                && key.2 == epoch
                && (entry.record.reason == ExitReason::Moved
                    || state.rewritten_exit_min_corr.contains_key(&key)))
            .then_some(key)
        });
        let Some(key) = matching_key else {
            return Ok(());
        };
        let mut needs_notify = false;
        if let Some(entry) = state.exit_outbox.get_mut(&key)
            && entry.record.reason == ExitReason::Moved
        {
            let prev = *entry;
            entry.record.reason = ExitReason::Killed;
            entry.result = BlobId::ZERO;
            let min_corr = shared.next_correlation_id();
            let prev_min_corr = state.rewritten_exit_min_corr.insert(key, min_corr);
            if let Err(err) = shared.persist_locked(&state) {
                if let Some(entry) = state.exit_outbox.get_mut(&key) {
                    *entry = prev;
                }
                match prev_min_corr {
                    Some(c) => {
                        state.rewritten_exit_min_corr.insert(key, c);
                    }
                    None => {
                        state.rewritten_exit_min_corr.remove(&key);
                    }
                }
                return Err(err);
            }
            needs_notify = true;
        }
        if needs_notify {
            drop(state);
            shared.outbox_cv.notify_all();
        }
        key
    };

    if inbound {
        let deadline = Instant::now() + REWRITTEN_EXIT_ACK_WAIT;
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.shutdown && state.exit_outbox.contains_key(&wait_key) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next_state, timeout) = shared
                .outbox_ack_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next_state;
            if timeout.timed_out() {
                break;
            }
        }
    }

    Ok(())
}

pub(super) fn handle_drain_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: DrainRequest,
) {
    let (resp, should_flush) = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let active_jobs = u32::try_from(state.sandboxes.len()).unwrap_or(u32::MAX);
        let pending_exits = u32::try_from(state.exit_outbox.len()).unwrap_or(u32::MAX);
        if req.lease_term != state.lease_term {
            (
                DrainResponse {
                    worker_id: state.worker_id,
                    active_jobs,
                    pending_exits,
                    accepted: false,
                },
                false,
            )
        } else {
            state.draining = true;
            state.drain_deadline =
                Instant::now().checked_add(Duration::from_millis(req.deadline_ms));
            (
                DrainResponse {
                    worker_id: state.worker_id,
                    active_jobs,
                    pending_exits,
                    accepted: true,
                },
                pending_exits > 0,
            )
        }
    };

    // Always send DrainResponse before waking the outbox flusher so synchronous
    // callers reading the immediate reply see DrainResponse first.
    let accepted = resp.accepted;
    let _ = writer.send(&WorkerMessage::DrainResponse(resp), correlation_id);
    if accepted {
        shared.pool.drain_and_pause();
        let _ = shared.hooks.gpu_cleanup.on_worker_drain();
    }
    if should_flush {
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.outbox_flush_gen = state.outbox_flush_gen.wrapping_add(1);
        }
        shared.outbox_cv.notify_all();
    }
}

pub(super) fn run_self_fence_cleanup(
    shared: &WorkerShared,
    live_controls: Vec<Arc<SandboxControl>>,
) {
    shared.pool.drain_and_pause();
    for control in live_controls {
        control.notify_fence_terminate();
        // The supervisor releases GPU slots after it reaps the warden.
    }
    let _ = shared.hooks.gpu_cleanup.on_worker_drain();
}

pub(super) fn run_warden_renew_loop(shared: Arc<WorkerShared>) {
    loop {
        let job = {
            let mut queue = shared
                .warden_renew_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            loop {
                if queue.shutdown {
                    return;
                }
                if let Some(job) = queue.latest.take() {
                    break job;
                }
                queue = shared
                    .warden_renew_cv
                    .wait(queue)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        if let Some(net) = &shared.net {
            net.renew(
                job.deadline
                    .unwrap_or_else(|| Instant::now() + Duration::from_millis(job.fallback_ms)),
            );
        }
        for control in job.controls {
            if shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            if control.was_force_fence_killed() {
                continue;
            }
            let _ = control.send_renew_lease_deadline(job.deadline, job.fallback_ms);
        }
    }
}

pub(super) fn handle_lease_renew_response(
    shared: &Arc<WorkerShared>,
    correlation_id: u64,
    resp: LeaseRenewResponse,
) {
    enum RenewOutcome {
        IgnoreStale,
        SelfFence(&'static str),
        Extend {
            deadline: Option<Instant>,
            fallback_ms: u64,
            controls: Vec<Arc<SandboxControl>>,
            lease_term_changed: bool,
        },
    }

    let outcome = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if resp.worker_id != state.worker_id || state.self_fenced {
            // Ignore responses addressed to a different worker or arriving
            // after self-fencing (only a fresh `join` with a higher `LeaseTerm`
            // may resume).
            RenewOutcome::IgnoreStale
        } else if let Some(idx) = state
            .pending_lease_renews
            .iter()
            .position(|(corr, _)| *corr == correlation_id)
        {
            let sent_at = state.pending_lease_renews[idx].1;
            // Prune the matched request and all older superseded retries so
            // delayed responses to earlier retries can never overwrite a newer anchor.
            state.pending_lease_renews.drain(..=idx);

            if !resp.accepted {
                RenewOutcome::SelfFence("lease renewal refused by control plane")
            } else if resp.lease_term < state.lease_term {
                RenewOutcome::IgnoreStale
            } else if resp.lease_duration_ms <= resp.fence_margin_ms {
                RenewOutcome::SelfFence("accepted lease renewal had zero fenced window")
            } else {
                let now = Instant::now();
                let lease_term_changed = resp.lease_term != state.lease_term;
                state.lease_term = resp.lease_term;
                state.lease_granted_at = sent_at;
                state.lease_duration_ms = resp.lease_duration_ms;
                state.fence_margin_ms = resp.fence_margin_ms;
                state.last_renew_sent_at = None;

                let fallback_ms = state.remaining_fenced_lease_ms(now);
                if fallback_ms == 0 {
                    RenewOutcome::SelfFence("lease renewal response arrived past monotonic fence")
                } else {
                    let deadline = state.fenced_lease_deadline();
                    let controls = state
                        .sandboxes
                        .values()
                        .map(|e| Arc::clone(&e.control))
                        .collect();
                    RenewOutcome::Extend {
                        deadline,
                        fallback_ms,
                        controls,
                        lease_term_changed,
                    }
                }
            }
        } else {
            // Never fall back to `Instant::now()` or another retry's `sent_at`
            // when `correlation_id` is unknown or already superseded.
            RenewOutcome::IgnoreStale
        }
    };

    match outcome {
        RenewOutcome::IgnoreStale => {}
        RenewOutcome::SelfFence(reason) => shared.trigger_self_fence(reason),
        RenewOutcome::Extend {
            deadline,
            fallback_ms,
            controls,
            lease_term_changed,
        } => {
            shared.notify_lease_updated();
            if lease_term_changed {
                shared.outbox_cv.notify_all();
            }
            shared.enqueue_warden_renew(deadline, fallback_ms, controls);
        }
    }
}
