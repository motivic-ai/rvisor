use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, BlobId, CancelRequest, CancelResponse, CancelStatus, DrainRequest,
    DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader, JobId, JobLimits, JoinResponse,
    LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm, PlacementEpoch, RECORD_VERSION,
    ReadyOutcome, RefusalReason, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnReadyEvent,
    TerminateRequest, TerminateResponse, TerminateStatus, WardenExecResult, WorkerExecResponse,
    WorkerMessage, is_supported_version,
};

use super::runner::{min_opt_instant, remaining_ms};
use super::{
    ActiveSandbox, Diagnostics, ExitedSandbox, FrameTotals, INITIAL_TOMBSTONE_PRUNE_THRESHOLD,
    MAX_EXITED_HISTORY, MAX_PENDING_LEASE_RENEWS, NullWorkerConfig, NullWorkerState, OutboundFrame,
    OutboxEntry, PendingReady, RenewalReason, SAMPLES_PER_REASON, StaleReason, now_unix_ms,
    optional,
};

impl NullWorkerState {
    /// Construct worker state after receiving and validating [`JoinResponse`],
    /// anchoring the monotonic lease window at `Instant::now()`.
    pub fn new(
        config: NullWorkerConfig,
        advertised_listen_addr: String,
        join_resp: &JoinResponse,
    ) -> Result<Self, String> {
        Self::new_at(config, advertised_listen_addr, join_resp, Instant::now())
    }

    /// Construct worker state after receiving and validating [`JoinResponse`],
    /// anchoring the monotonic lease window at `lease_granted_at` (for `join_start`
    /// anchoring in [`run_null_worker`] and deterministic unit tests).
    pub fn new_at(
        config: NullWorkerConfig,
        advertised_listen_addr: String,
        join_resp: &JoinResponse,
        lease_granted_at: Instant,
    ) -> Result<Self, String> {
        if !is_supported_version(join_resp.negotiated_protocol_version) {
            return Err(format!(
                "control plane negotiated unsupported protocol version {}",
                join_resp.negotiated_protocol_version
            ));
        }
        let initially_expired = join_resp.lease_duration_ms <= join_resp.fence_margin_ms;
        Ok(Self {
            config,
            advertised_listen_addr,
            negotiated_protocol_version: join_resp.negotiated_protocol_version,
            worker_id: join_resp.worker_id,
            lease_term: join_resp.lease_term,
            lease_granted_at,
            lease_duration_ms: join_resp.lease_duration_ms,
            fence_margin_ms: join_resp.fence_margin_ms,
            self_fenced: initially_expired,
            pending_lease_renews: VecDeque::new(),
            last_renew_sent_at: None,
            last_renewal: None,
            inbound_wait: Duration::ZERO,
            inbound_backlog: 0,
            sent_frames: 0,
            frames: FrameTotals::default(),
            diagnostics: Diagnostics::default(),
            highest_leader_term: LeaderTerm(0),
            draining: false,
            drain_deadline: None,
            used_cpu_millis: 0,
            used_memory_mib: 0,
            active: HashMap::new(),
            active_by_attempt: HashMap::new(),
            exited_sandboxes: HashMap::new(),
            exited_attempts: HashMap::new(),
            exited_order: VecDeque::new(),
            tombstones: HashMap::new(),
            next_tombstone_prune_at: INITIAL_TOMBSTONE_PRUNE_THRESHOLD,
            tombstone_prune_scans: 0,
            pending_ready: BinaryHeap::new(),
            ready_seq: 0,
            exit_outbox: HashMap::new(),
            exit_retry_heap: BinaryHeap::new(),
            next_worker_corr_id: 1u64 << 62,
        })
    }

    /// Wire protocol version negotiated during `join`.
    pub fn negotiated_protocol_version(&self) -> u16 {
        self.negotiated_protocol_version
    }

    /// Number of currently active sandboxes.
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Number of unacknowledged `ExitReport` entries in the outbox.
    pub fn pending_exits_count(&self) -> usize {
        self.exit_outbox.len()
    }

    /// Current highest accepted `LeaderTerm`.
    pub fn highest_leader_term(&self) -> LeaderTerm {
        self.highest_leader_term
    }

    /// Whether the worker is currently draining.
    pub fn is_draining(&self) -> bool {
        self.draining
    }

    /// Whether the worker has self-fenced due to lease expiry or renewal refusal.
    pub fn is_self_fenced(&self) -> bool {
        self.self_fenced
    }

    /// Current active `LeaseTerm`.
    pub fn lease_term(&self) -> LeaseTerm {
        self.lease_term
    }

    /// Current lease duration in milliseconds.
    pub fn lease_duration_ms(&self) -> u64 {
        self.lease_duration_ms
    }

    /// Current monotonic fence margin in milliseconds.
    pub fn fence_margin_ms(&self) -> u64 {
        self.fence_margin_ms
    }

    /// Monotonic instant anchoring the current lease grant.
    pub fn lease_granted_at(&self) -> Instant {
        self.lease_granted_at
    }

    /// Whether the monotonic fenced lease window has elapsed at `now`.
    pub fn lease_expired(&self, now: Instant) -> bool {
        if self.lease_duration_ms <= self.fence_margin_ms {
            return true;
        }
        let fenced_window = Duration::from_millis(self.lease_duration_ms - self.fence_margin_ms);
        match self.lease_granted_at.checked_add(fenced_window) {
            Some(fenced_deadline) => now >= fenced_deadline,
            None => now.saturating_duration_since(self.lease_granted_at) >= fenced_window,
        }
    }

    fn push_pending_lease_renew(&mut self, correlation_id: u64, sent_at: Instant) {
        while self.pending_lease_renews.len() >= MAX_PENDING_LEASE_RENEWS {
            self.pending_lease_renews.pop_front();
        }
        self.pending_lease_renews
            .push_back((correlation_id, sent_at));
    }

    pub(super) fn record_self_fence(&mut self, cause: &str, now: Instant) {
        self.diagnostics.record(format_args!(
            "self_fence cause={cause} grant_age_ms={} pending_renewals={} last_renew_ago_ms={} dropped_jobs={} inbound_wait_ms={} inbound_backlog={} sent_frames={}",
            now.saturating_duration_since(self.lease_granted_at).as_millis(),
            self.pending_lease_renews.len(),
            optional(self.last_renewal.map(|t| now.saturating_duration_since(t).as_millis())),
            self.active.len(),
            self.inbound_wait.as_millis(),
            self.inbound_backlog,
            self.sent_frames,
        ));
    }

    /// Cache this control-plane frame's wait and backlog before dispatch, so a response-handler
    /// fence reports this frame. A timer fence uses the last sample, or the initial zeros.
    pub fn note_inbound(&mut self, waited: Duration, backlog: usize) {
        self.inbound_wait = waited;
        self.inbound_backlog = backlog;
    }

    /// Count the whole batch before encoding and writing it. Each renewal or fence line
    /// records the count before the flush that follows it.
    pub(super) fn note_sent(&mut self, frames: &[OutboundFrame]) {
        self.sent_frames += frames.len() as u64;
        for frame in frames {
            match frame.message {
                WorkerMessage::LeaseRenewRequest(_) => self.frames.renewals += 1,
                WorkerMessage::SpawnAdmitReply(_) => self.frames.admits += 1,
                WorkerMessage::SpawnReadyEvent(_) => self.frames.readies += 1,
                WorkerMessage::ExitReport(_) => {}
                _ => self.frames.other += 1,
            }
        }
    }

    fn trigger_self_fence(&mut self, cause: &str, now: Instant) {
        self.record_self_fence(cause, now);
        self.self_fenced = true;
        self.pending_lease_renews.clear();
        self.last_renew_sent_at = None;
        self.active.clear();
        self.active_by_attempt.clear();
        self.used_cpu_millis = 0;
        self.used_memory_mib = 0;
        self.pending_ready.clear();
    }

    fn lease_timer_deadline(&self) -> Option<Instant> {
        if self.self_fenced {
            return None;
        }
        let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        if fenced_window_ms == 0 {
            return Some(self.lease_granted_at);
        }
        let fenced_window = Duration::from_millis(fenced_window_ms);
        let fenced_deadline = self.lease_granted_at.checked_add(fenced_window);
        let renew_deadline = if self.negotiated_protocol_version >= 2 {
            if let Some(prev) = self.last_renew_sent_at {
                let retry_step =
                    (fenced_window / 4).clamp(Duration::from_millis(25), Duration::from_secs(2));
                prev.checked_add(retry_step)
            } else {
                self.lease_granted_at.checked_add(fenced_window / 2)
            }
        } else {
            None
        };
        min_opt_instant(fenced_deadline, renew_deadline)
    }

    /// Next monotonic instant at which a delayed ready event, exit retry, or
    /// lease renewal/fence check is due.
    pub fn next_timer_deadline(&mut self) -> Option<Instant> {
        if self.self_fenced {
            return None;
        }
        let ready_dl = self.pending_ready.peek().map(|r| r.0.ready_at);
        let retry_dl = loop {
            match self.exit_retry_heap.peek() {
                None => break None,
                Some(Reverse((ts, sid))) => match self.exit_outbox.get(sid) {
                    Some(entry) if entry.next_retry_at == *ts => break Some(*ts),
                    _ => {
                        self.exit_retry_heap.pop();
                    }
                },
            }
        };
        let lease_dl = self.lease_timer_deadline();
        min_opt_instant(min_opt_instant(ready_dl, retry_dl), lease_dl)
    }

    /// Fire any due lease renewal/fencing, delayed `SpawnReadyEvent`s, and
    /// overdue `ExitReport` retries due at `now`.
    pub fn poll_timers(&mut self, now: Instant, out: &mut Vec<OutboundFrame>) {
        if !self.self_fenced {
            let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
            if fenced_window_ms == 0 || self.lease_expired(now) {
                self.trigger_self_fence("lease_expired", now);
            } else if self.negotiated_protocol_version >= 2 {
                let fenced_window = Duration::from_millis(fenced_window_ms);
                let renew_offset = fenced_window / 2;
                let retry_step =
                    (fenced_window / 4).clamp(Duration::from_millis(25), Duration::from_secs(2));
                let renew_at = self.lease_granted_at.checked_add(renew_offset);
                let due_for_renew = renew_at.is_some_and(|t| now >= t)
                    && self
                        .last_renew_sent_at
                        .is_none_or(|prev| now.saturating_duration_since(prev) >= retry_step);
                if due_for_renew {
                    let corr = self.alloc_worker_corr_id();
                    self.push_pending_lease_renew(corr, now);
                    self.last_renew_sent_at = Some(now);
                    self.last_renewal = Some(now);
                    out.push(OutboundFrame {
                        correlation_id: corr,
                        message: WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                            worker_id: self.worker_id,
                            current_lease_term: self.lease_term,
                            draining: self.draining,
                            drain_until_ms: remaining_ms(self.drain_deadline, now),
                        }),
                    });
                }
            }
        }

        if self.self_fenced {
            return;
        }

        while let Some(Reverse(top)) = self.pending_ready.peek() {
            if top.ready_at > now {
                break;
            }
            let Reverse(item) = self.pending_ready.pop().unwrap();
            if let Some(sb) = self.active.get_mut(&item.job_id)
                && sb.epoch == item.epoch
                && !sb.ready
            {
                sb.ready = true;
                out.push(OutboundFrame {
                    correlation_id: item.correlation_id,
                    message: WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                        request_id: sb.request_id,
                        job_id: sb.job_id,
                        attempt: sb.attempt,
                        epoch: sb.epoch,
                        outcome: ReadyOutcome::Ready {
                            control_endpoint: sb.control_endpoint.clone(),
                        },
                    }),
                });
            }
        }

        let retry_interval = self.config.exit_retry_interval;
        while let Some(Reverse((due_at, _))) = self.exit_retry_heap.peek() {
            if *due_at > now {
                break;
            }
            let Reverse((due_at, sid)) = self.exit_retry_heap.pop().unwrap();
            if let Some(entry) = self.exit_outbox.get_mut(&sid)
                && entry.next_retry_at == due_at
            {
                let next_retry = now + retry_interval;
                entry.next_retry_at = next_retry;
                self.frames.exits_resent += 1;
                out.push(OutboundFrame {
                    correlation_id: entry.correlation_id,
                    message: WorkerMessage::ExitReport(entry.report),
                });
                self.exit_retry_heap.push(Reverse((next_retry, sid)));
            }
        }
    }

    /// Handle a single inbound control-plane message at monotonic timestamp `now`
    /// using the current wall-clock Unix millisecond timestamp.
    pub fn handle_message(
        &mut self,
        hdr: FrameHeader,
        msg: WorkerMessage,
        now: Instant,
        out: &mut Vec<OutboundFrame>,
    ) {
        self.handle_message_at(hdr, msg, now, now_unix_ms(), out);
    }

    /// Handle a single inbound control-plane message at explicit monotonic `now`
    /// and wall-clock `now_ms` timestamps (for deterministic unit testing).
    pub fn handle_message_at(
        &mut self,
        hdr: FrameHeader,
        msg: WorkerMessage,
        now: Instant,
        now_ms: u64,
        out: &mut Vec<OutboundFrame>,
    ) {
        match msg {
            WorkerMessage::SpawnBatch(batch) => {
                self.handle_spawn_batch(hdr.correlation_id, batch, now, now_ms, out);
            }
            WorkerMessage::CancelRequest(req) => {
                self.handle_cancel(hdr.correlation_id, req, now, now_ms, out);
            }
            WorkerMessage::TerminateRequest(req) => {
                self.handle_terminate(hdr.correlation_id, req, now, now_ms, out);
            }
            WorkerMessage::ExecRequest(req) => out.push(OutboundFrame {
                correlation_id: hdr.correlation_id,
                message: WorkerMessage::ExecResponse(WorkerExecResponse {
                    job_id: req.job_id,
                    result: WardenExecResult::Failed {
                        code: -95, // EOPNOTSUPP
                        message: "null worker has no guest runtime".into(),
                    },
                }),
            }),
            WorkerMessage::ExecHandleRequest(req) => out.push(OutboundFrame {
                correlation_id: hdr.correlation_id,
                message: WorkerMessage::ExecHandleResponse(
                    rvisor_protocol::WorkerExecHandleResponse {
                        job_id: req.job_id,
                        result: rvisor_protocol::WorkerExecHandleResult::Error {
                            code: -95, // EOPNOTSUPP
                            message: "null worker has no guest runtime".into(),
                        },
                    },
                ),
            }),
            WorkerMessage::DrainRequest(req) => {
                self.handle_drain(hdr.correlation_id, req, now, out);
            }
            WorkerMessage::LeaseRenewResponse(resp) => {
                self.handle_lease_renew_response(hdr.correlation_id, resp, now);
            }
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                self.frames.exit_acks += 1;
                if let Some(pending) = self.exit_outbox.get(&job_id)
                    && pending.report.record.attempt == attempt
                    && pending.report.record.epoch == epoch
                {
                    self.exit_outbox.remove(&job_id);
                }
            }
            // Control-plane should not send worker-originated or duplicate join frames
            // after handshake; ignore safely without mutating state.
            WorkerMessage::JoinRequest(_)
            | WorkerMessage::JoinResponse(_)
            | WorkerMessage::SpawnAdmitReply(_)
            | WorkerMessage::SpawnReadyEvent(_)
            | WorkerMessage::CancelResponse(_)
            | WorkerMessage::TerminateResponse(_)
            | WorkerMessage::DrainResponse(_)
            | WorkerMessage::ExitReport(_)
            | WorkerMessage::TelemetryBatch(_)
            | WorkerMessage::LeaseRenewRequest(_)
            | WorkerMessage::ExecResponse(_)
            | WorkerMessage::SnapshotRequest(_)
            | WorkerMessage::SnapshotResponse(_)
            | WorkerMessage::ConsoleAttachRequest(_)
            | WorkerMessage::ConsoleAttachResponse(_)
            | WorkerMessage::ConsoleReadRequest(_)
            | WorkerMessage::ConsoleReadResponse(_)
            | WorkerMessage::AuthenticatedTerminateRequest(_)
            | WorkerMessage::AuthenticatedSnapshotRequest(_)
            | WorkerMessage::MaintenanceNoticeRequest(_)
            | WorkerMessage::MaintenanceNoticeResponse(_)
            | WorkerMessage::ExecHandleResponse(_)
            | WorkerMessage::ExecStreamEvent(_)
            | WorkerMessage::FsRequest(_)
            | WorkerMessage::FsResponse(_)
            | WorkerMessage::FsDataChunk { .. }
            | WorkerMessage::FsWriteChunk { .. }
            | WorkerMessage::FsWatchEvent(_)
            | WorkerMessage::FsWatchClose { .. } => {}
        }
    }

    pub(super) fn handle_lease_renew_response(
        &mut self,
        correlation_id: u64,
        resp: LeaseRenewResponse,
        now: Instant,
    ) {
        let answer = |state: &mut Self, reason: RenewalReason| {
            let count = &mut state.diagnostics.renewals[reason as usize];
            *count = count.saturating_add(1);
            if *count > SAMPLES_PER_REASON {
                return;
            }
            let reason = reason.label();
            state.diagnostics.record(format_args!(
                "renewal reason={reason} correlation_id={correlation_id} accepted={} reply_worker={} reply_lease={} worker_lease={} duration_ms={} margin_ms={} inbound_wait_ms={} inbound_backlog={} sent_frames={}",
                resp.accepted, resp.worker_id, resp.lease_term.0, state.lease_term.0,
                resp.lease_duration_ms, resp.fence_margin_ms,
                state.inbound_wait.as_millis(), state.inbound_backlog, state.sent_frames,
            ));
        };
        if resp.worker_id != self.worker_id {
            answer(self, RenewalReason::WrongWorker);
            return;
        }
        if self.self_fenced {
            answer(self, RenewalReason::SelfFenced);
            return;
        }
        let Some(idx) = self
            .pending_lease_renews
            .iter()
            .position(|(corr, _)| *corr == correlation_id)
        else {
            answer(self, RenewalReason::UnknownCorrelation);
            return;
        };
        let sent_at = self.pending_lease_renews[idx].1;
        // Prune the matched request and older retries, including for stale grants.
        self.pending_lease_renews.drain(..=idx);
        if !resp.accepted {
            answer(self, RenewalReason::Refused);
            self.trigger_self_fence("renewal_refused", now);
            return;
        }
        if resp.lease_term < self.lease_term {
            answer(self, RenewalReason::StaleTerm);
            return;
        }
        if resp.lease_duration_ms <= resp.fence_margin_ms {
            answer(self, RenewalReason::InvalidWindow);
            self.trigger_self_fence("invalid_window", now);
            return;
        }
        if resp.lease_term != self.lease_term {
            self.diagnostics.record(format_args!(
                "lease_term old={} new={}",
                self.lease_term.0, resp.lease_term.0
            ));
        }
        self.lease_term = resp.lease_term;
        self.lease_granted_at = sent_at;
        self.lease_duration_ms = resp.lease_duration_ms;
        self.fence_margin_ms = resp.fence_margin_ms;
        self.last_renew_sent_at = None;

        if self.lease_expired(now) {
            self.trigger_self_fence("lease_expired", now);
        }
    }

    fn stale_reason(
        &self,
        lease: LeaseTerm,
        leader: LeaderTerm,
        now: Instant,
    ) -> Option<StaleReason> {
        if self.self_fenced {
            Some(StaleReason::SelfFenced)
        } else if lease != self.lease_term {
            Some(StaleReason::LeaseTerm)
        } else if self.lease_expired(now) {
            Some(StaleReason::LeaseExpired)
        } else if leader < self.highest_leader_term {
            Some(StaleReason::LeaderTerm)
        } else {
            None
        }
    }

    fn record_refusal(
        &mut self,
        reason: StaleReason,
        operation: &str,
        lease: LeaseTerm,
        leader: LeaderTerm,
        job: Option<(JobId, PlacementEpoch)>,
        now: Instant,
    ) {
        let count = &mut self.diagnostics.refusals[reason as usize];
        *count = count.saturating_add(1);
        if *count > SAMPLES_PER_REASON {
            return;
        }
        let count = *count;
        let job_epoch = job.and_then(|(id, _)| {
            self.active
                .get(&id)
                .map(|sb| sb.epoch)
                .or_else(|| self.exited_sandboxes.get(&id).map(|sb| sb.epoch))
        });
        let window = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        let expired_ms = now
            .saturating_duration_since(self.lease_granted_at)
            .as_millis()
            .saturating_sub(u128::from(window));
        self.diagnostics.record(format_args!(
            "refused op={operation} reason={reason:?} count={count} request_lease={} worker_lease={} request_leader={} highest_leader={} job={} request_epoch={} job_epoch={} expired={} expired_ms={expired_ms} self_fenced={}",
            lease.0, self.lease_term.0, leader.0, self.highest_leader_term.0,
            optional(job.map(|(id, _)| id)), optional(job.map(|(_, epoch)| epoch.0)),
            optional(job_epoch.map(|epoch| epoch.0)), self.lease_expired(now), self.self_fenced,
        ));
    }

    pub(super) fn handle_spawn_batch(
        &mut self,
        correlation_id: u64,
        batch: SpawnBatch,
        now: Instant,
        now_ms: u64,
        out: &mut Vec<OutboundFrame>,
    ) {
        if let Some(reason) = self.stale_reason(batch.lease_term, batch.leader_term, now) {
            self.record_refusal(
                reason,
                "spawn_batch",
                batch.lease_term,
                batch.leader_term,
                batch.items.first().map(|item| (item.job_id, item.epoch)),
                now,
            );
            let wire_reason = if reason == StaleReason::LeaderTerm {
                RefusalReason::StaleLeaderTerm
            } else {
                RefusalReason::StaleLeaseTerm
            };
            for item in batch.items {
                out.push(OutboundFrame {
                    correlation_id,
                    message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                        request_id: item.request_id,
                        job_id: item.job_id,
                        attempt: item.attempt,
                        decision: AdmitDecision::Refused(wire_reason),
                    }),
                });
            }
            return;
        }
        self.highest_leader_term = batch.leader_term;

        // 3. Evaluate each item independently (no head-of-line blocking).
        for item in batch.items {
            self.admit_spawn_item(correlation_id, item, now, now_ms, out);
        }
    }

    fn admit_spawn_item(
        &mut self,
        correlation_id: u64,
        item: SpawnItem,
        now: Instant,
        now_ms: u64,
        out: &mut Vec<OutboundFrame>,
    ) {
        let attempt_key = (item.request_id, item.attempt);

        // Check tombstone (wall-clock deadline_unix_ms or monotonic fallback).
        if let Some(&expiry) = self.tombstones.get(&attempt_key) {
            if expiry.is_active(now, now_ms) {
                out.push(OutboundFrame {
                    correlation_id,
                    message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                        request_id: item.request_id,
                        job_id: item.job_id,
                        attempt: item.attempt,
                        decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
                    }),
                });
                return;
            }
            self.tombstones.remove(&attempt_key);
        }

        // Idempotency on (request_id, attempt): duplicate spawn of already-admitted
        // sandbox succeeds without double-counting capacity.
        if let Some(&existing_sid) = self.active_by_attempt.get(&attempt_key) {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                    request_id: item.request_id,
                    job_id: existing_sid,
                    attempt: item.attempt,
                    decision: AdmitDecision::Admitted,
                }),
            });
            if let Some(sb) = self.active.get(&existing_sid)
                && sb.ready
            {
                out.push(OutboundFrame {
                    correlation_id,
                    message: WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                        request_id: sb.request_id,
                        job_id: sb.job_id,
                        attempt: sb.attempt,
                        epoch: sb.epoch,
                        outcome: ReadyOutcome::Ready {
                            control_endpoint: sb.control_endpoint.clone(),
                        },
                    }),
                });
            }
            return;
        }

        // If this exact (request_id, attempt) already ran and exited, refuse as
        // tombstoned so a delayed duplicate never resurrects an exited sandbox.
        if self.exited_attempts.contains_key(&attempt_key) {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                    request_id: item.request_id,
                    job_id: item.job_id,
                    attempt: item.attempt,
                    decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
                }),
            });
            return;
        }

        // Reject fresh spawns whose deadline has already passed so expired tombstones
        // cannot be bypassed by delayed SpawnBatch delivery.
        if item.deadline_unix_ms != 0 && item.deadline_unix_ms <= now_ms {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                    request_id: item.request_id,
                    job_id: item.job_id,
                    attempt: item.attempt,
                    decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
                }),
            });
            return;
        }

        // Draining check.
        if self.draining {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                    request_id: item.request_id,
                    job_id: item.job_id,
                    attempt: item.attempt,
                    decision: AdmitDecision::Refused(RefusalReason::Draining),
                }),
            });
            return;
        }

        // Capacity checks (active sandbox count + configured CPU/memory limits).
        if !self.has_capacity(item.limits) {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                    request_id: item.request_id,
                    job_id: item.job_id,
                    attempt: item.attempt,
                    decision: AdmitDecision::Refused(RefusalReason::NoCapacity),
                }),
            });
            return;
        }

        // Guard against duplicate active job_id under a different attempt key.
        if self.active.contains_key(&item.job_id) {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                    request_id: item.request_id,
                    job_id: item.job_id,
                    attempt: item.attempt,
                    decision: AdmitDecision::Refused(RefusalReason::InvalidSpec),
                }),
            });
            return;
        }

        // Admit and reserve capacity.
        let control_endpoint = format!(
            "null://{}/sandboxes/{}",
            self.advertised_listen_addr, item.job_id
        );
        let immediate_ready = self.config.startup_delay.is_zero();

        self.used_cpu_millis = self
            .used_cpu_millis
            .saturating_add(u64::from(item.limits.cpu_millis));
        self.used_memory_mib = self
            .used_memory_mib
            .saturating_add(u64::from(item.limits.memory_mib));
        self.active.insert(
            item.job_id,
            ActiveSandbox {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                epoch: item.epoch,
                limits: item.limits,
                control_endpoint: control_endpoint.clone(),
                ready: immediate_ready,
            },
        );
        self.active_by_attempt.insert(attempt_key, item.job_id);

        // Emit immediate SpawnAdmitReply for this item.
        out.push(OutboundFrame {
            correlation_id,
            message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                decision: AdmitDecision::Admitted,
            }),
        });

        // Emit SpawnReadyEvent immediately or schedule asynchronously.
        if immediate_ready {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    request_id: item.request_id,
                    job_id: item.job_id,
                    attempt: item.attempt,
                    epoch: item.epoch,
                    outcome: ReadyOutcome::Ready { control_endpoint },
                }),
            });
        } else {
            self.ready_seq = self.ready_seq.wrapping_add(1);
            self.pending_ready.push(Reverse(PendingReady {
                ready_at: now + self.config.startup_delay,
                seq: self.ready_seq,
                job_id: item.job_id,
                epoch: item.epoch,
                correlation_id,
            }));
        }
    }

    fn has_capacity(&self, limits: JobLimits) -> bool {
        if self.active.len() >= self.config.capacity as usize {
            return false;
        }
        if let Some(max_cpu) = self.config.cpu_millis
            && self
                .used_cpu_millis
                .saturating_add(u64::from(limits.cpu_millis))
                > u64::from(max_cpu)
        {
            return false;
        }
        if let Some(max_mem) = self.config.memory_mib
            && self
                .used_memory_mib
                .saturating_add(u64::from(limits.memory_mib))
                > u64::from(max_mem)
        {
            return false;
        }
        true
    }

    fn handle_cancel(
        &mut self,
        correlation_id: u64,
        req: CancelRequest,
        now: Instant,
        now_ms: u64,
        out: &mut Vec<OutboundFrame>,
    ) {
        let attempt_key = (req.request_id, req.attempt);

        // Fencing check: stale lease, self-fenced, expired lease, or stale leader must not
        // record a tombstone or authorize re-placement (never answer Cancelled on stale term).
        if self.self_fenced
            || req.lease_term != self.lease_term
            || self.lease_expired(now)
            || req.leader_term < self.highest_leader_term
        {
            let status = if self.exited_attempts.contains_key(&attempt_key) {
                CancelStatus::Exited
            } else {
                CancelStatus::Running
            };
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::CancelResponse(CancelResponse {
                    request_id: req.request_id,
                    attempt: req.attempt,
                    status,
                }),
            });
            return;
        }
        self.highest_leader_term = req.leader_term;

        let status = if self.active_by_attempt.contains_key(&attempt_key) {
            CancelStatus::Running
        } else if self.exited_attempts.contains_key(&attempt_key) {
            CancelStatus::Exited
        } else {
            self.prune_expired_tombstones(now, now_ms);
            let existing = self
                .tombstones
                .get(&attempt_key)
                .copied()
                .filter(|exp| exp.is_active(now, now_ms));
            let mut updated = existing.unwrap_or_default();
            if req.deadline_unix_ms != 0 {
                if req.deadline_unix_ms > now_ms {
                    updated.unix_ms = Some(
                        updated
                            .unix_ms
                            .map_or(req.deadline_unix_ms, |old| old.max(req.deadline_unix_ms)),
                    );
                }
            } else if !self.config.tombstone_ttl.is_zero() {
                let fallback = now
                    .checked_add(self.config.tombstone_ttl)
                    .unwrap_or_else(|| now + Duration::from_secs(100 * 365 * 86_400));
                updated.mono = Some(updated.mono.map_or(fallback, |old| old.max(fallback)));
            }
            if updated.is_active(now, now_ms) {
                self.tombstones.insert(attempt_key, updated);
            } else {
                self.tombstones.remove(&attempt_key);
            }
            CancelStatus::Cancelled
        };

        out.push(OutboundFrame {
            correlation_id,
            message: WorkerMessage::CancelResponse(CancelResponse {
                request_id: req.request_id,
                attempt: req.attempt,
                status,
            }),
        });
    }

    pub(super) fn handle_terminate(
        &mut self,
        correlation_id: u64,
        req: TerminateRequest,
        now: Instant,
        now_ms: u64,
        out: &mut Vec<OutboundFrame>,
    ) {
        let job = Some((req.job_id, req.epoch));
        if let Some(reason) = self.stale_reason(req.lease_term, req.leader_term, now) {
            self.record_refusal(
                reason,
                "terminate",
                req.lease_term,
                req.leader_term,
                job,
                now,
            );
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::TerminateResponse(TerminateResponse {
                    job_id: req.job_id,
                    status: TerminateStatus::StaleTerm,
                }),
            });
            return;
        }
        self.highest_leader_term = req.leader_term;

        // 2. Active sandbox check (with PlacementEpoch fencing).
        if let Some(sb) = self.active.get(&req.job_id) {
            if req.epoch != sb.epoch {
                self.record_refusal(
                    StaleReason::PlacementEpoch,
                    "terminate",
                    req.lease_term,
                    req.leader_term,
                    job,
                    now,
                );
                out.push(OutboundFrame {
                    correlation_id,
                    message: WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id: req.job_id,
                        status: TerminateStatus::StaleTerm,
                    }),
                });
                return;
            }
            let sb = self.active.remove(&req.job_id).unwrap();
            let attempt_key = (sb.request_id, sb.attempt);
            self.active_by_attempt.remove(&attempt_key);
            self.used_cpu_millis = self
                .used_cpu_millis
                .saturating_sub(u64::from(sb.limits.cpu_millis));
            self.used_memory_mib = self
                .used_memory_mib
                .saturating_sub(u64::from(sb.limits.memory_mib));

            self.record_exited(
                sb.job_id,
                ExitedSandbox {
                    epoch: sb.epoch,
                    attempt_key,
                },
            );

            // Emit TerminateResponse::Delivered first.
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::TerminateResponse(TerminateResponse {
                    job_id: req.job_id,
                    status: TerminateStatus::Delivered,
                }),
            });

            // Queue ExitReport in outbox and send immediately; retry until ExitAck.
            let (reason, exit_code) = if req.grace_ms == 0 {
                (ExitReason::Killed, 137)
            } else {
                (ExitReason::Exited, 0)
            };
            let report = ExitReport {
                lease_term: self.lease_term,
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: sb.job_id,
                    reason,
                    worker_id: self.worker_id,
                    epoch: sb.epoch,
                    attempt: sb.attempt,
                    exit_code,
                    exited_at_unix_ms: now_ms,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                result: BlobId::ZERO,
            };
            let report_corr = self.alloc_worker_corr_id();
            let next_retry = now + self.config.exit_retry_interval;
            self.exit_outbox.insert(
                sb.job_id,
                OutboxEntry {
                    correlation_id: report_corr,
                    report,
                    next_retry_at: next_retry,
                },
            );
            self.exit_retry_heap.push(Reverse((next_retry, sb.job_id)));
            self.frames.exits_first += 1;
            out.push(OutboundFrame {
                correlation_id: report_corr,
                message: WorkerMessage::ExitReport(report),
            });
            return;
        }

        // 3. Already exited check.
        if let Some(exited) = self.exited_sandboxes.get(&req.job_id) {
            let status = match req.epoch.cmp(&exited.epoch) {
                Ordering::Less => {
                    self.record_refusal(
                        StaleReason::PlacementEpoch,
                        "terminate",
                        req.lease_term,
                        req.leader_term,
                        job,
                        now,
                    );
                    TerminateStatus::StaleTerm
                }
                Ordering::Equal => TerminateStatus::AlreadyExited,
                Ordering::Greater => TerminateStatus::NotFound,
            };
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::TerminateResponse(TerminateResponse {
                    job_id: req.job_id,
                    status,
                }),
            });
            return;
        }

        // 4. Unknown sandbox.
        out.push(OutboundFrame {
            correlation_id,
            message: WorkerMessage::TerminateResponse(TerminateResponse {
                job_id: req.job_id,
                status: TerminateStatus::NotFound,
            }),
        });
    }

    fn handle_drain(
        &mut self,
        correlation_id: u64,
        req: DrainRequest,
        now: Instant,
        out: &mut Vec<OutboundFrame>,
    ) {
        if self.self_fenced || req.lease_term != self.lease_term || self.lease_expired(now) {
            out.push(OutboundFrame {
                correlation_id,
                message: WorkerMessage::DrainResponse(DrainResponse {
                    worker_id: self.worker_id,
                    active_jobs: self.active.len() as u32,
                    pending_exits: self.exit_outbox.len() as u32,
                    accepted: false,
                }),
            });
            return;
        }

        self.draining = true;
        if req.deadline_ms > 0 {
            let dl = now.checked_add(Duration::from_millis(req.deadline_ms));
            self.drain_deadline = match (self.drain_deadline, dl) {
                (Some(existing), Some(new_dl)) => Some(existing.min(new_dl)),
                (None, Some(new_dl)) => Some(new_dl),
                (existing, None) => existing,
            };
        }

        // Flush any exit outbox entries that are due for retry before answering DrainResponse.
        let retry_interval = self.config.exit_retry_interval;
        let mut flushed_ids = Vec::new();
        for (&sid, entry) in &mut self.exit_outbox {
            if entry.next_retry_at <= now {
                entry.next_retry_at = now + retry_interval;
                self.frames.exits_resent += 1;
                out.push(OutboundFrame {
                    correlation_id: entry.correlation_id,
                    message: WorkerMessage::ExitReport(entry.report),
                });
                flushed_ids.push((entry.next_retry_at, sid));
            }
        }
        for (ts, sid) in flushed_ids {
            self.exit_retry_heap.push(Reverse((ts, sid)));
        }

        out.push(OutboundFrame {
            correlation_id,
            message: WorkerMessage::DrainResponse(DrainResponse {
                worker_id: self.worker_id,
                active_jobs: self.active.len() as u32,
                pending_exits: self.exit_outbox.len() as u32,
                accepted: true,
            }),
        });
    }

    fn record_exited(&mut self, job_id: JobId, entry: ExitedSandbox) {
        if self.exited_sandboxes.insert(job_id, entry).is_none() {
            self.exited_order.push_back(job_id);
        }
        self.exited_attempts.insert(entry.attempt_key, job_id);
        while self.exited_order.len() > MAX_EXITED_HISTORY {
            if let Some(old_sid) = self.exited_order.pop_front()
                && let Some(old) = self.exited_sandboxes.remove(&old_sid)
            {
                self.exited_attempts.remove(&old.attempt_key);
            }
        }
    }

    fn prune_expired_tombstones(&mut self, now: Instant, now_ms: u64) {
        if self.tombstones.len() >= self.next_tombstone_prune_at {
            self.tombstone_prune_scans += 1;
            self.tombstones.retain(|_, exp| exp.is_active(now, now_ms));
            self.next_tombstone_prune_at = self
                .tombstones
                .len()
                .saturating_mul(2)
                .max(INITIAL_TOMBSTONE_PRUNE_THRESHOLD);
        }
    }

    #[cfg(test)]
    pub(super) fn tombstone_prune_scans(&self) -> u64 {
        self.tombstone_prune_scans
    }

    #[cfg(test)]
    pub(super) fn tombstone_count(&self) -> usize {
        self.tombstones.len()
    }

    fn alloc_worker_corr_id(&mut self) -> u64 {
        let id = self.next_worker_corr_id;
        self.next_worker_corr_id = self.next_worker_corr_id.wrapping_add(1);
        id
    }
}
