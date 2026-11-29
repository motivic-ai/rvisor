//! Protocol null worker (`rvisor-bench null-worker`, Package N5).
//!
//! Speaks the exact `rvisor_protocol::WorkerMessage` framed TCP wire protocol
//! without launching real wardens so the control plane can be stress-tested
//! independently of the sandbox runtime. Enforces real worker fencing
//! (`LeaseTerm`, `LeaderTerm`, `PlacementEpoch`), draining state, capacity
//! limits, `(request_id, attempt)` idempotency and tombstones with deadline
//! expiry, non-blocking per-item `SpawnAdmitReply` + `SpawnReadyEvent`, and
//! `ExitReport` retry until `ExitAck`.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelResponse, CancelStatus, DrainRequest,
    DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader, HostArch, HostProbe, JobId,
    JobLimits, JoinRequest, JoinResponse, LeaderTerm, LeaseTerm, MAX_FRAME_PAYLOAD_LEN,
    PlacementEpoch, RECORD_VERSION, ReadyOutcome, RefusalReason, RequestId, SpawnAdmitReply,
    SpawnBatch, SpawnItem, SpawnReadyEvent, TerminateRequest, TerminateResponse, TerminateStatus,
    WorkerId, WorkerMessage, is_supported_version,
};

/// Initial tombstone count threshold before running an expiration scan.
const INITIAL_TOMBSTONE_PRUNE_THRESHOLD: usize = 1024;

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

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct TombstoneExpiry {
    /// Wall-clock expiry in Unix ms (active while `now_ms < unix_ms`), set by non-zero
    /// `CancelRequest.deadline_unix_ms`.
    unix_ms: Option<u64>,
    /// Monotonic expiry instant (active while `now < mono`), set when
    /// `CancelRequest.deadline_unix_ms == 0` falls back to `tombstone_ttl`.
    mono: Option<Instant>,
}

impl TombstoneExpiry {
    fn is_active(&self, now: Instant, now_ms: u64) -> bool {
        self.unix_ms.is_some_and(|dl| now_ms < dl) || self.mono.is_some_and(|dl| now < dl)
    }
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
    negotiated_protocol_version: u16,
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
    tombstones: HashMap<(RequestId, Attempt), TombstoneExpiry>,
    next_tombstone_prune_at: usize,
    tombstone_prune_scans: u64,
    pending_ready: BinaryHeap<Reverse<PendingReady>>,
    ready_seq: u64,
    exit_outbox: HashMap<JobId, OutboxEntry>,
    exit_retry_heap: BinaryHeap<Reverse<(Instant, JobId)>>,
    next_worker_corr_id: u64,
}

impl NullWorkerState {
    /// Construct worker state after receiving and validating [`JoinResponse`].
    pub fn new(
        config: NullWorkerConfig,
        advertised_listen_addr: String,
        join_resp: &JoinResponse,
    ) -> Result<Self, String> {
        if !is_supported_version(join_resp.negotiated_protocol_version) {
            return Err(format!(
                "control plane negotiated unsupported protocol version {}",
                join_resp.negotiated_protocol_version
            ));
        }
        Ok(Self {
            config,
            advertised_listen_addr,
            negotiated_protocol_version: join_resp.negotiated_protocol_version,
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
        now_ms: u64,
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
        now_ms: u64,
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

    fn handle_terminate(
        &mut self,
        correlation_id: u64,
        req: TerminateRequest,
        now: Instant,
        now_ms: u64,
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
                    exited_at_unix_ms: now_ms,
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
            let status = match req.epoch.cmp(&exited.epoch) {
                Ordering::Less => TerminateStatus::StaleTerm,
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
    fn tombstone_prune_scans(&self) -> u64 {
        self.tombstone_prune_scans
    }

    #[cfg(test)]
    fn tombstone_count(&self) -> usize {
        self.tombstones.len()
    }

    fn alloc_worker_corr_id(&mut self) -> u64 {
        let id = self.next_worker_corr_id;
        self.next_worker_corr_id = self.next_worker_corr_id.wrapping_add(1);
        id
    }
}

enum InboundEvent {
    Frame(FrameHeader, WorkerMessage),
    DirectFrame {
        hdr: FrameHeader,
        msg: WorkerMessage,
        reply_tx: mpsc::SyncSender<Vec<OutboundFrame>>,
    },
    Disconnected,
    Error(io::Error),
}

const DIRECT_PEER_TIMEOUT: Duration = Duration::from_secs(5);
const DIRECT_PEER_POLL: Duration = Duration::from_millis(50);
const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);

/// Connect to the control plane, complete one-round-trip `join`, and run the
/// null-worker protocol loop until EOF/disconnect.
pub fn run_null_worker(config: NullWorkerConfig) -> Result<(), String> {
    // Bind our advertised listen socket first so `--listen 127.0.0.1:0` resolves
    // to a real ephemeral address and accepts direct API TerminateRequest calls.
    let listener = TcpListener::bind(&config.listen_addr)
        .map_err(|e| format!("bind listen address `{}`: {e}", config.listen_addr))?;
    let bound_listen = listener
        .local_addr()
        .map_err(|e| format!("read bound listen address: {e}"))?
        .to_string();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set listener nonblocking: {e}"))?;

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

    let mut state = NullWorkerState::new(config, bound_listen, &join_resp)?;
    let negotiated_protocol_version = state.negotiated_protocol_version();

    // 2. Spawn dedicated reader thread so reads and writes never block each other.
    let mut read_stream = stream
        .try_clone()
        .map_err(|e| format!("clone control-plane socket: {e}"))?;
    let (tx, rx) = mpsc::channel::<InboundEvent>();
    let cp_tx = tx.clone();
    let reader = thread::spawn(move || {
        loop {
            match read_frame_or_eof(&mut read_stream) {
                Ok(Some((hdr, msg))) => {
                    if cp_tx.send(InboundEvent::Frame(hdr, msg)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = cp_tx.send(InboundEvent::Disconnected);
                    break;
                }
                Err(e) => {
                    let _ = cp_tx.send(InboundEvent::Error(e));
                    break;
                }
            }
        }
    });

    // 2b. Accept direct inbound control calls (e.g. `rvisor-infra-api` sending
    //     `WorkerMessage::TerminateRequest` directly to `listen_addr`).
    let stop_listener = Arc::new(AtomicBool::new(false));
    let listener_stop = Arc::clone(&stop_listener);
    let direct_tx = tx;
    let listen_thread = thread::spawn(move || {
        while !listener_stop.load(AtomicOrdering::Acquire) {
            match listener.accept() {
                Ok((mut peer, _)) => {
                    let _ = peer.set_nonblocking(false);
                    let _ = peer.set_nodelay(true);
                    let _ = peer.set_read_timeout(Some(DIRECT_PEER_POLL));
                    let _ = peer.set_write_timeout(Some(DIRECT_PEER_TIMEOUT));
                    let mut peer_buf = Vec::with_capacity(256);
                    let mut idle_deadline = Instant::now() + DIRECT_PEER_TIMEOUT;
                    while !listener_stop.load(AtomicOrdering::Acquire) {
                        if Instant::now() >= idle_deadline {
                            break;
                        }
                        let mut first_byte = [0u8; 1];
                        match peer.read(&mut first_byte) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::WouldBlock
                                        | ErrorKind::TimedOut
                                        | ErrorKind::Interrupted
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                        let _ = peer.set_read_timeout(Some(DIRECT_PEER_TIMEOUT));
                        let frame_res = read_frame_after_first_byte(&mut peer, first_byte[0]);
                        let _ = peer.set_read_timeout(Some(DIRECT_PEER_POLL));
                        idle_deadline = Instant::now() + DIRECT_PEER_TIMEOUT;
                        match frame_res {
                            Ok((hdr, msg)) => {
                                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                                if direct_tx
                                    .send(InboundEvent::DirectFrame { hdr, msg, reply_tx })
                                    .is_err()
                                {
                                    break;
                                }
                                match reply_rx.recv_timeout(DIRECT_PEER_TIMEOUT) {
                                    Ok(mut replies) => {
                                        if flush_outbound(
                                            &mut peer,
                                            hdr.version,
                                            &mut replies,
                                            &mut peer_buf,
                                        )
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let _ = peer.shutdown(Shutdown::Both);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(ACCEPT_POLL_SLEEP);
                }
                Err(_) => {
                    if listener_stop.load(AtomicOrdering::Acquire) {
                        break;
                    }
                    thread::sleep(ACCEPT_POLL_SLEEP);
                }
            }
        }
    });

    // 3. Main actor / timer loop.
    let mut out = Vec::with_capacity(16);
    let mut direct_out = Vec::with_capacity(4);
    let mut write_buf = Vec::with_capacity(512);
    let result: Result<(), String> = loop {
        let now = Instant::now();
        state.poll_timers(now, &mut out);
        if let Err(e) = flush_outbound(
            &mut stream,
            negotiated_protocol_version,
            &mut out,
            &mut write_buf,
        ) {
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
                    if let Err(e) = flush_outbound(
                        &mut stream,
                        negotiated_protocol_version,
                        &mut out,
                        &mut write_buf,
                    ) {
                        if is_disconnect_err(&e) {
                            break Ok(());
                        }
                        break Err(format!("write control-plane frame: {e}"));
                    }
                }
                InboundEvent::DirectFrame { hdr, msg, reply_tx } => {
                    direct_out.clear();
                    state.handle_message(hdr, msg, Instant::now(), &mut direct_out);
                    let mut replies = Vec::with_capacity(1);
                    for frame in direct_out.drain(..) {
                        if matches!(
                            frame.message,
                            WorkerMessage::TerminateResponse(_)
                                | WorkerMessage::CancelResponse(_)
                                | WorkerMessage::DrainResponse(_)
                                | WorkerMessage::SpawnAdmitReply(_)
                        ) && frame.correlation_id == hdr.correlation_id
                        {
                            replies.push(frame);
                        } else {
                            out.push(frame);
                        }
                    }
                    let _ = reply_tx.send(replies);
                    if let Err(e) = flush_outbound(
                        &mut stream,
                        negotiated_protocol_version,
                        &mut out,
                        &mut write_buf,
                    ) {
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

    stop_listener.store(true, AtomicOrdering::Release);
    let _ = stream.shutdown(Shutdown::Both);
    let _ = reader.join();
    let _ = listen_thread.join();
    result
}

fn flush_outbound(
    stream: &mut TcpStream,
    protocol_version: u16,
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
            .encode_frame_with_version(protocol_version, frame.correlation_id)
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

    decode_frame_from_header(stream, &hdr_buf).map(Some)
}

fn read_frame_after_first_byte(
    stream: &mut TcpStream,
    first_byte: u8,
) -> io::Result<(FrameHeader, WorkerMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    hdr_buf[0] = first_byte;
    stream.read_exact(&mut hdr_buf[1..])?;
    decode_frame_from_header(stream, &hdr_buf)
}

fn decode_frame_from_header(
    stream: &mut TcpStream,
    hdr_buf: &[u8; FrameHeader::WIRE_LEN],
) -> io::Result<(FrameHeader, WorkerMessage)> {
    let hdr = FrameHeader::decode(hdr_buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    let max_payload = MAX_FRAME_PAYLOAD_LEN as usize;
    if payload_len > max_payload {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame payload_len {payload_len} exceeds max {max_payload}"),
        ));
    }

    let mut payload = Vec::with_capacity(payload_len.min(64 * 1024));
    let n = stream.take(payload_len as u64).read_to_end(&mut payload)?;
    if n != payload_len {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            format!("truncated frame payload: read {n} of {payload_len} bytes"),
        ));
    }
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok((hdr, msg))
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
        NullWorkerState::new(cfg, "127.0.0.1:9000".to_owned(), &join).unwrap()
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
        let base_ms = 2_000_000_000_000u64;
        let mut out = Vec::new();

        // 1. Zero deadline_unix_ms falls back to monotonic tombstone_ttl.
        st.handle_message_at(
            hdr(1),
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                request_id: [9; 16],
                attempt: Attempt(1),
                deadline_unix_ms: 0,
            }),
            t0,
            base_ms,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
        ));
        out.clear();

        // Spawn before fallback TTL expiry -> Tombstoned.
        let mut zero_dl_item = sample_item(9, 10, 1, 100, 64);
        zero_dl_item.deadline_unix_ms = 0;
        st.handle_message_at(
            hdr(2),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![zero_dl_item],
            }),
            t0 + Duration::from_millis(50),
            base_ms + 50,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ));
        out.clear();

        // Duplicate zero-deadline cancel at t0 + 60ms extends monotonic expiry to t0 + 160ms.
        st.handle_message_at(
            hdr(3),
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                request_id: [9; 16],
                attempt: Attempt(1),
                deadline_unix_ms: 0,
            }),
            t0 + Duration::from_millis(60),
            base_ms + 60,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
        ));
        out.clear();

        // Still tombstoned at t0 + 120ms (< t0 + 160ms).
        st.handle_message_at(
            hdr(4),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![zero_dl_item],
            }),
            t0 + Duration::from_millis(120),
            base_ms + 120,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ));
        out.clear();

        // After t0 + 160ms expires -> Admitted (since item.deadline_unix_ms == 0).
        st.handle_message_at(
            hdr(5),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![zero_dl_item],
            }),
            t0 + Duration::from_millis(170),
            base_ms + 170,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        out.clear();

        // 2. Non-zero deadline_unix_ms honors wall-clock deadline (longer than tombstone_ttl).
        let cancel_deadline = base_ms + 5_000;
        st.handle_message_at(
            hdr(6),
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                request_id: [11; 16],
                attempt: Attempt(1),
                deadline_unix_ms: cancel_deadline,
            }),
            t0,
            base_ms,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
        ));
        out.clear();

        // Duplicate cancel with EARLIER deadline must preserve the later deadline.
        st.handle_message_at(
            hdr(7),
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                request_id: [11; 16],
                attempt: Attempt(1),
                deadline_unix_ms: base_ms + 1_000,
            }),
            t0,
            base_ms,
            &mut out,
        );
        out.clear();

        // Even after monotonic tombstone_ttl (100ms) and earlier deadline (1000ms) have passed,
        // the tombstone remains active until cancel_deadline (5000ms).
        let mut live_item = sample_item(11, 11, 1, 100, 64);
        live_item.deadline_unix_ms = base_ms + 10_000;
        st.handle_message_at(
            hdr(8),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![live_item],
            }),
            t0 + Duration::from_secs(2),
            base_ms + 2_000,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ));
        out.clear();

        // Delayed original spawn carrying the original expired deadline_unix_ms CANNOT bypass
        // an expired tombstone.
        let mut delayed_item = sample_item(11, 11, 1, 100, 64);
        delayed_item.deadline_unix_ms = cancel_deadline;
        st.handle_message_at(
            hdr(9),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![delayed_item],
            }),
            t0 + Duration::from_secs(6),
            cancel_deadline + 1,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ));
        out.clear();

        // Even without any prior cancel, a fresh spawn whose non-zero deadline_unix_ms <= now_ms
        // is refused as Tombstoned.
        let mut expired_fresh = sample_item(12, 12, 1, 100, 64);
        expired_fresh.deadline_unix_ms = cancel_deadline;
        st.handle_message_at(
            hdr(10),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![expired_fresh],
            }),
            t0 + Duration::from_secs(6),
            cancel_deadline,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ));
    }

    #[test]
    fn negotiated_protocol_version_validated_on_join_and_used_for_outbound_frames() {
        // 1. State construction rejects unsupported negotiated_protocol_version.
        let bad_join = JoinResponse {
            negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION + 1,
            worker_id: 1,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0; 32],
            telemetry_interval_ms: 500,
        };
        let err = NullWorkerState::new(
            NullWorkerConfig::default(),
            "127.0.0.1:9000".to_owned(),
            &bad_join,
        )
        .unwrap_err();
        assert!(
            err.contains("unsupported protocol version"),
            "unexpected error: {err}"
        );

        // 2. run_null_worker fails join when control plane replies with unsupported version (0 or 99).
        for bad_ver in [0u16, 99u16] {
            let cp = TcpListener::bind("127.0.0.1:0").unwrap();
            let cp_addr = cp.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut conn, _) = cp.accept().unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let (hdr, msg) = read_frame_or_eof(&mut conn).unwrap().unwrap();
                assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
                let resp = WorkerMessage::JoinResponse(JoinResponse {
                    negotiated_protocol_version: bad_ver,
                    worker_id: 1,
                    lease_term: LeaseTerm(1),
                    lease_duration_ms: 30_000,
                    fence_margin_ms: 5_000,
                    tunnel_key: [0; 32],
                    telemetry_interval_ms: 500,
                });
                write_frame(&mut conn, hdr.correlation_id, &resp).unwrap();
            });

            let res = run_null_worker(NullWorkerConfig {
                control_plane: cp_addr.to_string(),
                ..NullWorkerConfig::default()
            });
            server.join().unwrap();
            let err = res.expect_err("expected join to fail on unsupported version");
            assert!(
                err.contains("unsupported protocol version"),
                "unexpected join error for version {bad_ver}: {err}"
            );
        }

        // 3. Valid negotiated version succeeds and is stamped on outbound frame headers.
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_addr = cp.local_addr().unwrap();
        let negotiated = rvisor_protocol::PROTOCOL_VERSION;
        let server = thread::spawn(move || {
            let (mut conn, _) = cp.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (hdr, msg) = read_frame_or_eof(&mut conn).unwrap().unwrap();
            assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
            let resp = WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: negotiated,
                worker_id: 7,
                lease_term: LeaseTerm(2),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0; 32],
                telemetry_interval_ms: 500,
            });
            write_frame(&mut conn, hdr.correlation_id, &resp).unwrap();

            let drain = WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(2),
                deadline_ms: 5_000,
            });
            write_frame(&mut conn, 42, &drain).unwrap();
            let (reply_hdr, reply_msg) = read_frame_or_eof(&mut conn).unwrap().unwrap();
            assert_eq!(reply_hdr.version, negotiated);
            assert_eq!(reply_hdr.correlation_id, 42);
            assert!(matches!(
                reply_msg,
                WorkerMessage::DrainResponse(r) if r.accepted
            ));
        });

        run_null_worker(NullWorkerConfig {
            control_plane: cp_addr.to_string(),
            ..NullWorkerConfig::default()
        })
        .expect("valid negotiated version should run cleanly");
        server.join().unwrap();

        // 4. flush_outbound encodes with the passed protocol_version (not hardcoded PROTOCOL_VERSION).
        let sink = TcpListener::bind("127.0.0.1:0").unwrap();
        let sink_addr = sink.local_addr().unwrap();
        let mut client = TcpStream::connect(sink_addr).unwrap();
        let (_peer, _) = sink.accept().unwrap();
        let mut out = vec![OutboundFrame {
            correlation_id: 1,
            message: WorkerMessage::DrainResponse(DrainResponse {
                worker_id: 1,
                active_jobs: 0,
                pending_exits: 0,
                accepted: true,
            }),
        }];
        let mut write_buf = Vec::new();
        let err = flush_outbound(&mut client, 99, &mut out, &mut write_buf)
            .expect_err("flush_outbound must reject unsupported version rather than hardcoding");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn tombstone_pruning_ratchets_threshold_without_quadratic_rescans() {
        let mut st = make_state(NullWorkerConfig::default());
        let t0 = Instant::now();
        let base_ms = 2_000_000_000_000u64;
        let mut out = Vec::new();

        // Insert 5,000 active tombstones (far above 1024). With a fixed >= 1024 threshold,
        // this would trigger ~3,977 full-map scans; with ratcheting it triggers only 3 scans
        // (at 1024, 2048, and 4096).
        for i in 0u32..5_000 {
            let mut req_id = [0u8; 16];
            req_id[0..4].copy_from_slice(&i.to_le_bytes());
            st.handle_message_at(
                hdr(u64::from(i) + 1),
                WorkerMessage::CancelRequest(CancelRequest {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(3),
                    request_id: req_id,
                    attempt: Attempt(1),
                    deadline_unix_ms: base_ms + 10_000,
                }),
                t0,
                base_ms,
                &mut out,
            );
            out.clear();
        }

        assert_eq!(st.tombstone_count(), 5_000);
        assert!(
            st.tombstone_prune_scans() <= 4,
            "expected O(log N) prune scans, got {}",
            st.tombstone_prune_scans()
        );

        // Once the first 5,000 tombstones expire and new cancels reach the ratcheted
        // threshold (8192), pruning reclaims the expired entries cleanly.
        let expired_ms = base_ms + 20_000;
        for i in 5_000u32..8_200 {
            let mut req_id = [0u8; 16];
            req_id[0..4].copy_from_slice(&i.to_le_bytes());
            st.handle_message_at(
                hdr(u64::from(i) + 1),
                WorkerMessage::CancelRequest(CancelRequest {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(3),
                    request_id: req_id,
                    attempt: Attempt(1),
                    deadline_unix_ms: expired_ms + 10_000,
                }),
                t0 + Duration::from_secs(20),
                expired_ms,
                &mut out,
            );
            out.clear();
        }
        assert_eq!(st.tombstone_count(), 3_200);
    }

    #[test]
    fn terminate_on_exited_job_distinguishes_less_equal_and_greater_epoch() {
        let mut st = make_state(NullWorkerConfig::default());
        let now = Instant::now();
        let now_ms = 2_000_000_000_000u64;
        let mut out = Vec::new();

        // Spawn job at epoch 2.
        let mut item = sample_item(1, 42, 1, 100, 64);
        item.epoch = PlacementEpoch(2);
        st.handle_message_at(
            hdr(1),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![item],
            }),
            now,
            now_ms,
            &mut out,
        );
        out.clear();

        // Terminate at epoch 2 -> Delivered.
        st.handle_message_at(
            hdr(2),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(0, 42),
                epoch: PlacementEpoch(2),
                grace_ms: 500,
            }),
            now,
            now_ms,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
        ));
        out.clear();

        // Terminate exited job with req.epoch < exited.epoch -> StaleTerm.
        st.handle_message_at(
            hdr(3),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(0, 42),
                epoch: PlacementEpoch(1),
                grace_ms: 500,
            }),
            now,
            now_ms,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::StaleTerm
        ));
        out.clear();

        // Terminate exited job with req.epoch == exited.epoch -> AlreadyExited.
        st.handle_message_at(
            hdr(4),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(0, 42),
                epoch: PlacementEpoch(2),
                grace_ms: 500,
            }),
            now,
            now_ms,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::AlreadyExited
        ));
        out.clear();

        // Terminate exited job with req.epoch > exited.epoch -> NotFound.
        st.handle_message_at(
            hdr(5),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(0, 42),
                epoch: PlacementEpoch(3),
                grace_ms: 500,
            }),
            now,
            now_ms,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::NotFound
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
