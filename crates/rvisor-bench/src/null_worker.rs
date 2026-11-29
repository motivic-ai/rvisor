//! Protocol null worker (`rvisor-bench null-worker`, Package N5).
//!
//! Speaks the exact `rvisor_protocol::WorkerMessage` framed TCP wire protocol
//! without launching real wardens so the control plane can be stress-tested
//! independently of the sandbox runtime. Enforces real worker fencing
//! (`LeaseTerm`, `LeaderTerm`, `PlacementEpoch`), draining state, capacity
//! limits, `(request_id, attempt)` idempotency and tombstones with deadline
//! expiry, non-blocking per-item `SpawnAdmitReply` + `SpawnReadyEvent`, and
//! `ExitReport` retry until `ExitAck`.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelResponse, CancelStatus, DrainRequest,
    DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader, HostArch, HostProbe, JobId,
    JobLimits, JoinRequest, JoinResponse, LeaderTerm, LeaseTerm, PlacementEpoch, RECORD_VERSION,
    ReadyOutcome, RefusalReason, RequestId, SpawnAdmitReply, SpawnBatch, SpawnItem,
    SpawnReadyEvent, TerminateRequest, TerminateResponse, TerminateStatus, WorkerId, WorkerMessage,
};

/// Upper bound on frame payload size accepted by the null worker (64 MiB).
const MAX_FRAME_PAYLOAD: usize = 64 * 1024 * 1024;

/// Maximum number of exited sandbox records retained for duplicate cancel/terminate
/// answers so sustained high-throughput stress runs keep bounded memory.
const MAX_EXITED_HISTORY: usize = 262_144;

/// Configuration for [`run_null_worker`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NullWorkerConfig {
    /// Control-plane TCP address (`host:port`) to connect to.
    pub control_plane: String,
    /// Local listen address (`host:port`, supports `127.0.0.1:0`) advertised in `JoinRequest`.
    pub listen_addr: String,
    /// Maximum concurrent active sandboxes admitted by this null worker.
    pub capacity: u32,
    /// Worker identity reported in `JoinRequest`.
    pub identity: String,
    /// Artificial asynchronous startup delay before emitting `SpawnReadyEvent::Ready`.
    pub startup_delay: Duration,
    /// Whether this worker advertises itself as reclaimable (spot/preemptible).
    pub reclaimable: bool,
    /// Reclaim notice window in milliseconds advertised in `HostProbe`.
    pub reclaim_notice_ms: u32,
    /// Optional enforced CPU budget in millicores (also advertised in `HostProbe`).
    pub cpu_millis: Option<u32>,
    /// Optional enforced memory budget in MiB (also advertised in `HostProbe`).
    pub memory_mib: Option<u32>,
    /// Interval between `ExitReport` retries until `ExitAck` arrives.
    pub exit_retry_interval: Duration,
    /// Monotonic TTL before cancelled `(request_id, attempt)` tombstones expire.
    pub tombstone_ttl: Duration,
}

impl Default for NullWorkerConfig {
    fn default() -> Self {
        Self {
            control_plane: String::new(),
            listen_addr: "127.0.0.1:0".to_owned(),
            capacity: 1024,
            identity: format!("null-worker-{}", std::process::id()),
            startup_delay: Duration::ZERO,
            reclaimable: false,
            reclaim_notice_ms: 0,
            cpu_millis: None,
            memory_mib: None,
            exit_retry_interval: Duration::from_secs(1),
            tombstone_ttl: Duration::from_secs(300),
        }
    }
}

impl NullWorkerConfig {
    /// Build a realistic [`HostProbe`] reflecting this configuration.
    pub fn host_probe(&self) -> HostProbe {
        let arch = if cfg!(target_arch = "aarch64") {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        };
        let total_cpu_millis = self
            .cpu_millis
            .unwrap_or_else(|| self.capacity.saturating_mul(1000).max(4000));
        let total_memory_mib = self
            .memory_mib
            .unwrap_or_else(|| self.capacity.saturating_mul(512).max(8192));
        HostProbe {
            arch,
            cpu_feature_fingerprint: [0x4E; 32],
            total_memory_mib,
            total_cpu_millis,
            has_kvm: false,
            reclaimable: self.reclaimable,
            reclaim_notice_ms: self.reclaim_notice_ms,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: if matches!(arch, HostArch::Arm64) {
                48
            } else {
                47
            },
            warden_build_digest: [0x57; 32],
        }
    }
}

/// Outbound wire frame produced by [`NullWorkerState`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutboundFrame {
    pub correlation_id: u64,
    pub message: WorkerMessage,
}

#[derive(Clone, Debug)]
struct ActiveSandbox {
    request_id: RequestId,
    job_id: JobId,
    attempt: Attempt,
    epoch: PlacementEpoch,
    limits: JobLimits,
    control_endpoint: String,
    ready: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct PendingReady {
    ready_at: Instant,
    seq: u64,
    job_id: JobId,
    epoch: PlacementEpoch,
    correlation_id: u64,
}

#[derive(Clone, Debug)]
struct OutboxEntry {
    correlation_id: u64,
    report: ExitReport,
    next_retry_at: Instant,
}

#[derive(Copy, Clone, Debug)]
struct ExitedSandbox {
    epoch: PlacementEpoch,
    attempt_key: (RequestId, Attempt),
}

/// In-memory protocol state machine for the null worker.
///
/// Exposed publicly so unit tests can drive fencing, tombstone expiry, capacity
/// accounting, delayed readiness, and exit-outbox retries deterministically
/// without sockets or sleeps.
#[derive(Debug)]
pub struct NullWorkerState {
    config: NullWorkerConfig,
    advertised_listen_addr: String,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    highest_leader_term: LeaderTerm,
    draining: bool,
    used_cpu_millis: u64,
    used_memory_mib: u64,
    active: HashMap<JobId, ActiveSandbox>,
    active_by_attempt: HashMap<(RequestId, Attempt), JobId>,
    exited_sandboxes: HashMap<JobId, ExitedSandbox>,
    exited_attempts: HashMap<(RequestId, Attempt), JobId>,
    exited_order: VecDeque<JobId>,
    tombstones: HashMap<(RequestId, Attempt), Instant>,
    pending_ready: BinaryHeap<Reverse<PendingReady>>,
    ready_seq: u64,
    exit_outbox: HashMap<JobId, OutboxEntry>,
    exit_retry_heap: BinaryHeap<Reverse<(Instant, JobId)>>,
    next_worker_corr_id: u64,
}

impl NullWorkerState {
    /// Construct worker state after receiving [`JoinResponse`].
    pub fn new(
        config: NullWorkerConfig,
        advertised_listen_addr: String,
        join_resp: &JoinResponse,
    ) -> Self {
        Self {
            config,
            advertised_listen_addr,
            worker_id: join_resp.worker_id,
            lease_term: join_resp.lease_term,
            highest_leader_term: LeaderTerm(0),
            draining: false,
            used_cpu_millis: 0,
            used_memory_mib: 0,
            active: HashMap::new(),
            active_by_attempt: HashMap::new(),
            exited_sandboxes: HashMap::new(),
            exited_attempts: HashMap::new(),
            exited_order: VecDeque::new(),
            tombstones: HashMap::new(),
            pending_ready: BinaryHeap::new(),
            ready_seq: 0,
            exit_outbox: HashMap::new(),
            exit_retry_heap: BinaryHeap::new(),
            next_worker_corr_id: 1u64 << 62,
        }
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

    /// Next monotonic instant at which a delayed ready event or exit retry is due.
    pub fn next_timer_deadline(&mut self) -> Option<Instant> {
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
        match (ready_dl, retry_dl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Fire any delayed `SpawnReadyEvent`s and overdue `ExitReport` retries due at `now`.
    pub fn poll_timers(&mut self, now: Instant, out: &mut Vec<OutboundFrame>) {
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
                out.push(OutboundFrame {
                    correlation_id: entry.correlation_id,
                    message: WorkerMessage::ExitReport(entry.report),
                });
                self.exit_retry_heap.push(Reverse((next_retry, sid)));
            }
        }
    }

    /// Handle a single inbound control-plane message at monotonic timestamp `now`.
    pub fn handle_message(
        &mut self,
        hdr: FrameHeader,
        msg: WorkerMessage,
        now: Instant,
        out: &mut Vec<OutboundFrame>,
    ) {
        match msg {
            WorkerMessage::SpawnBatch(batch) => {
                self.handle_spawn_batch(hdr.correlation_id, batch, now, out);
            }
            WorkerMessage::CancelRequest(req) => {
                self.handle_cancel(hdr.correlation_id, req, now, out);
            }
            WorkerMessage::TerminateRequest(req) => {
                self.handle_terminate(hdr.correlation_id, req, now, out);
            }
            WorkerMessage::DrainRequest(req) => {
                self.handle_drain(hdr.correlation_id, req, now, out);
            }
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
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
            | WorkerMessage::ExitReport(_) => {}
        }
    }

    fn handle_spawn_batch(
        &mut self,
        correlation_id: u64,
        batch: SpawnBatch,
        now: Instant,
        out: &mut Vec<OutboundFrame>,
    ) {
        // 1. LeaseTerm check first so stale-lease messages never advance highest_leader_term.
        if batch.lease_term != self.lease_term {
            for item in batch.items {
                out.push(OutboundFrame {
                    correlation_id,
                    message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                        request_id: item.request_id,
                        job_id: item.job_id,
                        attempt: item.attempt,
                        decision: AdmitDecision::Refused(RefusalReason::StaleLeaseTerm),
                    }),
                });
            }
            return;
        }

        // 2. LeaderTerm check (monotonic high-water mark).
        if batch.leader_term < self.highest_leader_term {
            for item in batch.items {
                out.push(OutboundFrame {
                    correlation_id,
                    message: WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                        request_id: item.request_id,
                        job_id: item.job_id,
                        attempt: item.attempt,
                        decision: AdmitDecision::Refused(RefusalReason::StaleLeaderTerm),
                    }),
                });
            }
            return;
        }
        self.highest_leader_term = batch.leader_term;

        // 3. Evaluate each item independently (no head-of-line blocking).
        for item in batch.items {
            self.admit_spawn_item(correlation_id, item, now, out);
        }
    }

    fn admit_spawn_item(
        &mut self,
        correlation_id: u64,
        item: SpawnItem,
        now: Instant,
        out: &mut Vec<OutboundFrame>,
    ) {
        let attempt_key = (item.request_id, item.attempt);

        // Check tombstone (with monotonic deadline expiry).
        if let Some(&expires_at) = self.tombstones.get(&attempt_key) {
            if now < expires_at {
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
            "null://{}/sandboxes/{}:{}",
            self.advertised_listen_addr, item.job_id.shard, item.job_id.sequence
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
        out: &mut Vec<OutboundFrame>,
    ) {
        let attempt_key = (req.request_id, req.attempt);

        // Fencing check: stale lease or stale leader must not record a tombstone or
        // authorize re-placement (never answer Cancelled on stale term).
        if req.lease_term != self.lease_term || req.leader_term < self.highest_leader_term {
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
            self.prune_expired_tombstones(now);
            self.tombstones
                .insert(attempt_key, now + self.config.tombstone_ttl);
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

    fn handle_terminate(
        &mut self,
        correlation_id: u64,
        req: TerminateRequest,
        now: Instant,
        out: &mut Vec<OutboundFrame>,
    ) {
        // 1. LeaseTerm and LeaderTerm fencing.
        if req.lease_term != self.lease_term || req.leader_term < self.highest_leader_term {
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
                    exited_at_unix_ms: now_unix_ms(),
                },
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
            out.push(OutboundFrame {
                correlation_id: report_corr,
                message: WorkerMessage::ExitReport(report),
            });
            return;
        }

        // 3. Already exited check.
        if let Some(exited) = self.exited_sandboxes.get(&req.job_id) {
            let status = if req.epoch < exited.epoch {
                TerminateStatus::StaleTerm
            } else {
                TerminateStatus::AlreadyExited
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
        if req.lease_term != self.lease_term {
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

        // Flush any exit outbox entries that are due for retry before answering DrainResponse.
        let retry_interval = self.config.exit_retry_interval;
        let mut flushed_ids = Vec::new();
        for (&sid, entry) in &mut self.exit_outbox {
            if entry.next_retry_at <= now {
                entry.next_retry_at = now + retry_interval;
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

    fn prune_expired_tombstones(&mut self, now: Instant) {
        if self.tombstones.len() >= 1024 {
            self.tombstones.retain(|_, exp| *exp > now);
        }
    }

    fn alloc_worker_corr_id(&mut self) -> u64 {
        let id = self.next_worker_corr_id;
        self.next_worker_corr_id = self.next_worker_corr_id.wrapping_add(1);
        id
    }
}

enum InboundEvent {
    Frame(FrameHeader, WorkerMessage),
    Disconnected,
    Error(io::Error),
}

/// Connect to the control plane, complete one-round-trip `join`, and run the
/// null-worker protocol loop until EOF/disconnect.
pub fn run_null_worker(config: NullWorkerConfig) -> Result<(), String> {
    // Bind our advertised listen socket first so `--listen 127.0.0.1:0` resolves
    // to a real ephemeral address and remains reserved while the worker runs.
    let _listener = TcpListener::bind(&config.listen_addr)
        .map_err(|e| format!("bind listen address `{}`: {e}", config.listen_addr))?;
    let bound_listen = _listener
        .local_addr()
        .map_err(|e| format!("read bound listen address: {e}"))?
        .to_string();

    let mut stream = TcpStream::connect(&config.control_plane)
        .map_err(|e| format!("connect control plane `{}`: {e}", config.control_plane))?;
    stream
        .set_nodelay(true)
        .map_err(|e| format!("set TCP_NODELAY: {e}"))?;

    // 1. One-round-trip join.
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: config.identity.clone(),
        listen_addr: bound_listen.clone(),
        probe: config.host_probe(),
    });
    write_frame(&mut stream, 1, &join_req).map_err(|e| format!("send JoinRequest: {e}"))?;

    let join_resp =
        match read_frame_or_eof(&mut stream).map_err(|e| format!("read JoinResponse: {e}"))? {
            Some((_, WorkerMessage::JoinResponse(resp))) => resp,
            Some((_, other)) => {
                return Err(format!(
                    "expected JoinResponse from control plane, got {other:?}"
                ));
            }
            None => return Ok(()),
        };

    let mut state = NullWorkerState::new(config, bound_listen, &join_resp);

    // 2. Spawn dedicated reader thread so reads and writes never block each other.
    let mut read_stream = stream
        .try_clone()
        .map_err(|e| format!("clone control-plane socket: {e}"))?;
    let (tx, rx) = mpsc::channel::<InboundEvent>();
    let reader = thread::spawn(move || {
        loop {
            match read_frame_or_eof(&mut read_stream) {
                Ok(Some((hdr, msg))) => {
                    if tx.send(InboundEvent::Frame(hdr, msg)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = tx.send(InboundEvent::Disconnected);
                    break;
                }
                Err(e) => {
                    let _ = tx.send(InboundEvent::Error(e));
                    break;
                }
            }
        }
    });

    // 3. Main actor / timer loop.
    let mut out = Vec::with_capacity(16);
    let mut write_buf = Vec::with_capacity(512);
    let result: Result<(), String> = loop {
        let now = Instant::now();
        state.poll_timers(now, &mut out);
        if let Err(e) = flush_outbound(&mut stream, &mut out, &mut write_buf) {
            if is_disconnect_err(&e) {
                break Ok(());
            }
            break Err(format!("write control-plane frame: {e}"));
        }

        let event = match state.next_timer_deadline() {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(ev) => Some(ev),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(()),
                }
            }
            None => match rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => break Ok(()),
            },
        };

        if let Some(ev) = event {
            match ev {
                InboundEvent::Frame(hdr, msg) => {
                    state.handle_message(hdr, msg, Instant::now(), &mut out);
                    if let Err(e) = flush_outbound(&mut stream, &mut out, &mut write_buf) {
                        if is_disconnect_err(&e) {
                            break Ok(());
                        }
                        break Err(format!("write control-plane frame: {e}"));
                    }
                }
                InboundEvent::Disconnected => break Ok(()),
                InboundEvent::Error(e) => break Err(format!("read control-plane frame: {e}")),
            }
        }
    };

    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = reader.join();
    result
}

fn flush_outbound(
    stream: &mut TcpStream,
    out: &mut Vec<OutboundFrame>,
    write_buf: &mut Vec<u8>,
) -> io::Result<()> {
    if out.is_empty() {
        return Ok(());
    }
    write_buf.clear();
    for frame in out.drain(..) {
        let encoded = frame
            .message
            .encode_frame(frame.correlation_id)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        write_buf.extend_from_slice(&encoded);
    }
    stream.write_all(write_buf)
}

fn write_frame(stream: &mut TcpStream, correlation_id: u64, msg: &WorkerMessage) -> io::Result<()> {
    let encoded = msg
        .encode_frame(correlation_id)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    stream.write_all(&encoded)
}

/// Read one complete `WorkerMessage` frame from `stream`, returning `Ok(None)` on
/// clean EOF or peer disconnect at a frame boundary.
pub fn read_frame_or_eof(
    stream: &mut TcpStream,
) -> io::Result<Option<(FrameHeader, WorkerMessage)>> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read = 0usize;
    while read < hdr_buf.len() {
        match stream.read(&mut hdr_buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated frame header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if read == 0 && is_disconnect_err(&e) => return Ok(None),
            Err(e) => return Err(e),
        }
    }

    let hdr = FrameHeader::decode(&hdr_buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame payload_len {payload_len} exceeds max {MAX_FRAME_PAYLOAD}"),
        ));
    }

    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload)?;
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some((hdr, msg)))
}

fn is_disconnect_err(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
    )
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::{BlobId, SpawnMode, SpawnSource};

    fn make_state(cfg: NullWorkerConfig) -> NullWorkerState {
        let join = JoinResponse {
            negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0; 32],
            telemetry_interval_ms: 500,
        };
        NullWorkerState::new(cfg, "127.0.0.1:9000".to_owned(), &join)
    }

    fn sample_item(req_byte: u8, seq: u64, attempt: u32, cpu: u32, mem: u32) -> SpawnItem {
        SpawnItem {
            request_id: [req_byte; 16],
            job_id: JobId::new(0, seq),
            attempt: Attempt(attempt),
            epoch: PlacementEpoch(1),
            source: SpawnSource::Manifest {
                manifest: BlobId::ZERO,
                spec: BlobId::ZERO,
            },
            mode: SpawnMode::Clone,
            limits: JobLimits {
                cpu_millis: cpu,
                memory_mib: mem,
            },
            deadline_unix_ms: 4_000_000_000_000,
        }
    }

    fn hdr(corr: u64) -> FrameHeader {
        FrameHeader {
            version: 1,
            msg_type: 0,
            payload_len: 0,
            correlation_id: corr,
        }
    }

    #[test]
    fn fences_stale_lease_and_leader_terms_without_polluting_high_water_mark() {
        let mut st = make_state(NullWorkerConfig::default());
        let now = Instant::now();
        let mut out = Vec::new();

        // Stale LeaseTerm with huge LeaderTerm must be refused with StaleLeaseTerm
        // and MUST NOT advance highest_leader_term.
        st.handle_message(
            hdr(1),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(99),
                lease_term: LeaseTerm(2),
                items: vec![sample_item(1, 1, 1, 500, 128)],
            }),
            now,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
        ));
        assert_eq!(st.highest_leader_term(), LeaderTerm(0));
        out.clear();

        // Valid LeaderTerm(5) advances high-water mark and admits.
        st.handle_message(
            hdr(2),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(5),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(1, 1, 1, 500, 128)],
            }),
            now,
            &mut out,
        );
        assert_eq!(st.highest_leader_term(), LeaderTerm(5));
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        assert!(matches!(out[1].message, WorkerMessage::SpawnReadyEvent(_)));
        out.clear();

        // Stale LeaderTerm(4) is refused with StaleLeaderTerm.
        st.handle_message(
            hdr(3),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(4),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(2, 2, 1, 500, 128)],
            }),
            now,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaderTerm)
        ));
    }

    #[test]
    fn enforces_capacity_cpu_memory_and_idempotency() {
        let cfg = NullWorkerConfig {
            capacity: 2,
            cpu_millis: Some(1000),
            memory_mib: Some(256),
            ..NullWorkerConfig::default()
        };
        let mut st = make_state(cfg);
        let now = Instant::now();
        let mut out = Vec::new();

        // Admit item 1 (600m CPU, 128 MiB).
        st.handle_message(
            hdr(1),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(1, 1, 1, 600, 128)],
            }),
            now,
            &mut out,
        );
        assert_eq!(st.active_count(), 1);
        out.clear();

        // Duplicate spawn of item 1 does NOT double-count capacity.
        st.handle_message(
            hdr(2),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(1, 1, 1, 600, 128)],
            }),
            now,
            &mut out,
        );
        assert_eq!(st.active_count(), 1);
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        out.clear();

        // Item 2 exceeds CPU budget (600 + 500 > 1000) -> NoCapacity.
        st.handle_message(
            hdr(3),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(2, 2, 1, 500, 64)],
            }),
            now,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
        ));
        out.clear();

        // Item 3 exceeds memory budget (128 + 200 > 256) -> NoCapacity.
        st.handle_message(
            hdr(4),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(3, 3, 1, 200, 200)],
            }),
            now,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
        ));
        out.clear();

        // Item 4 fits (400m CPU, 128 MiB) -> Admitted, now at capacity == 2.
        st.handle_message(
            hdr(5),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(4, 4, 1, 400, 128)],
            }),
            now,
            &mut out,
        );
        assert_eq!(st.active_count(), 2);
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        out.clear();

        // Item 5 with 0 resources still refused because active count == capacity (2).
        st.handle_message(
            hdr(6),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(5, 5, 1, 0, 0)],
            }),
            now,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
        ));
    }

    #[test]
    fn tombstone_blocks_until_deadline_expiry() {
        let cfg = NullWorkerConfig {
            tombstone_ttl: Duration::from_millis(100),
            ..NullWorkerConfig::default()
        };
        let mut st = make_state(cfg);
        let t0 = Instant::now();
        let mut out = Vec::new();

        // Cancel unknown request -> Cancelled + tombstone.
        st.handle_message(
            hdr(1),
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                request_id: [9; 16],
                attempt: Attempt(1),
                deadline_unix_ms: 4_000_000_000_000,
            }),
            t0,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
        ));
        out.clear();

        // Spawn before expiry -> Tombstoned.
        st.handle_message(
            hdr(2),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(9, 10, 1, 100, 64)],
            }),
            t0 + Duration::from_millis(50),
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ));
        out.clear();

        // Spawn after tombstone deadline expires -> Admitted.
        st.handle_message(
            hdr(3),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(9, 10, 1, 100, 64)],
            }),
            t0 + Duration::from_millis(150),
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
    }

    #[test]
    fn exit_report_retries_until_exit_ack_and_delayed_ready_is_non_blocking() {
        let cfg = NullWorkerConfig {
            startup_delay: Duration::from_millis(40),
            exit_retry_interval: Duration::from_millis(50),
            ..NullWorkerConfig::default()
        };
        let mut st = make_state(cfg);
        let t0 = Instant::now();
        let mut out = Vec::new();

        // Batch of 2 items -> both admit immediately without waiting for startup_delay.
        st.handle_message(
            hdr(1),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(1, 1, 1, 100, 64), sample_item(2, 2, 1, 100, 64)],
            }),
            t0,
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0].message, WorkerMessage::SpawnAdmitReply(_)));
        assert!(matches!(out[1].message, WorkerMessage::SpawnAdmitReply(_)));
        out.clear();

        // Terminate sandbox 1 BEFORE its startup delay expires -> Delivered + ExitReport,
        // and its delayed ready event is suppressed!
        st.handle_message(
            hdr(2),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(0, 1),
                epoch: PlacementEpoch(1),
                grace_ms: 500,
            }),
            t0 + Duration::from_millis(10),
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert!(matches!(
            out[0].message,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
        ));
        assert!(matches!(
            out[1].message,
            WorkerMessage::ExitReport(r) if r.record.job_id == JobId::new(0, 1)
        ));
        assert_eq!(st.pending_exits_count(), 1);
        out.clear();

        // At t0 + 45ms: only sandbox 2 emits SpawnReadyEvent (sandbox 1 already exited).
        st.poll_timers(t0 + Duration::from_millis(45), &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnReadyEvent(ref r)
                if r.job_id == JobId::new(0, 2)
                    && matches!(r.outcome, ReadyOutcome::Ready { .. })
        ));
        out.clear();

        // At t0 + 65ms: ExitReport for sandbox 1 is retried (10ms + 50ms = 60ms).
        st.poll_timers(t0 + Duration::from_millis(65), &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].message,
            WorkerMessage::ExitReport(r) if r.record.job_id == JobId::new(0, 1)
        ));
        out.clear();

        // Send ExitAck -> outbox clears and no further retries fire.
        st.handle_message(
            hdr(3),
            WorkerMessage::ExitAck {
                job_id: JobId::new(0, 1),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
            t0 + Duration::from_millis(70),
            &mut out,
        );
        assert_eq!(st.pending_exits_count(), 0);
        st.poll_timers(t0 + Duration::from_millis(500), &mut out);
        assert!(out.is_empty());
    }
}
