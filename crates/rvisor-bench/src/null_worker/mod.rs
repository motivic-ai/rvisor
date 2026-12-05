//! Protocol null worker (`rvisor-bench null-worker`, Package N5).
//!
//! Speaks the exact `rvisor_protocol::WorkerMessage` framed TCP wire protocol
//! without launching real wardens so the control plane can be stress-tested
//! independently of the sandbox runtime. Enforces real worker fencing
//! (`LeaseTerm`, `LeaderTerm`, `PlacementEpoch`), draining state, capacity
//! limits, `(request_id, attempt)` idempotency and tombstones with deadline
//! expiry, non-blocking per-item `SpawnAdmitReply` + `SpawnReadyEvent`, and
//! `ExitReport` retry until `ExitAck`.

mod runner;
mod state;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_protocol;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::fmt;
use std::io::Write;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Attempt, ExitReport, HostArch, HostProbe, JobId, JobLimits, LeaderTerm, LeaseTerm,
    PlacementEpoch, RequestId, WorkerId, WorkerMessage,
};

pub use runner::{read_frame_or_eof, run_null_worker, run_null_worker_with_shutdown};

use runner::log_line;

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
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
