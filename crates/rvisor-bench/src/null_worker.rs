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
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, CancelRequest, CancelResponse, CancelStatus, DrainRequest,
    DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader, HostArch, HostProbe, JobId,
    JobLimits, JoinRequest, JoinResponse, LeaderTerm, LeaseRenewRequest, LeaseRenewResponse,
    LeaseTerm, MAX_FRAME_PAYLOAD_LEN, PlacementEpoch, RECORD_VERSION, ReadyOutcome, RefusalReason,
    RequestId, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnReadyEvent, TerminateRequest,
    TerminateResponse, TerminateStatus, WardenExecResult, WorkerExecResponse, WorkerId,
    WorkerMessage, is_supported_version,
};

/// Initial tombstone count threshold before running an expiration scan.
const INITIAL_TOMBSTONE_PRUNE_THRESHOLD: usize = 1024;

/// Maximum number of exited sandbox records retained for duplicate cancel/terminate
/// answers so sustained high-throughput stress runs keep bounded memory.
const MAX_EXITED_HISTORY: usize = 262_144;

/// Maximum number of in-flight `LeaseRenewRequest` timestamps retained for
/// exact `correlation_id -> sent_at` matching.
const MAX_PENDING_LEASE_RENEWS: usize = 32;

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
            vivid: false,
            vivid_partial_restore: false,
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
            gpu_classes: Vec::new(),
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StaleReason {
    SelfFenced,
    LeaseTerm,
    LeaseExpired,
    LeaderTerm,
    PlacementEpoch,
}

impl StaleReason {
    const ALL: [Self; 5] = [
        Self::SelfFenced,
        Self::LeaseTerm,
        Self::LeaseExpired,
        Self::LeaderTerm,
        Self::PlacementEpoch,
    ];
}

const SAMPLES_PER_REASON: u64 = 5;
const MAX_DIAGNOSTIC_LINES: usize = 64;

#[derive(Debug, Default)]
struct Diagnostics {
    lines: Vec<String>,
    dropped_lines: u64,
    refusals: [u64; StaleReason::ALL.len()],
    renewals: [u64; RenewalReason::ALL.len()],
}

#[derive(Clone, Copy)]
enum RenewalReason {
    WrongWorker,
    SelfFenced,
    UnknownCorrelation,
    Refused,
    StaleTerm,
    InvalidWindow,
}

impl RenewalReason {
    const ALL: [Self; 6] = [
        Self::WrongWorker,
        Self::SelfFenced,
        Self::UnknownCorrelation,
        Self::Refused,
        Self::StaleTerm,
        Self::InvalidWindow,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::WrongWorker => "wrong_worker",
            Self::SelfFenced => "self_fenced",
            Self::UnknownCorrelation => "unknown_correlation",
            Self::Refused => "refused",
            Self::StaleTerm => "stale_term",
            Self::InvalidWindow => "invalid_window",
        }
    }
}

impl Diagnostics {
    fn record(&mut self, line: fmt::Arguments<'_>) {
        if self.lines.len() < MAX_DIAGNOSTIC_LINES {
            self.lines.push(line.to_string());
        } else {
            self.dropped_lines = self.dropped_lines.saturating_add(1);
        }
    }

    fn log_totals(&self, stderr: &mut impl Write, worker: impl fmt::Display, elapsed: Duration) {
        use fmt::Write;
        let mut line = String::from("refusals");
        for reason in StaleReason::ALL {
            let _ = write!(line, " {reason:?}={}", self.refusals[reason as usize]);
        }
        log_line(stderr, &worker, elapsed, &line);
        line.clear();
        line.push_str("diagnostics");
        for reason in RenewalReason::ALL {
            let _ = write!(
                line,
                " renewal_{}={}",
                reason.label(),
                self.renewals[reason as usize]
            );
        }
        let _ = write!(line, " dropped_lines={}", self.dropped_lines);
        log_line(stderr, worker, elapsed, line);
    }
}

fn optional(value: Option<impl fmt::Display>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

/// Post-join frames handed to control-plane flushes, grouped by wire message.
#[derive(Debug, Default)]
struct FrameTotals {
    /// LeaseRenewRequest frames.
    renewals: u64,
    /// SpawnAdmitReply frames, including refusals and duplicate replies.
    admits: u64,
    /// SpawnReadyEvent frames.
    readies: u64,
    /// ExitReport frames queued when a job exits.
    exits_first: u64,
    /// ExitReport frames queued again while awaiting an ack, by the retry timer or a drain.
    exits_resent: u64,
    /// All remaining outbound control-plane frames.
    other: u64,
    /// Inbound ExitAck frames handled, including duplicates and unmatched acks.
    exit_acks: u64,
}

impl fmt::Display for FrameTotals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "frames renewals={} admits={} readies={} exits_first={} exits_resent={} other={} exit_acks={}",
            self.renewals,
            self.admits,
            self.readies,
            self.exits_first,
            self.exits_resent,
            self.other,
            self.exit_acks,
        )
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
    lease_granted_at: Instant,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    self_fenced: bool,
    pending_lease_renews: VecDeque<(u64, Instant)>,
    last_renew_sent_at: Option<Instant>,
    // Unlike the retry timer, retain this timestamp across successful grants.
    last_renewal: Option<Instant>,
    /// Time from decoding the last post-join control-plane frame to handling it.
    inbound_wait: Duration,
    /// Frames counted behind that frame, including one the reader may still be enqueueing.
    inbound_backlog: usize,
    /// Cumulative post-join frames handed to control-plane flushes.
    sent_frames: u64,
    frames: FrameTotals,
    diagnostics: Diagnostics,
    highest_leader_term: LeaderTerm,
    draining: bool,
    drain_deadline: Option<Instant>,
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

    fn record_self_fence(&mut self, cause: &str, now: Instant) {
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
    fn note_sent(&mut self, frames: &[OutboundFrame]) {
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
            | WorkerMessage::AuthenticatedSnapshotRequest(_) => {}
        }
    }

    fn handle_lease_renew_response(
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

    fn handle_spawn_batch(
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

    fn handle_terminate(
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

/// Maximum concurrent direct inbound peer connections accepted on `--listen`.
const MAX_DIRECT_PEERS: usize = 64;
/// Read/write timeout applied to direct inbound `--listen` peer connections.
const DIRECT_PEER_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval for the non-blocking `--listen` accept loop.
const DIRECT_ACCEPT_POLL: Duration = Duration::from_millis(10);

enum InboundEvent {
    Frame(FrameHeader, WorkerMessage, Instant),
    DirectRpc {
        hdr: FrameHeader,
        msg: WorkerMessage,
        reply_tx: mpsc::SyncSender<Vec<OutboundFrame>>,
    },
    Disconnected,
}

fn is_direct_rpc_reply(msg: &WorkerMessage) -> bool {
    matches!(
        msg,
        WorkerMessage::TerminateResponse(_)
            | WorkerMessage::ExecResponse(_)
            | WorkerMessage::CancelResponse(_)
            | WorkerMessage::DrainResponse(_)
            | WorkerMessage::SpawnAdmitReply(_)
    )
}

fn log_line(
    stderr: &mut impl Write,
    worker: impl fmt::Display,
    elapsed: Duration,
    message: impl fmt::Display,
) {
    let _ = writeln!(
        stderr,
        "null-worker {worker}: t_ms={} {message}",
        elapsed.as_millis()
    );
}

fn log_diagnostics(stderr: &mut impl Write, state: &mut NullWorkerState, elapsed: Duration) {
    for line in state.diagnostics.lines.drain(..) {
        log_line(stderr, state.worker_id, elapsed, line);
    }
}

/// Connect to the control plane, join, and serve control and direct RPCs until disconnect.
pub fn run_null_worker(config: NullWorkerConfig) -> Result<(), String> {
    run_null_worker_with_shutdown(config, || Ok(Arc::default()))
}

/// Obtain the caller's shutdown flag after the control plane accepts the join.
pub fn run_null_worker_with_shutdown(
    config: NullWorkerConfig,
    on_join: impl FnOnce() -> Result<Arc<AtomicUsize>, String>,
) -> Result<(), String> {
    run_null_worker_with_stderr(config, &mut io::stderr(), on_join, || {})
}

fn run_null_worker_with_stderr(
    config: NullWorkerConfig,
    stderr: &mut impl Write,
    on_join: impl FnOnce() -> Result<Arc<AtomicUsize>, String>,
    reader_finished: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let started = Instant::now();
    // Bind our advertised listen socket first so `--listen 127.0.0.1:0` resolves
    // to a real ephemeral address and serves direct worker RPCs while running.
    let listener = TcpListener::bind(&config.listen_addr)
        .map_err(|e| format!("bind listen address `{}`: {e}", config.listen_addr))?;
    let bound_listen = listener
        .local_addr()
        .map_err(|e| format!("read bound listen address: {e}"))?
        .to_string();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set nonblocking on listen socket: {e}"))?;

    let mut stream = TcpStream::connect(&config.control_plane)
        .map_err(|e| format!("connect control plane `{}`: {e}", config.control_plane))?;
    stream
        .set_nodelay(true)
        .map_err(|e| format!("set TCP_NODELAY: {e}"))?;

    // 1. One-round-trip join.
    let join_start = Instant::now();
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: config.identity.clone(),
        listen_addr: bound_listen.clone(),
        tunnel_addr: String::new(),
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
            None => {
                let elapsed = started.elapsed();
                log_line(
                    stderr,
                    "unassigned",
                    elapsed,
                    "exit path=closed_before_join active_jobs=0 error=- sent_frames=0",
                );
                Diagnostics::default().log_totals(stderr, "unassigned", elapsed);
                log_line(stderr, "unassigned", elapsed, FrameTotals::default());
                return Ok(());
            }
        };

    let mut state = NullWorkerState::new_at(config, bound_listen, &join_resp, join_start)?;
    let signal = on_join()?;
    let joined = Instant::now();
    log_line(
        stderr,
        state.worker_id,
        joined - started,
        format_args!(
            "join lease_term={} duration_ms={} margin_ms={}",
            state.lease_term.0, state.lease_duration_ms, state.fence_margin_ms,
        ),
    );
    if state.self_fenced {
        state.record_self_fence("invalid_window", joined);
        log_diagnostics(stderr, &mut state, joined - started);
    }
    let negotiated_protocol_version = state.negotiated_protocol_version();

    // 2. Spawn dedicated control-plane reader thread and direct `--listen` accept thread.
    let mut read_stream = stream
        .try_clone()
        .map_err(|e| format!("clone control-plane socket: {e}"))?;
    let interrupt_stream = stream
        .try_clone()
        .map_err(|e| format!("clone control-plane socket: {e}"))?;
    let (tx, rx) = mpsc::channel::<InboundEvent>();
    let cp_tx = tx.clone();
    let backlog = Arc::new(AtomicUsize::new(0));
    let read_backlog = Arc::clone(&backlog);
    let reader = thread::spawn(move || {
        let error = loop {
            match read_frame_or_eof(&mut read_stream) {
                Ok(Some((hdr, msg))) => {
                    read_backlog.fetch_add(1, AtomicOrdering::Relaxed);
                    let event = InboundEvent::Frame(hdr, msg, Instant::now());
                    if cp_tx.send(event).is_err() {
                        break None;
                    }
                }
                Ok(None) => break None,
                Err(e) => break Some(e),
            }
        };
        let _ = cp_tx.send(InboundEvent::Disconnected);
        reader_finished();
        error
    });

    let stop_listener = Arc::new(AtomicBool::new(false));
    let stop_listener_clone = Arc::clone(&stop_listener);
    let listener_signal = Arc::clone(&signal);
    let direct_tx = tx;
    let accept_thread = thread::spawn(move || {
        run_direct_listener(
            listener,
            direct_tx,
            stop_listener_clone,
            listener_signal,
            interrupt_stream,
        );
    });

    // 3. Main actor / timer loop.
    let mut out = Vec::with_capacity(16);
    let mut direct_scratch = Vec::with_capacity(8);
    let mut write_buf = Vec::with_capacity(512);
    let (path, io_result) = loop {
        if signal.load(AtomicOrdering::Relaxed) != 0 {
            break ("signal", Ok(()));
        }
        let now = Instant::now();
        state.poll_timers(now, &mut out);
        state.note_sent(&out);
        let result = flush_outbound(
            &mut stream,
            negotiated_protocol_version,
            &mut out,
            &mut write_buf,
        );
        log_diagnostics(stderr, &mut state, now - started);
        if let Err(e) = result {
            break ("timer_write", Err(e));
        }

        let event = match state.next_timer_deadline() {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(ev) => ev,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break ("inbound_closed", Ok(())),
                }
            }
            None => match rx.recv() {
                Ok(ev) => ev,
                Err(_) => break ("inbound_closed", Ok(())),
            },
        };

        let now = Instant::now();
        let path = match event {
            InboundEvent::Frame(hdr, msg, read_at) => {
                let behind = backlog.fetch_sub(1, AtomicOrdering::Relaxed) - 1;
                state.note_inbound(now.saturating_duration_since(read_at), behind);
                state.handle_message(hdr, msg, now, &mut out);
                "control_reply_write"
            }
            InboundEvent::DirectRpc { hdr, msg, reply_tx } => {
                direct_scratch.clear();
                state.handle_message(hdr, msg, now, &mut direct_scratch);
                let mut direct_replies = Vec::with_capacity(direct_scratch.len());
                for frame in direct_scratch.drain(..) {
                    if is_direct_rpc_reply(&frame.message) {
                        direct_replies.push(frame);
                    } else {
                        out.push(frame);
                    }
                }
                let _ = reply_tx.send(direct_replies);
                "direct_rpc_control_write"
            }
            InboundEvent::Disconnected => break ("control_closed", Ok(())),
        };
        state.note_sent(&out);
        let result = flush_outbound(
            &mut stream,
            negotiated_protocol_version,
            &mut out,
            &mut write_buf,
        );
        log_diagnostics(stderr, &mut state, now - started);
        if let Err(e) = result {
            break (path, Err(e));
        }
    };
    let _ = stream.shutdown(Shutdown::Both);
    let (path, io_result) = match reader.join() {
        Ok(Some(e)) if io_result.is_ok() || e.kind() == ErrorKind::InvalidData => {
            ("control_read", Err(e))
        }
        _ => (path, io_result),
    };
    // Socket shutdown in the listener can wake either a blocked write or the control reader.
    #[cfg(unix)]
    let (path, io_result) = stop_outcome(path, io_result, signal.load(AtomicOrdering::Relaxed));
    let elapsed = started.elapsed();
    log_line(
        stderr,
        state.worker_id,
        elapsed,
        format_args!(
            "exit path={path} active_jobs={} error={} sent_frames={}",
            state.active.len(),
            optional(io_result.as_ref().err()),
            state.sent_frames,
        ),
    );
    state
        .diagnostics
        .log_totals(stderr, state.worker_id, elapsed);
    log_line(stderr, state.worker_id, elapsed, &state.frames);
    let result = match io_result {
        Err(e) if path == "control_read" => Err(format!("read control-plane frame: {e}")),
        Err(e) if !is_disconnect_err(&e) => Err(format!("write control-plane frame: {e}")),
        _ => Ok(()),
    };

    stop_listener.store(true, AtomicOrdering::Release);
    // Drop `rx` before joining listener/peers so any in-flight `DirectRpc` waiting
    // on `reply_rx` disconnects immediately instead of waiting for DIRECT_PEER_TIMEOUT.
    drop(rx);
    let _ = accept_thread.join();
    result
}

fn reap_finished_peers(peers: &mut Vec<(TcpStream, thread::JoinHandle<()>)>) {
    let mut i = 0;
    while i < peers.len() {
        if peers[i].1.is_finished() {
            let (_, handle) = peers.swap_remove(i);
            let _ = handle.join();
        } else {
            i += 1;
        }
    }
}

fn run_direct_listener(
    listener: TcpListener,
    tx: mpsc::Sender<InboundEvent>,
    stop: Arc<AtomicBool>,
    signal: Arc<AtomicUsize>,
    control: TcpStream,
) {
    let mut peers: Vec<(TcpStream, thread::JoinHandle<()>)> = Vec::new();
    while !stop.load(AtomicOrdering::Acquire) {
        if signal.load(AtomicOrdering::Relaxed) != 0 {
            let _ = control.shutdown(Shutdown::Both);
            break;
        }
        reap_finished_peers(&mut peers);
        match listener.accept() {
            Ok((peer, _)) => {
                if peers.len() >= MAX_DIRECT_PEERS {
                    let _ = peer.shutdown(Shutdown::Both);
                    continue;
                }
                let Ok(shutdown_clone) = peer.try_clone() else {
                    let _ = peer.shutdown(Shutdown::Both);
                    continue;
                };
                let peer_tx = tx.clone();
                match thread::Builder::new()
                    .name("null-worker-peer".to_owned())
                    .spawn(move || handle_direct_peer(peer, peer_tx))
                {
                    Ok(handle) => peers.push((shutdown_clone, handle)),
                    Err(_) => {
                        let _ = shutdown_clone.shutdown(Shutdown::Both);
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(DIRECT_ACCEPT_POLL);
            }
            Err(_) => {
                // Transient accept errors (e.g. ConnectionAborted/EMFILE) must not
                // permanently kill the `--listen` RPC endpoint.
                thread::sleep(DIRECT_ACCEPT_POLL);
            }
        }
    }

    for (sock, _) in &peers {
        let _ = sock.shutdown(Shutdown::Both);
    }
    for (_, handle) in peers {
        let _ = handle.join();
    }
}

fn handle_direct_peer(mut peer: TcpStream, tx: mpsc::Sender<InboundEvent>) {
    if peer.set_nonblocking(false).is_err()
        || peer.set_read_timeout(Some(DIRECT_PEER_TIMEOUT)).is_err()
        || peer.set_write_timeout(Some(DIRECT_PEER_TIMEOUT)).is_err()
    {
        return;
    }
    let _ = peer.set_nodelay(true);

    let mut write_buf = Vec::with_capacity(128);
    while let Ok(Some((hdr, msg))) = read_frame_or_eof(&mut peer) {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Vec<OutboundFrame>>(1);
        if tx
            .send(InboundEvent::DirectRpc { hdr, msg, reply_tx })
            .is_err()
        {
            break;
        }
        let mut replies = match reply_rx.recv_timeout(DIRECT_PEER_TIMEOUT) {
            Ok(r) => r,
            Err(_) => break,
        };
        if flush_outbound(&mut peer, hdr.version, &mut replies, &mut write_buf).is_err() {
            break;
        }
    }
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

    let hdr = FrameHeader::decode_worker(&hdr_buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    let max_payload = MAX_FRAME_PAYLOAD_LEN as usize;
    if payload_len > max_payload {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame payload_len {payload_len} exceeds max {max_payload}"),
        ));
    }

    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload)?;
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some((hdr, msg)))
}

#[cfg(unix)]
fn stop_outcome(
    path: &'static str,
    io_result: io::Result<()>,
    flag: usize,
) -> (&'static str, io::Result<()>) {
    const SIGTERM: usize = signal_hook::consts::SIGTERM as usize;
    const SIGINT: usize = signal_hook::consts::SIGINT as usize;
    let from_shutdown = io_result.as_ref().err().is_none_or(|e| {
        is_disconnect_err(e) || matches!(e.kind(), ErrorKind::WriteZero | ErrorKind::NotConnected)
    });
    match flag {
        0 => (path, io_result),
        _ if !from_shutdown => (path, io_result),
        SIGTERM => ("sigterm", Ok(())),
        SIGINT => ("sigint", Ok(())),
        _ => ("signal", Ok(())),
    }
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

fn min_opt_instant(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn remaining_ms(deadline: Option<Instant>, now: Instant) -> u64 {
    let Some(dl) = deadline else {
        return 0;
    };
    u64::try_from(dl.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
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
    use rvisor_protocol::{BlobId, JobRuntime, SpawnMode, SpawnSource};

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
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [req_byte; 16],
            job_id: JobId::new(0, seq),
            attempt: Attempt(attempt),
            epoch: PlacementEpoch(1),
            source: SpawnSource::Manifest {
                manifest: BlobId::ZERO,
                spec: BlobId::ZERO,
            },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: cpu,
                memory_mib: mem,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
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

    // One admitted job at epoch 1, with a 25,000 ms fenced window.
    fn active_job() -> (NullWorkerState, TerminateRequest, Instant) {
        let mut st = make_state(NullWorkerConfig::default());
        let now = st.lease_granted_at();
        let item = sample_item(1, 1, 1, 100, 64);
        let req = TerminateRequest {
            job_id: item.job_id,
            epoch: item.epoch,
            lease_term: LeaseTerm(3),
            leader_term: LeaderTerm(8),
            grace_ms: 0,
        };
        st.handle_spawn_batch(
            1,
            SpawnBatch {
                leader_term: req.leader_term,
                lease_term: req.lease_term,
                items: vec![item],
            },
            now,
            0,
            &mut Vec::new(),
        );
        assert_eq!(st.active_count(), 1);
        (st, req, now)
    }

    fn check_stale(
        st: &mut NullWorkerState,
        req: TerminateRequest,
        now: Instant,
        reason: StaleReason,
        fields: &str,
    ) {
        let mut out = Vec::new();
        st.handle_terminate(2, req, now, 0, &mut out);
        assert!(
            matches!(&out[..], [OutboundFrame { message: WorkerMessage::TerminateResponse(r), .. }] if r.status == TerminateStatus::StaleTerm)
        );
        assert_eq!(st.diagnostics.refusals[reason as usize], 1);
        assert_eq!(
            st.diagnostics.lines.pop().unwrap(),
            format!(
                "refused op=terminate reason={reason:?} count=1 {}",
                fields.replace("{job}", &req.job_id.to_string())
            )
        );
    }

    #[test]
    fn records_self_fenced_terminate() {
        let (mut st, req, now) = active_job();
        st.poll_timers(now + Duration::from_millis(25_000), &mut Vec::new());
        check_stale(
            &mut st,
            req,
            now + Duration::from_millis(25_014),
            StaleReason::SelfFenced,
            "request_lease=3 worker_lease=3 request_leader=8 highest_leader=8 job={job} request_epoch=1 job_epoch=- expired=true expired_ms=14 self_fenced=true",
        );
    }

    #[test]
    fn records_mismatched_lease_term() {
        let (mut st, mut req, now) = active_job();
        req.lease_term = LeaseTerm(2);
        req.leader_term = LeaderTerm(9);
        check_stale(
            &mut st,
            req,
            now,
            StaleReason::LeaseTerm,
            "request_lease=2 worker_lease=3 request_leader=9 highest_leader=8 job={job} request_epoch=1 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
        );
    }

    #[test]
    fn records_expired_lease_before_timer_fences() {
        let (mut st, req, now) = active_job();
        check_stale(
            &mut st,
            req,
            now + Duration::from_millis(25_012),
            StaleReason::LeaseExpired,
            "request_lease=3 worker_lease=3 request_leader=8 highest_leader=8 job={job} request_epoch=1 job_epoch=1 expired=true expired_ms=12 self_fenced=false",
        );
    }

    #[test]
    fn records_old_leader_term() {
        let (mut st, mut req, now) = active_job();
        req.leader_term = LeaderTerm(7);
        check_stale(
            &mut st,
            req,
            now,
            StaleReason::LeaderTerm,
            "request_lease=3 worker_lease=3 request_leader=7 highest_leader=8 job={job} request_epoch=1 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
        );
    }

    #[test]
    fn records_active_and_exited_epoch_mismatches() {
        for exited in [false, true] {
            let (mut st, mut req, now) = active_job();
            if exited {
                st.handle_terminate(1, req, now, 0, &mut Vec::new());
            }
            req.epoch = PlacementEpoch(0);
            check_stale(
                &mut st,
                req,
                now,
                StaleReason::PlacementEpoch,
                "request_lease=3 worker_lease=3 request_leader=8 highest_leader=8 job={job} request_epoch=0 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
            );
        }
    }

    #[test]
    fn samples_first_five_per_reason_across_batches_and_terminates() {
        let (mut st, mut req, now) = active_job();
        req.leader_term = LeaderTerm(7);
        for _ in 0..4 {
            st.handle_terminate(1, req, now, 0, &mut Vec::new());
        }
        for _ in 0..10 {
            st.handle_spawn_batch(
                2,
                SpawnBatch {
                    leader_term: req.leader_term,
                    lease_term: req.lease_term,
                    items: vec![sample_item(1, 1, 1, 100, 64), sample_item(2, 2, 1, 100, 64)],
                },
                now,
                0,
                &mut Vec::new(),
            );
        }
        assert_eq!(
            st.diagnostics.refusals[StaleReason::LeaderTerm as usize],
            14
        );
        assert_eq!(st.diagnostics.lines.len(), 5);
        assert_eq!(
            st.diagnostics.lines[4],
            format!(
                "refused op=spawn_batch reason=LeaderTerm count=5 request_lease=3 worker_lease=3 request_leader=7 highest_leader=8 job={} request_epoch=1 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
                req.job_id
            )
        );
        req.lease_term = LeaseTerm(2);
        st.handle_terminate(1, req, now, 0, &mut Vec::new());
        assert_eq!(st.diagnostics.lines.len(), 6);
        assert_eq!(st.diagnostics.refusals[StaleReason::LeaseTerm as usize], 1);
    }

    #[test]
    fn self_fence_records_last_grant_renewals_and_dropped_jobs_once() {
        let (mut st, _, now) = active_job();
        for ms in [12_500, 14_500, 25_012, 26_000] {
            st.poll_timers(now + Duration::from_millis(ms), &mut Vec::new());
        }
        assert_eq!(
            st.diagnostics.lines,
            [
                "self_fence cause=lease_expired grant_age_ms=25012 pending_renewals=2 last_renew_ago_ms=10512 dropped_jobs=1 inbound_wait_ms=0 inbound_backlog=0 sent_frames=0"
            ]
        );
    }

    #[test]
    fn self_fence_after_grant_reports_age_of_latest_renewal_sent() {
        let mut st = make_state(NullWorkerConfig::default());
        let now = st.lease_granted_at();
        let mut out = Vec::new();
        for ms in [12_500, 14_500] {
            st.poll_timers(now + Duration::from_millis(ms), &mut out);
        }
        assert_eq!(out.len(), 2);
        st.handle_lease_renew_response(
            out[0].correlation_id,
            LeaseRenewResponse {
                worker_id: st.worker_id,
                lease_term: st.lease_term,
                lease_duration_ms: 3_000,
                fence_margin_ms: 500,
                accepted: true,
            },
            now + Duration::from_millis(14_600),
        );
        assert!(!st.is_self_fenced());
        out.clear();
        st.note_inbound(Duration::from_millis(1_234), 7);
        st.sent_frames = 3;
        st.poll_timers(now + Duration::from_millis(15_010), &mut out);
        assert!(out.is_empty());
        assert_eq!(
            st.diagnostics.lines,
            [
                "self_fence cause=lease_expired grant_age_ms=2510 pending_renewals=1 last_renew_ago_ms=510 dropped_jobs=0 inbound_wait_ms=1234 inbound_backlog=7 sent_frames=3"
            ]
        );
    }

    #[test]
    fn exit_totals_count_all_events_beyond_the_renewal_sample_limit() {
        let (mut st, req, now) = active_job();
        let mut resp = LeaseRenewResponse {
            worker_id: st.worker_id,
            lease_term: st.lease_term,
            lease_duration_ms: st.lease_duration_ms,
            fence_margin_ms: st.fence_margin_ms,
            accepted: true,
        };
        let fenced = now + Duration::from_millis(25_000);
        st.poll_timers(fenced, &mut Vec::new());
        st.handle_terminate(1, req, fenced, 0, &mut Vec::new());
        st.note_inbound(Duration::from_millis(13), 5);
        st.sent_frames = 8;
        for id in 0..40 {
            st.handle_lease_renew_response(id, resp, fenced);
        }
        resp.worker_id += 1;
        for id in 0..8 {
            st.handle_lease_renew_response(id, resp, fenced);
        }
        let mut stderr = Vec::new();
        log_diagnostics(&mut stderr, &mut st, Duration::ZERO);
        let samples = String::from_utf8(stderr).unwrap();
        for reason in ["self_fenced", "wrong_worker"] {
            let ids: Vec<_> = samples
                .lines()
                .filter(|line| line.contains(&format!("renewal reason={reason} ")))
                .map(|line| {
                    assert!(
                        line.ends_with(" inbound_wait_ms=13 inbound_backlog=5 sent_frames=8"),
                        "{line}"
                    );
                    line.split_once("correlation_id=")
                        .unwrap()
                        .1
                        .split_whitespace()
                        .next()
                        .unwrap()
                })
                .collect();
            assert_eq!(ids, ["0", "1", "2", "3", "4"]);
        }
        st.handle_lease_renew_response(8, resp, fenced);
        assert!(st.diagnostics.lines.is_empty());
        let mut totals = Vec::new();
        st.diagnostics
            .log_totals(&mut totals, st.worker_id, Duration::ZERO);
        assert_eq!(
            String::from_utf8(totals).unwrap(),
            concat!(
                "null-worker 7: t_ms=0 refusals SelfFenced=1 LeaseTerm=0 LeaseExpired=0 LeaderTerm=0 PlacementEpoch=0\n",
                "null-worker 7: t_ms=0 diagnostics renewal_wrong_worker=9 renewal_self_fenced=40 renewal_unknown_correlation=0 renewal_refused=0 renewal_stale_term=0 renewal_invalid_window=0 dropped_lines=0\n",
            )
        );
    }

    #[test]
    fn repeated_term_changes_are_bounded_until_drain() {
        let mut st = make_state(NullWorkerConfig::default());
        let mut out = Vec::new();
        for _ in 0..MAX_DIAGNOSTIC_LINES + 3 {
            let sent = st.lease_granted_at() + Duration::from_millis(12_500);
            st.poll_timers(sent, &mut out);
            st.handle_lease_renew_response(
                out.pop().unwrap().correlation_id,
                LeaseRenewResponse {
                    worker_id: st.worker_id,
                    lease_term: LeaseTerm(st.lease_term.0 + 1),
                    lease_duration_ms: st.lease_duration_ms,
                    fence_margin_ms: st.fence_margin_ms,
                    accepted: true,
                },
                sent,
            );
        }
        assert_eq!(st.diagnostics.lines.len(), MAX_DIAGNOSTIC_LINES);
        assert_eq!(st.diagnostics.lines[0], "lease_term old=3 new=4");
        log_diagnostics(&mut io::sink(), &mut st, Duration::ZERO);
        let expired = st.lease_granted_at() + Duration::from_millis(25_000);
        st.poll_timers(expired, &mut out);
        assert_eq!(st.diagnostics.lines.len(), 1);
        assert!(st.diagnostics.lines[0].starts_with("self_fence "));
        let mut totals = Vec::new();
        st.diagnostics
            .log_totals(&mut totals, st.worker_id, Duration::ZERO);
        assert!(totals.ends_with(b" dropped_lines=3\n"));
    }

    fn accept_worker(listener: &TcpListener) -> TcpStream {
        use rustix::event::{PollFd, PollFlags, poll};

        let timeout = Duration::from_secs(5);
        let mut fds = [PollFd::new(listener, PollFlags::IN)];
        assert_eq!(
            poll(&mut fds, Some(&timeout.try_into().unwrap())).unwrap(),
            1,
            "join timed out"
        );
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        stream
    }

    fn accept_worker_join(cp: &mut TcpStream) {
        let (join, _) = read_frame_or_eof(cp).unwrap().unwrap();
        write_frame(
            cp,
            join.correlation_id,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                worker_id: 7,
                lease_term: LeaseTerm(3),
                lease_duration_ms: 86_400_000,
                fence_margin_ms: 500,
                tunnel_key: [0; 32],
                telemetry_interval_ms: 500,
            }),
        )
        .unwrap();
    }

    #[test]
    fn stale_reply_arrives_before_stderr_and_clean_exit_reports_its_total() {
        // The join line passes. The stale refusal line blocks until the peer opens the gate.
        struct GatedStderr {
            bytes: Vec<u8>,
            release: Option<mpsc::Receiver<()>>,
        }

        impl Write for GatedStderr {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.bytes.ends_with(b"\n")
                    && let Some(release) = self.release.take()
                {
                    let _ = release.recv();
                }
                self.bytes.write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, gate) = mpsc::channel::<()>();
        let (reader_done, drained) = mpsc::channel();
        const QUEUED: Duration = Duration::from_millis(2);
        let worker = thread::spawn(move || {
            let mut stderr = GatedStderr {
                bytes: Vec::new(),
                release: Some(gate),
            };
            let result = run_null_worker_with_stderr(
                NullWorkerConfig {
                    control_plane: addr.to_string(),
                    startup_delay: Duration::from_millis(1),
                    ..NullWorkerConfig::default()
                },
                &mut stderr,
                || Ok(Arc::default()),
                move || {
                    let _ = reader_done.send(());
                },
            );
            (result, String::from_utf8(stderr.bytes).unwrap())
        });
        let peer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut cp = accept_worker(&listener);
            accept_worker_join(&mut cp);
            let mut received = 0;
            let mut read_post_join = |cp: &mut TcpStream| {
                let frame = read_frame_or_eof(cp).unwrap().unwrap();
                received += 1;
                frame
            };
            write_frame(
                &mut cp,
                41,
                &WorkerMessage::SpawnBatch(SpawnBatch {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(3),
                    items: vec![sample_item(1, 1, 1, 100, 64), sample_item(2, 2, 1, 100, 64)],
                }),
            )
            .unwrap();
            for _ in 0..2 {
                assert!(matches!(
                    read_post_join(&mut cp).1,
                    WorkerMessage::SpawnAdmitReply(_)
                ));
            }
            for _ in 0..2 {
                assert!(matches!(
                    read_post_join(&mut cp).1,
                    WorkerMessage::SpawnReadyEvent(_)
                ));
            }
            write_frame(
                &mut cp,
                42,
                &WorkerMessage::TerminateRequest(TerminateRequest {
                    job_id: JobId::new(0, 1),
                    epoch: PlacementEpoch(1),
                    lease_term: LeaseTerm(2),
                    leader_term: LeaderTerm(1),
                    grace_ms: 0,
                }),
            )
            .unwrap();
            let (header, message) = read_post_join(&mut cp);
            assert_eq!(header.correlation_id, 42);
            assert!(
                matches!(message, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::StaleTerm)
            );

            // The prior flushes sent two admits, two delayed readies (timer) and the stale
            // terminate. Neither renewal response generates output. Wait for reader EOF while
            // stderr still holds the main loop, so exactly one frame is behind 43 and none
            // behind 44, and hold it a little longer so both have waited a measurable time.
            for id in [43, 44] {
                write_frame(
                    &mut cp,
                    id,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: 8,
                        lease_term: LeaseTerm(3),
                        lease_duration_ms: 60_000,
                        fence_margin_ms: 500,
                        accepted: true,
                    }),
                )
                .unwrap();
            }
            cp.shutdown(Shutdown::Write).unwrap();
            drained.recv_timeout(Duration::from_secs(5)).unwrap();
            thread::sleep(QUEUED);
            (received, cp)
        }));
        // However the peer fared, the gate opens, the connection ends and the worker is joined.
        drop(release);
        drop(listener);
        let (result, stderr) = worker.join().unwrap();
        let (received, _cp) = peer.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        result.unwrap();
        let first = stderr.lines().next().unwrap();
        assert!(first.contains(" join lease_term=3 "), "{first}");
        assert!(stderr.contains(" refused op=terminate reason=LeaseTerm count=1 "));
        for (id, backlog) in [(43, 1), (44, 0)] {
            let line = stderr
                .lines()
                .find(|line| {
                    line.contains(&format!(
                        " renewal reason=wrong_worker correlation_id={id} "
                    ))
                })
                .unwrap();
            assert!(
                line.ends_with(&format!(
                    " inbound_backlog={backlog} sent_frames={received}"
                )),
                "{line}"
            );
            let waited = line.split(" inbound_wait_ms=").nth(1).unwrap();
            let waited: u128 = waited.split(' ').next().unwrap().parse().unwrap();
            assert!(waited >= QUEUED.as_millis(), "{line}");
        }
        assert_eq!(received, 5);
        assert!(stderr.contains(" exit path=control_closed active_jobs=2 error=- sent_frames=5\n"));
        assert!(stderr.contains(
            " refusals SelfFenced=0 LeaseTerm=1 LeaseExpired=0 LeaderTerm=0 PlacementEpoch=0\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn signal_stop_keeps_malformed_control_frame_error() {
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = NullWorkerConfig {
            control_plane: cp.local_addr().unwrap().to_string(),
            ..NullWorkerConfig::default()
        };
        let peer = thread::spawn(move || {
            let mut conn = accept_worker(&cp);
            accept_worker_join(&mut conn);
            conn.write_all(&[0; FrameHeader::WIRE_LEN]).unwrap();
        });
        let signal = Arc::new(AtomicUsize::new(0));
        let reader_signal = Arc::clone(&signal);
        let mut stderr = Vec::new();
        let result = run_null_worker_with_stderr(
            config,
            &mut stderr,
            || Ok(signal),
            move || {
                reader_signal.store(
                    signal_hook::consts::SIGTERM as usize,
                    AtomicOrdering::Relaxed,
                );
            },
        );
        peer.join().unwrap();
        assert_eq!(
            result.unwrap_err(),
            "read control-plane frame: invalid frame magic: [0, 0, 0, 0]"
        );
        let log = String::from_utf8(stderr).unwrap();
        assert!(log.contains(" exit path=control_read active_jobs=0 error=invalid frame magic: [0, 0, 0, 0] sent_frames=0"), "{log}");
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_flag_relabels_only_what_a_shutdown_can_cause_at_its_full_width() {
        let wide = 1 << (usize::BITS - 1);
        let sigterm = signal_hook::consts::SIGTERM as usize;
        let sigint = signal_hook::consts::SIGINT as usize;
        let from_shutdown = [
            None,
            Some(ErrorKind::UnexpectedEof),
            Some(ErrorKind::ConnectionReset),
            Some(ErrorKind::ConnectionAborted),
            Some(ErrorKind::BrokenPipe),
            Some(ErrorKind::WriteZero),
            Some(ErrorKind::NotConnected),
        ];
        let kept = [ErrorKind::InvalidData, ErrorKind::PermissionDenied];
        let outcome = |kind: Option<ErrorKind>, flag| {
            let (path, result) = stop_outcome(
                "control_read",
                kind.map_or(Ok(()), |kind| Err(io::Error::from(kind))),
                flag,
            );
            (path, result.map_err(|e| e.kind()))
        };
        for (flag, label) in [
            (sigterm, "sigterm"),
            (sigint, "sigint"),
            (1, "signal"),
            (wide, "signal"),
            (wide + sigterm, "signal"),
            (wide + sigint, "signal"),
        ] {
            for kind in from_shutdown {
                assert_eq!(outcome(kind, flag), (label, Ok(())), "{flag} {kind:?}");
            }
            for kind in kept {
                assert_eq!(
                    outcome(Some(kind), flag),
                    ("control_read", Err(kind)),
                    "{flag} {kind:?}"
                );
            }
        }
        for kind in from_shutdown.into_iter().chain(kept.map(Some)) {
            assert_eq!(
                outcome(kind, 0),
                ("control_read", kind.map_or(Ok(()), Err)),
                "{kind:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_callers_own_flag_value_ends_a_run_whose_peer_stays_connected() {
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = NullWorkerConfig {
            control_plane: cp.local_addr().unwrap().to_string(),
            ..NullWorkerConfig::default()
        };
        let signal = Arc::new(AtomicUsize::new(0));
        let peer_signal = Arc::clone(&signal);
        let peer = thread::spawn(move || {
            let mut conn = accept_worker(&cp);
            accept_worker_join(&mut conn);
            conn.write_all(&[0]).unwrap();
            peer_signal.store(1, AtomicOrdering::Relaxed);
            // The socket stays open: the worker has to end the read itself.
            conn.read_to_end(&mut Vec::new()).unwrap();
        });
        let mut stderr = Vec::new();
        let result = run_null_worker_with_stderr(config, &mut stderr, || Ok(signal), || {});
        peer.join().unwrap();
        assert_eq!(result, Ok(()));
        let log = String::from_utf8(stderr).unwrap();
        assert!(
            log.contains(" exit path=signal active_jobs=0 error=- sent_frames=0\n"),
            "{log}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn signal_stop_counts_exit_resends_until_ack() {
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = NullWorkerConfig {
            control_plane: cp.local_addr().unwrap().to_string(),
            exit_retry_interval: Duration::from_millis(50),
            ..NullWorkerConfig::default()
        };
        let signal = Arc::new(AtomicUsize::new(0));
        let worker_signal = Arc::clone(&signal);
        let (done, finished) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut stderr = Vec::new();
            run_null_worker_with_stderr(config, &mut stderr, || Ok(worker_signal), || {}).unwrap();
            done.send(()).unwrap();
            stderr
        });

        let mut cp = accept_worker(&cp);
        cp.set_nodelay(true).unwrap();
        accept_worker_join(&mut cp);
        let item = sample_item(1, 1, 1, 100, 64);
        let terminate = WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            job_id: item.job_id,
            epoch: item.epoch,
            grace_ms: 0,
        });
        let ack = WorkerMessage::ExitAck {
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
        };
        write_frame(
            &mut cp,
            2,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![item],
            }),
        )
        .unwrap();
        let read = |cp: &mut TcpStream| read_frame_or_eof(cp).unwrap().unwrap().1;
        assert!(matches!(read(&mut cp), WorkerMessage::SpawnAdmitReply(_)));
        assert!(matches!(read(&mut cp), WorkerMessage::SpawnReadyEvent(_)));
        write_frame(&mut cp, 3, &terminate).unwrap();
        assert!(
            matches!(read(&mut cp), WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
        );
        let first = read(&mut cp);
        assert!(matches!(first, WorkerMessage::ExitReport(_)));
        assert_eq!(read(&mut cp), first);
        write_frame(&mut cp, 4, &ack).unwrap();
        // This reply proves the ack was handled. Count any retries already in flight.
        write_frame(&mut cp, 5, &terminate).unwrap();
        let mut resent = 1;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no reply after the exit ack");
            let msg = read(&mut cp);
            if msg == first {
                resent += 1;
            } else {
                assert!(
                    matches!(msg, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::AlreadyExited)
                );
                break;
            }
        }
        signal.store(
            signal_hook::consts::SIGINT as usize,
            AtomicOrdering::Relaxed,
        );
        // Keep the connection open: only the flag can wake an otherwise idle worker.
        assert!(read_frame_or_eof(&mut cp).unwrap().is_none());
        finished
            .recv_timeout(Duration::from_secs(3))
            .expect("worker did not finish");
        let stderr = String::from_utf8(worker.join().unwrap()).unwrap();
        let logs: Vec<_> = stderr
            .lines()
            .skip(1)
            .map(|line| {
                line.strip_prefix("null-worker 7: t_ms=")
                    .unwrap()
                    .split_once(' ')
                    .unwrap()
                    .1
            })
            .collect();
        assert_eq!(logs, [
            format!("exit path=sigint active_jobs=0 error=- sent_frames={}", 5 + resent),
            "refusals SelfFenced=0 LeaseTerm=0 LeaseExpired=0 LeaderTerm=0 PlacementEpoch=0".into(),
            "diagnostics renewal_wrong_worker=0 renewal_self_fenced=0 renewal_unknown_correlation=0 renewal_refused=0 renewal_stale_term=0 renewal_invalid_window=0 dropped_lines=0".into(),
            format!("frames renewals=0 admits=1 readies=1 exits_first=1 exits_resent={resent} other=2 exit_acks=1"),
        ]);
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
        st.note_sent(&out);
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
        st.note_sent(&out);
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
        st.note_sent(&out);
        out.clear();

        // At t0 + 65ms: ExitReport for sandbox 1 is retried (10ms + 50ms = 60ms).
        st.poll_timers(t0 + Duration::from_millis(65), &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].message,
            WorkerMessage::ExitReport(r) if r.record.job_id == JobId::new(0, 1)
        ));
        st.note_sent(&out);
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

        st.poll_timers(
            st.lease_granted_at() + Duration::from_millis(12_500),
            &mut out,
        );
        st.note_sent(&out);
        let f = &st.frames;
        assert_eq!(
            st.sent_frames,
            f.renewals + f.admits + f.readies + f.exits_first + f.exits_resent + f.other
        );
        let mut stderr = Vec::new();
        log_line(&mut stderr, st.worker_id, Duration::from_millis(12_500), f);
        assert_eq!(stderr, b"null-worker 7: t_ms=12500 frames renewals=1 admits=2 readies=1 exits_first=1 exits_resent=1 other=1 exit_acks=1\n");
    }

    #[test]
    fn a_drain_that_flushes_a_due_exit_counts_it_as_resent() {
        let mut st = make_state(NullWorkerConfig {
            exit_retry_interval: Duration::from_millis(50),
            ..NullWorkerConfig::default()
        });
        let t0 = Instant::now();
        let mut out = Vec::new();
        st.handle_message(
            hdr(1),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(1, 1, 1, 100, 64)],
            }),
            t0,
            &mut out,
        );
        st.handle_message(
            hdr(2),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(0, 1),
                epoch: PlacementEpoch(1),
                grace_ms: 0,
            }),
            t0,
            &mut out,
        );
        st.handle_message(
            hdr(3),
            WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(3),
                deadline_ms: 0,
            }),
            t0 + Duration::from_millis(60),
            &mut out,
        );
        st.note_sent(&out);
        let exits = out
            .iter()
            .filter(|f| matches!(f.message, WorkerMessage::ExitReport(_)));
        assert_eq!(exits.count(), 2);
        assert_eq!((st.frames.exits_first, st.frames.exits_resent), (1, 1));
        assert_eq!(st.sent_frames, out.len() as u64);
    }

    #[test]
    fn lease_renewal_emits_before_expiry_retries_and_updates_window() {
        let t0 = Instant::now();
        let join = JoinResponse {
            negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 2_000,
            fence_margin_ms: 400,
            tunnel_key: [0; 32],
            telemetry_interval_ms: 500,
        };
        let mut st = NullWorkerState::new_at(
            NullWorkerConfig::default(),
            "127.0.0.1:9000".to_owned(),
            &join,
            t0,
        )
        .unwrap();
        let mut out = Vec::new();

        // Fenced window = 1600ms, renew_offset = 800ms, retry_step = 400ms.
        assert_eq!(
            st.next_timer_deadline(),
            Some(t0 + Duration::from_millis(800))
        );

        // Just before renew_offset -> no renewal yet.
        st.poll_timers(t0 + Duration::from_millis(799), &mut out);
        assert!(out.is_empty());
        assert!(!st.is_self_fenced());

        // At renew_offset (800ms) -> emits first LeaseRenewRequest.
        let t_renew1 = t0 + Duration::from_millis(800);
        st.poll_timers(t_renew1, &mut out);
        assert_eq!(out.len(), 1);
        let corr1 = out[0].correlation_id;
        assert_eq!(
            out[0].message,
            WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                worker_id: 7,
                current_lease_term: LeaseTerm(3),
                draining: false,
                drain_until_ms: 0,
            })
        );
        out.clear();

        // Before retry_step (400ms) -> no duplicate renewal.
        assert_eq!(
            st.next_timer_deadline(),
            Some(t_renew1 + Duration::from_millis(400))
        );
        st.poll_timers(t_renew1 + Duration::from_millis(399), &mut out);
        assert!(out.is_empty());

        // At retry_step (1200ms) -> emits retry LeaseRenewRequest with new correlation_id.
        let t_renew2 = t_renew1 + Duration::from_millis(400);
        st.poll_timers(t_renew2, &mut out);
        assert_eq!(out.len(), 1);
        let corr2 = out[0].correlation_id;
        assert_ne!(corr2, corr1);
        assert!(matches!(
            out[0].message,
            WorkerMessage::LeaseRenewRequest(_)
        ));
        out.clear();

        // Unknown correlation_id is ignored.
        st.handle_message(
            hdr(999_999),
            WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 7,
                lease_term: LeaseTerm(3),
                lease_duration_ms: 5_000,
                fence_margin_ms: 500,
                accepted: true,
            }),
            t_renew2 + Duration::from_millis(20),
            &mut out,
        );
        assert_eq!(st.lease_granted_at(), t0);
        assert_eq!(st.lease_duration_ms(), 2_000);

        // Accepted response matching corr2 anchors lease_granted_at to t_renew2 and updates window.
        st.handle_message(
            hdr(corr2),
            WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 7,
                lease_term: LeaseTerm(3),
                lease_duration_ms: 3_000,
                fence_margin_ms: 500,
                accepted: true,
            }),
            t_renew2 + Duration::from_millis(50),
            &mut out,
        );
        assert!(!st.is_self_fenced());
        assert_eq!(st.lease_granted_at(), t_renew2);
        assert_eq!(st.lease_duration_ms(), 3_000);
        assert_eq!(st.fence_margin_ms(), 500);

        // Superseded late response for corr1 is ignored and does not regress lease_granted_at.
        st.handle_message(
            hdr(corr1),
            WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 7,
                lease_term: LeaseTerm(3),
                lease_duration_ms: 2_000,
                fence_margin_ms: 400,
                accepted: true,
            }),
            t_renew2 + Duration::from_millis(60),
            &mut out,
        );
        assert_eq!(st.lease_granted_at(), t_renew2);
        assert_eq!(st.lease_duration_ms(), 3_000);

        // Drain the worker, then verify next renewal at t_renew2 + 1250ms carries draining=true.
        let t_drain = t_renew2 + Duration::from_millis(250);
        st.handle_message(
            hdr(50),
            WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(3),
                deadline_ms: 5_000,
            }),
            t_drain,
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::DrainResponse(r) if r.accepted
        ));
        out.clear();

        let t_renew3 = t_renew2 + Duration::from_millis(1_250);
        st.poll_timers(t_renew3, &mut out);
        assert_eq!(out.len(), 1);
        let corr3 = out[0].correlation_id;
        assert_eq!(
            out[0].message,
            WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                worker_id: 7,
                current_lease_term: LeaseTerm(3),
                draining: true,
                drain_until_ms: 4_000,
            })
        );
        out.clear();

        // Stale lease_term (< current) in an accepted response is ignored without mutating grant.
        st.handle_message(
            hdr(corr3),
            WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 7,
                lease_term: LeaseTerm(2),
                lease_duration_ms: 10_000,
                fence_margin_ms: 500,
                accepted: true,
            }),
            t_renew3 + Duration::from_millis(10),
            &mut out,
        );
        assert!(!st.is_self_fenced());
        assert_eq!(st.lease_granted_at(), t_renew2);
        assert_eq!(st.lease_duration_ms(), 3_000);
    }

    #[test]
    fn lease_renewal_refusal_and_expiry_trigger_self_fence() {
        let t0 = Instant::now();
        let join = JoinResponse {
            negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 2_000,
            fence_margin_ms: 400,
            tunnel_key: [0; 32],
            telemetry_interval_ms: 500,
        };

        // 1. Refused LeaseRenewResponse immediately self-fences and clears active sandboxes.
        let mut st = NullWorkerState::new_at(
            NullWorkerConfig::default(),
            "127.0.0.1:9000".to_owned(),
            &join,
            t0,
        )
        .unwrap();
        let mut out = Vec::new();
        st.handle_message(
            hdr(1),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(1, 1, 1, 100, 64)],
            }),
            t0,
            &mut out,
        );
        assert_eq!(st.active_count(), 1);
        out.clear();

        st.poll_timers(t0 + Duration::from_millis(800), &mut out);
        let corr = out[0].correlation_id;
        out.clear();

        st.handle_message(
            hdr(corr),
            WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 7,
                lease_term: LeaseTerm(3),
                lease_duration_ms: 2_000,
                fence_margin_ms: 400,
                accepted: false,
            }),
            t0 + Duration::from_millis(820),
            &mut out,
        );
        assert!(st.is_self_fenced());
        assert_eq!(st.active_count(), 0);
        assert_eq!(st.next_timer_deadline(), None);

        // Fenced worker refuses subsequent spawns with StaleLeaseTerm and rejects drain.
        st.handle_message(
            hdr(2),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(2),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(2, 2, 1, 100, 64)],
            }),
            t0 + Duration::from_millis(830),
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
        ));
        out.clear();

        st.handle_message(
            hdr(3),
            WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(3),
                deadline_ms: 1_000,
            }),
            t0 + Duration::from_millis(840),
            &mut out,
        );
        assert!(matches!(
            out[0].message,
            WorkerMessage::DrainResponse(r) if !r.accepted
        ));

        // 2. Monotonic expiry without any renewal reply triggers self-fence.
        let mut st2 = NullWorkerState::new_at(
            NullWorkerConfig::default(),
            "127.0.0.1:9000".to_owned(),
            &join,
            t0,
        )
        .unwrap();
        out.clear();
        st2.handle_message(
            hdr(1),
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(3, 3, 1, 100, 64)],
            }),
            t0,
            &mut out,
        );
        assert_eq!(st2.active_count(), 1);
        out.clear();

        st2.poll_timers(t0 + Duration::from_millis(1_600), &mut out);
        assert!(st2.is_self_fenced());
        assert_eq!(st2.active_count(), 0);
        assert!(out.is_empty());
    }
}
