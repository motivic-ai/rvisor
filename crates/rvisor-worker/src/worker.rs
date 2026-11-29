#![forbid(unsafe_code)]

//! Core `rvisor-worker` state machine, one-round-trip `join`, batched `spawn`
//! with independent per-item replies, fencing, cancellation tombstones,
//! termination routing, drain handling, and exit outbox delivery.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelResponse, CancelStatus, DrainRequest,
    DrainResponse, ExitRecord, ExitReport, JobId, JobLimits, JoinRequest, LeaderTerm, LeaseTerm,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, RefusalReason,
    RequestId, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnReadyEvent, SpawnSource,
    TerminateRequest, TerminateResponse, TerminateStatus, WorkerId, WorkerMessage,
    is_supported_version,
};

use crate::cli::WorkerConfig;
use crate::journal::{
    ActiveSandboxRecord, CompletedOutcome, CompletedRequestRecord, JournalData, JournalStore,
    TombstoneRecord, now_unix_ms,
};
use crate::probe::{ProbeOptions, default_identity, probe_host};
use crate::supervisor::{
    FreshLaunchSpec, ReattachedWarden, RecoveryOutcome, SandboxControl, TerminateDelivery,
    probe_and_reattach, spawn_fresh_supervisor, spawn_reattached_supervisor,
};
use crate::wire::{FrameWriter, read_worker_frame, write_worker_frame};

/// Retry cadence for unacknowledged `ExitReport` outbox entries.
const EXIT_OUTBOX_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Maximum number of recently exited job epochs retained in memory for
/// `TerminateStatus::AlreadyExited` replies (entries still in `exit_outbox`
/// are never evicted).
const MAX_EXITED_SANDBOXES: usize = 4096;

/// Maximum UTF-8 byte length persisted for a startup-failure message in
/// `completed_requests`.
const MAX_COMPLETED_ERROR_MESSAGE_BYTES: usize = 512;

/// Write timeout applied to the control-plane connection so a stalled peer
/// cannot block shutdown or the outbox flusher indefinitely.
const CP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of concurrently handled inbound `--listen` peer connections.
const MAX_INBOUND_PEERS: usize = 32;

/// Read/write timeouts applied to accepted inbound `--listen` peer sockets.
const INBOUND_PEER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const INBOUND_PEER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll interval for the non-blocking inbound listener when idle.
const LISTENER_IDLE_POLL: Duration = Duration::from_millis(10);

/// Measured phase timings for the one-round-trip worker `join` path.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct JoinTrace {
    pub probe_us: u64,
    pub bind_us: u64,
    pub connect_us: u64,
    pub join_rtt_us: u64,
    pub total_us: u64,
}

#[derive(Clone, Debug)]
enum RequestOutcome {
    Starting,
    Running {
        job_id: JobId,
        epoch: PlacementEpoch,
        control_endpoint: String,
    },
    Failed {
        job_id: JobId,
        epoch: PlacementEpoch,
        code: i32,
        message: String,
        deadline_unix_ms: u64,
    },
    Exited {
        job_id: JobId,
        epoch: PlacementEpoch,
        deadline_unix_ms: u64,
    },
}

struct ActiveSandboxEntry {
    record: ActiveSandboxRecord,
    control: Arc<SandboxControl>,
}

type ExitOutboxKey = (JobId, Attempt, PlacementEpoch);

struct WorkerState {
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    lease_granted_at: Instant,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    total_cpu_millis: u32,
    total_memory_mib: u32,
    used_cpu_millis: u32,
    used_memory_mib: u32,
    draining: bool,
    shutdown: bool,
    drain_deadline: Option<Instant>,
    highest_leader_term: LeaderTerm,
    tombstones: HashMap<(RequestId, Attempt), u64>,
    sandboxes: HashMap<JobId, ActiveSandboxEntry>,
    request_index: HashMap<(RequestId, Attempt), RequestOutcome>,
    exited_sandboxes: HashMap<JobId, PlacementEpoch>,
    exited_sandbox_order: VecDeque<JobId>,
    exit_outbox: HashMap<ExitOutboxKey, ExitRecord>,
}

impl WorkerState {
    fn snapshot_journal(&self) -> JournalData {
        let mut tombstones: Vec<TombstoneRecord> = self
            .tombstones
            .iter()
            .map(
                |(&(request_id, attempt), &deadline_unix_ms)| TombstoneRecord {
                    request_id,
                    attempt,
                    deadline_unix_ms,
                },
            )
            .collect();
        tombstones.sort_by_key(|t| (t.request_id, t.attempt.0));

        let mut active_jobs: Vec<ActiveSandboxRecord> =
            self.sandboxes.values().map(|e| e.record.clone()).collect();
        active_jobs.sort_by_key(|s| s.job_id);

        let mut completed_requests: Vec<CompletedRequestRecord> = self
            .request_index
            .iter()
            .filter_map(|(&(request_id, attempt), outcome)| match outcome {
                RequestOutcome::Starting | RequestOutcome::Running { .. } => None,
                RequestOutcome::Exited {
                    job_id,
                    epoch,
                    deadline_unix_ms,
                } => Some(CompletedRequestRecord {
                    request_id,
                    attempt,
                    job_id: *job_id,
                    epoch: *epoch,
                    deadline_unix_ms: *deadline_unix_ms,
                    outcome: CompletedOutcome::Exited,
                    code: 0,
                    message: String::new(),
                }),
                RequestOutcome::Failed {
                    job_id,
                    epoch,
                    code,
                    message,
                    deadline_unix_ms,
                } => Some(CompletedRequestRecord {
                    request_id,
                    attempt,
                    job_id: *job_id,
                    epoch: *epoch,
                    deadline_unix_ms: *deadline_unix_ms,
                    outcome: CompletedOutcome::Failed,
                    code: *code,
                    message: message.clone(),
                }),
            })
            .collect();
        completed_requests.sort_by_key(|c| (c.request_id, c.attempt.0));

        let mut exit_outbox: Vec<ExitRecord> = self.exit_outbox.values().copied().collect();
        exit_outbox.sort_by_key(|r| (r.job_id, r.attempt.0, r.epoch.0));

        JournalData {
            highest_leader_term: self.highest_leader_term,
            tombstones,
            active_jobs,
            completed_requests,
            exit_outbox,
        }
    }

    fn prune_expired_entries(&mut self, now_ms: u64) -> bool {
        let tomb_before = self.tombstones.len();
        self.tombstones.retain(|_, deadline| *deadline > now_ms);

        let req_before = self.request_index.len();
        self.request_index.retain(|_, outcome| match outcome {
            RequestOutcome::Starting | RequestOutcome::Running { .. } => true,
            RequestOutcome::Exited {
                deadline_unix_ms, ..
            }
            | RequestOutcome::Failed {
                deadline_unix_ms, ..
            } => *deadline_unix_ms > now_ms,
        });

        self.tombstones.len() != tomb_before || self.request_index.len() != req_before
    }

    fn record_exited_sandbox(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        match self.exited_sandboxes.entry(job_id) {
            Entry::Vacant(v) => {
                v.insert(epoch);
                self.exited_sandbox_order.push_back(job_id);
            }
            Entry::Occupied(mut o) => {
                if epoch.0 >= o.get().0 {
                    o.insert(epoch);
                }
            }
        }
        self.trim_exited_sandboxes();
    }

    fn trim_exited_sandboxes(&mut self) {
        let mut remaining = self.exited_sandbox_order.len();
        while self.exited_sandboxes.len() > MAX_EXITED_SANDBOXES && remaining > 0 {
            remaining -= 1;
            let Some(oldest) = self.exited_sandbox_order.pop_front() else {
                break;
            };
            if self.exit_outbox.keys().any(|(jid, _, _)| *jid == oldest) {
                self.exited_sandbox_order.push_back(oldest);
            } else {
                self.exited_sandboxes.remove(&oldest);
            }
        }
    }

    fn lease_expired(&self, now: Instant) -> bool {
        // When lease_duration_ms <= fence_margin_ms, the fenced window is 0 -> expired.
        if self.lease_duration_ms <= self.fence_margin_ms {
            return true;
        }
        let fenced_window = Duration::from_millis(self.lease_duration_ms - self.fence_margin_ms);
        match self.lease_granted_at.checked_add(fenced_window) {
            Some(fenced_deadline) => now >= fenced_deadline,
            None => now.saturating_duration_since(self.lease_granted_at) >= fenced_window,
        }
    }

    fn remaining_fenced_lease_ms(&self, now: Instant) -> u64 {
        let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        if fenced_window_ms == 0 {
            return 0;
        }
        let fenced_window = Duration::from_millis(fenced_window_ms);
        let rem = match self.lease_granted_at.checked_add(fenced_window) {
            Some(fenced_deadline) => fenced_deadline.saturating_duration_since(now),
            None => {
                fenced_window.saturating_sub(now.saturating_duration_since(self.lease_granted_at))
            }
        };
        u64::try_from(rem.as_millis()).unwrap_or(u64::MAX)
    }

    fn can_fit(&self, limits: JobLimits) -> bool {
        let Some(next_cpu) = self.used_cpu_millis.checked_add(limits.cpu_millis) else {
            return false;
        };
        let Some(next_mem) = self.used_memory_mib.checked_add(limits.memory_mib) else {
            return false;
        };
        next_cpu <= self.total_cpu_millis && next_mem <= self.total_memory_mib
    }

    fn reserve(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_add(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_add(limits.memory_mib);
    }

    fn release(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_sub(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_sub(limits.memory_mib);
    }
}

/// Shared runtime state accessed by the control-plane loop, inbound listener
/// connections, per-sandbox supervisors, and exit-outbox flusher.
pub struct WorkerShared {
    blob_dir: PathBuf,
    warden_bin: PathBuf,
    journal: JournalStore,
    state: Mutex<WorkerState>,
    outbox_cv: Condvar,
    shutdown_mu: Mutex<bool>,
    shutdown_cv: Condvar,
    shutdown: AtomicBool,
    next_corr_id: AtomicU64,
}

impl WorkerShared {
    /// Persist the current state snapshot into `--journal-dir` atomically while
    /// holding `state` so journal writes are strictly linearizable.
    fn persist_locked(&self, state: &WorkerState) -> io::Result<()> {
        let data = state.snapshot_journal();
        self.journal.save(&data)
    }

    pub(crate) fn mark_sandbox_running(
        &self,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        control_endpoint: String,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.sandboxes.contains_key(&job_id) {
            state.request_index.insert(
                (request_id, attempt),
                RequestOutcome::Running {
                    job_id,
                    epoch,
                    control_endpoint,
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_startup_failure(
        &self,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        deadline_unix_ms: u64,
        code: i32,
        message: String,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_deadline = if let Some(entry) = state.sandboxes.remove(&job_id) {
            state.release(entry.record.limits);
            entry.record.deadline_unix_ms
        } else {
            deadline_unix_ms
        };
        let now_ms = now_unix_ms();
        if effective_deadline > now_ms {
            state.request_index.insert(
                (request_id, attempt),
                RequestOutcome::Failed {
                    job_id,
                    epoch,
                    code,
                    message: truncate_utf8(message, MAX_COMPLETED_ERROR_MESSAGE_BYTES),
                    deadline_unix_ms: effective_deadline,
                },
            );
        } else {
            state.request_index.remove(&(request_id, attempt));
        }
        state.prune_expired_entries(now_ms);
        if let Err(err) = self.persist_locked(&state) {
            eprintln!("rvisor-worker: failed to persist worker journal on startup failure: {err}");
        }
    }

    pub(crate) fn rollback_reattached_in_memory(&self, job_id: JobId) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.remove(&job_id) {
            state.release(entry.record.limits);
            state
                .request_index
                .remove(&(entry.record.request_id, entry.record.attempt));
        }
    }

    pub(crate) fn record_sandbox_exit(
        &self,
        record: ExitRecord,
        socket_path: &Path,
        exit_journal_path: &Path,
    ) {
        let persisted = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now_ms = now_unix_ms();
            if let Some(entry) = state.sandboxes.remove(&record.job_id) {
                state.release(entry.record.limits);
                if entry.record.deadline_unix_ms > now_ms {
                    state.request_index.insert(
                        (entry.record.request_id, entry.record.attempt),
                        RequestOutcome::Exited {
                            job_id: record.job_id,
                            epoch: record.epoch,
                            deadline_unix_ms: entry.record.deadline_unix_ms,
                        },
                    );
                } else {
                    state
                        .request_index
                        .remove(&(entry.record.request_id, entry.record.attempt));
                }
            }
            state.prune_expired_entries(now_ms);
            state.record_exited_sandbox(record.job_id, record.epoch);
            state
                .exit_outbox
                .insert((record.job_id, record.attempt, record.epoch), record);
            self.persist_locked(&state)
        };

        match persisted {
            Ok(()) => {
                // Remove per-sandbox files ONLY after the worker journal has durably
                // captured the ExitRecord in `exit_outbox`.
                let _ = fs::remove_file(socket_path);
                let _ = fs::remove_file(exit_journal_path);
            }
            Err(err) => {
                // Keep `exit_journal_path` (and socket) intact on disk so a restart
                // can still recover the `ExitRecord` from the warden's exit journal.
                eprintln!(
                    "rvisor-worker: failed to persist worker journal on sandbox exit \
                     (preserving exit journal {}): {err}",
                    exit_journal_path.display()
                );
            }
        }

        self.outbox_cv.notify_all();
    }

    fn next_correlation_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    fn sandbox_paths(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    ) -> (PathBuf, PathBuf) {
        let tag = format!(
            "{:x}-{:x}-{:x}-{:x}",
            job_id.shard, job_id.sequence, attempt.0, epoch.0
        );
        let dir = self.journal.dir();
        (
            dir.join(format!("s-{tag}.sock")),
            dir.join(format!("s-{tag}.exit")),
        )
    }
}

/// Run the `rvisor-worker` daemon until the control-plane connection closes.
pub fn run(config: WorkerConfig) -> io::Result<()> {
    let total_start = Instant::now();
    fs::create_dir_all(&config.blob_dir)?;
    let journal = JournalStore::open(config.journal_dir.clone())?;
    let loaded = journal.load()?;

    // Recover any prior state from `--journal-dir` (zero work on a fresh host).
    let now_ms = now_unix_ms();
    let mut tombstones: HashMap<(RequestId, Attempt), u64> = HashMap::new();
    let mut journal_dirty = false;
    for t in loaded.tombstones {
        if t.deadline_unix_ms > now_ms {
            tombstones.insert((t.request_id, t.attempt), t.deadline_unix_ms);
        } else {
            journal_dirty = true;
        }
    }

    let mut exit_outbox: HashMap<ExitOutboxKey, ExitRecord> = HashMap::new();
    let mut exited_sandboxes: HashMap<JobId, PlacementEpoch> = HashMap::new();
    let mut exited_sandbox_order: VecDeque<JobId> = VecDeque::new();
    for rec in loaded.exit_outbox {
        exit_outbox.insert((rec.job_id, rec.attempt, rec.epoch), rec);
        match exited_sandboxes.entry(rec.job_id) {
            Entry::Vacant(v) => {
                v.insert(rec.epoch);
                exited_sandbox_order.push_back(rec.job_id);
            }
            Entry::Occupied(mut o) => {
                if rec.epoch.0 >= o.get().0 {
                    o.insert(rec.epoch);
                }
            }
        }
    }

    let mut request_index: HashMap<(RequestId, Attempt), RequestOutcome> = HashMap::new();
    for c in loaded.completed_requests {
        if c.deadline_unix_ms > now_ms {
            let outcome = match c.outcome {
                CompletedOutcome::Exited => {
                    match exited_sandboxes.entry(c.job_id) {
                        Entry::Vacant(v) => {
                            v.insert(c.epoch);
                            exited_sandbox_order.push_back(c.job_id);
                        }
                        Entry::Occupied(mut o) => {
                            if c.epoch.0 >= o.get().0 {
                                o.insert(c.epoch);
                            }
                        }
                    }
                    RequestOutcome::Exited {
                        job_id: c.job_id,
                        epoch: c.epoch,
                        deadline_unix_ms: c.deadline_unix_ms,
                    }
                }
                CompletedOutcome::Failed => RequestOutcome::Failed {
                    job_id: c.job_id,
                    epoch: c.epoch,
                    code: c.code,
                    message: c.message,
                    deadline_unix_ms: c.deadline_unix_ms,
                },
            };
            request_index.insert((c.request_id, c.attempt), outcome);
        } else {
            journal_dirty = true;
        }
    }

    let mut recovered_sandboxes: HashMap<JobId, ActiveSandboxEntry> = HashMap::new();
    let mut reattached_wardens: Vec<ReattachedWarden> = Vec::new();
    let mut consumed_exit_journals: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let mut used_cpu_millis: u32 = 0;
    let mut used_memory_mib: u32 = 0;

    for active in loaded.active_jobs {
        match probe_and_reattach(&active) {
            RecoveryOutcome::StillAlive(reattached) => {
                used_cpu_millis = used_cpu_millis.saturating_add(active.limits.cpu_millis);
                used_memory_mib = used_memory_mib.saturating_add(active.limits.memory_mib);
                let endpoint = active.control_socket_path.to_string_lossy().into_owned();
                request_index.insert(
                    (active.request_id, active.attempt),
                    RequestOutcome::Running {
                        job_id: active.job_id,
                        epoch: active.epoch,
                        control_endpoint: endpoint,
                    },
                );
                recovered_sandboxes.insert(
                    active.job_id,
                    ActiveSandboxEntry {
                        record: active,
                        control: Arc::clone(&reattached.control),
                    },
                );
                reattached_wardens.push(reattached);
            }
            RecoveryOutcome::RecoveredExit {
                record,
                consume_exit_journal,
            } => {
                journal_dirty = true;
                if active.deadline_unix_ms > now_ms {
                    request_index.insert(
                        (active.request_id, active.attempt),
                        RequestOutcome::Exited {
                            job_id: active.job_id,
                            epoch: active.epoch,
                            deadline_unix_ms: active.deadline_unix_ms,
                        },
                    );
                }
                match exited_sandboxes.entry(record.job_id) {
                    Entry::Vacant(v) => {
                        v.insert(record.epoch);
                        exited_sandbox_order.push_back(record.job_id);
                    }
                    Entry::Occupied(mut o) => {
                        if record.epoch.0 >= o.get().0 {
                            o.insert(record.epoch);
                        }
                    }
                }
                exit_outbox.insert((record.job_id, record.attempt, record.epoch), record);
                if consume_exit_journal {
                    consumed_exit_journals
                        .push((active.control_socket_path, Some(active.exit_journal_path)));
                } else {
                    consumed_exit_journals.push((active.control_socket_path, None));
                }
            }
        }
    }

    let warden_bin = config.resolved_warden_bin();

    // 1. Fast host capability probe (off network/DNS).
    let probe_start = Instant::now();
    let probe = probe_host(&ProbeOptions {
        reclaimable: config.reclaimable,
        reclaim_notice_ms: config.reclaim_notice_ms,
        warden_bin: warden_bin.clone(),
    });
    let identity = config.identity.clone().unwrap_or_else(default_identity);
    let probe_us = elapsed_us(probe_start);

    // 2. Bind `--listen` directly without DNS lookups for IP literals.
    let bind_start = Instant::now();
    let listener = bind_tcp_fast(&config.listen)?;
    listener.set_nonblocking(true)?;
    let bound_addr = listener.local_addr()?;
    if let Some(ref addr_file) = config.addr_file {
        write_addr_file_atomic(addr_file, bound_addr)?;
    }
    let bind_us = elapsed_us(bind_start);

    // 3. Connect to `--control-plane` (TCP_NODELAY) and complete one-round-trip join.
    let connect_start = Instant::now();
    let mut cp_stream = connect_tcp_fast(&config.control_plane)?;
    let _ = cp_stream.set_nodelay(true);
    let connect_us = elapsed_us(connect_start);

    // Anchor lease grant time BEFORE sending JoinRequest so network RTT never
    // shifts the worker fence past the control plane's grant window.
    let join_start = Instant::now();
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity,
        listen_addr: bound_addr.to_string(),
        probe: probe.clone(),
    });
    write_worker_frame(&mut cp_stream, &join_req, 1)?;

    let join_resp = match read_worker_frame(&mut cp_stream)? {
        Some((_, WorkerMessage::JoinResponse(resp))) => resp,
        Some((_, other)) => {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("expected JoinResponse on join, got {other:?}"),
            ));
        }
        None => {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "control plane closed connection before JoinResponse",
            ));
        }
    };
    if !is_supported_version(join_resp.negotiated_protocol_version) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "control plane negotiated unsupported protocol version {}",
                join_resp.negotiated_protocol_version
            ),
        ));
    }
    let negotiated_protocol_version = join_resp.negotiated_protocol_version;
    let lease_granted_at = join_start;
    let join_rtt_us = elapsed_us(join_start);
    let total_us = elapsed_us(total_start);

    let trace = JoinTrace {
        probe_us,
        bind_us,
        connect_us,
        join_rtt_us,
        total_us,
    };
    eprintln!(
        "join_trace worker_id={} lease_term={} proto={} probe_us={} bind_us={} connect_us={} join_rtt_us={} total_us={}",
        join_resp.worker_id,
        join_resp.lease_term.0,
        negotiated_protocol_version,
        trace.probe_us,
        trace.bind_us,
        trace.connect_us,
        trace.join_rtt_us,
        trace.total_us,
    );

    let mut worker_state = WorkerState {
        worker_id: join_resp.worker_id,
        lease_term: join_resp.lease_term,
        lease_granted_at,
        lease_duration_ms: join_resp.lease_duration_ms,
        fence_margin_ms: join_resp.fence_margin_ms,
        total_cpu_millis: probe.total_cpu_millis,
        total_memory_mib: probe.total_memory_mib,
        used_cpu_millis,
        used_memory_mib,
        draining: false,
        shutdown: false,
        drain_deadline: None,
        highest_leader_term: loaded.highest_leader_term,
        tombstones,
        sandboxes: recovered_sandboxes,
        request_index,
        exited_sandboxes,
        exited_sandbox_order,
        exit_outbox,
    };
    worker_state.trim_exited_sandboxes();

    if journal_dirty {
        journal.save(&worker_state.snapshot_journal())?;
        for (sock, ej) in consumed_exit_journals {
            let _ = fs::remove_file(sock);
            if let Some(ej_path) = ej {
                let _ = fs::remove_file(ej_path);
            }
        }
    }

    let shared = Arc::new(WorkerShared {
        blob_dir: config.blob_dir,
        warden_bin,
        journal,
        state: Mutex::new(worker_state),
        outbox_cv: Condvar::new(),
        shutdown_mu: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        shutdown: AtomicBool::new(false),
        next_corr_id: AtomicU64::new(1_000_000),
    });

    let cp_writer = Arc::new(FrameWriter::with_protocol_version(
        cp_stream.try_clone()?,
        negotiated_protocol_version,
    ));
    let _ = cp_writer.set_write_timeout(Some(CP_WRITE_TIMEOUT));

    // Spawn re-attached warden supervisors recovered from `--journal-dir`.
    for reattached in reattached_wardens {
        spawn_reattached_supervisor(Arc::clone(&shared), reattached)?;
    }

    // Spawn the exit outbox flusher (flushes recovered exits immediately and retries until ExitAck).
    let flusher_shared = Arc::clone(&shared);
    let flusher_writer = Arc::clone(&cp_writer);
    let flusher_handle = thread::Builder::new()
        .name("exit-outbox".into())
        .spawn(move || run_exit_outbox_flusher(flusher_shared, flusher_writer))?;

    // Spawn inbound `--listen` accept loop so direct control callers (e.g. terminate) also work.
    let listener_shared = Arc::clone(&shared);
    let listener_handle = match thread::Builder::new()
        .name("worker-listen".into())
        .spawn(move || run_inbound_listener(listener, listener_shared, negotiated_protocol_version))
    {
        Ok(h) => h,
        Err(err) => {
            {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.shutdown = true;
                shared.shutdown.store(true, Ordering::Release);
            }
            shared.outbox_cv.notify_all();
            cp_writer.shutdown();
            let _ = flusher_handle.join();
            return Err(err);
        }
    };

    // Main bidirectional control-plane read loop.
    let loop_result = run_connection_loop(
        cp_stream,
        Arc::clone(&cp_writer),
        Arc::clone(&shared),
        false,
    );

    // Clean shutdown without killing live wardens (wardens survive worker process restart).
    // Set `state.shutdown` and `shutdown_mu` while holding their mutexes so neither
    // the flusher nor the inbound listener can miss the wakeup.
    {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        shared.shutdown.store(true, Ordering::Release);
    }
    {
        let mut flag = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
        *flag = true;
    }
    shared.outbox_cv.notify_all();
    shared.shutdown_cv.notify_all();
    cp_writer.shutdown();
    let _ = flusher_handle.join();
    let _ = listener_handle.join();

    loop_result
}

fn run_inbound_listener(listener: TcpListener, shared: Arc<WorkerShared>, protocol_version: u16) {
    let mut peers: Vec<(Arc<FrameWriter>, JoinHandle<()>)> = Vec::new();
    let mut next_peer_id: u64 = 0;

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                reap_finished_peers(&mut peers);
                if peers.len() >= MAX_INBOUND_PEERS {
                    // Enforce bounded concurrency by dropping excess connections cleanly.
                    drop(stream);
                    continue;
                }
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(INBOUND_PEER_READ_TIMEOUT));
                let _ = stream.set_write_timeout(Some(INBOUND_PEER_WRITE_TIMEOUT));
                let Ok(write_half) = stream.try_clone() else {
                    continue;
                };
                let writer = Arc::new(FrameWriter::with_protocol_version(
                    write_half,
                    protocol_version,
                ));
                let peer_writer = Arc::clone(&writer);
                let conn_shared = Arc::clone(&shared);
                next_peer_id = next_peer_id.wrapping_add(1);
                if let Ok(handle) = thread::Builder::new()
                    .name(format!("worker-peer-{next_peer_id}"))
                    .spawn(move || {
                        let _ = run_connection_loop(stream, peer_writer, conn_shared, true);
                    })
                {
                    peers.push((writer, handle));
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                reap_finished_peers(&mut peers);
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, LISTENER_IDLE_POLL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, LISTENER_IDLE_POLL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
        }
    }

    // Shut down all active peer sockets so blocked reads wake immediately, then join.
    for (writer, _) in &peers {
        writer.shutdown();
    }
    for (_, handle) in peers {
        let _ = handle.join();
    }
}

fn reap_finished_peers(peers: &mut Vec<(Arc<FrameWriter>, JoinHandle<()>)>) {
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

fn run_connection_loop(
    mut stream: TcpStream,
    writer: Arc<FrameWriter>,
    shared: Arc<WorkerShared>,
    is_inbound_peer: bool,
) -> io::Result<()> {
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        let frame = match read_worker_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::ConnectionAborted
                ) =>
            {
                return Ok(());
            }
            Err(e)
                if is_inbound_peer
                    && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e),
        };

        let (hdr, msg) = frame;
        match msg {
            WorkerMessage::SpawnBatch(batch) => {
                if let Err(err) = handle_spawn_batch(&shared, &writer, hdr.correlation_id, batch) {
                    eprintln!("rvisor-worker: journal persistence error during SpawnBatch: {err}");
                    return Err(err);
                }
            }
            WorkerMessage::CancelRequest(req) => {
                if let Err(err) = handle_cancel_request(&shared, &writer, hdr.correlation_id, req) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during CancelRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::TerminateRequest(req) => {
                if let Err(err) =
                    handle_terminate_request(&shared, &writer, hdr.correlation_id, req)
                {
                    eprintln!(
                        "rvisor-worker: journal persistence error during TerminateRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::DrainRequest(req) => {
                handle_drain_request(&shared, &writer, hdr.correlation_id, req);
            }
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                handle_exit_ack(&shared, job_id, attempt, epoch);
            }
            _ => {
                // Ignore unexpected message directions on an established session.
            }
        }
    }
}

fn handle_spawn_batch(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    batch: SpawnBatch,
) -> io::Result<()> {
    if batch.items.is_empty() {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if batch.lease_term == state.lease_term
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
        process_single_spawn_item(
            shared,
            writer,
            correlation_id,
            batch.leader_term,
            batch.lease_term,
            item,
        )?;
    }
    Ok(())
}

enum ItemAdmission {
    Refuse(RefusalReason),
    IdempotentAdmitted(Option<SpawnReadyEvent>),
    Launch(Box<FreshLaunchSpec>),
}

fn process_single_spawn_item(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
    item: SpawnItem,
) -> io::Result<()> {
    let admission = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // Check LeaseTerm & lease expiration FIRST; never mutate highest_leader_term
        // when the LeaseTerm is stale or the lease has expired.
        if lease_term != state.lease_term || state.lease_expired(now) {
            ItemAdmission::Refuse(RefusalReason::StaleLeaseTerm)
        } else if leader_term < state.highest_leader_term {
            ItemAdmission::Refuse(RefusalReason::StaleLeaderTerm)
        } else {
            let now_ms = now_unix_ms();
            state.prune_expired_entries(now_ms);
            let key = (item.request_id, item.attempt);
            let prev_leader_term = state.highest_leader_term;
            let leader_term_advanced = leader_term > prev_leader_term;

            if state.tombstones.contains_key(&key) {
                if leader_term_advanced {
                    state.highest_leader_term = leader_term;
                    if let Err(err) = shared.persist_locked(&state) {
                        state.highest_leader_term = prev_leader_term;
                        return Err(err);
                    }
                }
                ItemAdmission::Refuse(RefusalReason::Tombstoned)
            } else if let Some(existing) = state.request_index.get(&key).cloned() {
                if leader_term_advanced {
                    state.highest_leader_term = leader_term;
                    if let Err(err) = shared.persist_locked(&state) {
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
                ItemAdmission::IdempotentAdmitted(ready_replay)
            } else {
                admit_fresh_item(
                    shared,
                    &mut state,
                    writer,
                    correlation_id,
                    leader_term,
                    now_ms,
                    item,
                )?
            }
        }
    };

    match admission {
        ItemAdmission::Refuse(reason) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                decision: AdmitDecision::Refused(reason),
            });
            let _ = writer.send(&reply, correlation_id);
        }
        ItemAdmission::IdempotentAdmitted(ready_replay) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                decision: AdmitDecision::Admitted,
            });
            let _ = writer.send(&reply, correlation_id);
            if let Some(ev) = ready_replay {
                let _ = writer.send(&WorkerMessage::SpawnReadyEvent(ev), correlation_id);
            }
        }
        ItemAdmission::Launch(launch_spec) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                decision: AdmitDecision::Admitted,
            });
            let _ = writer.send(&reply, correlation_id);
            if let Err(err) = spawn_fresh_supervisor(Arc::clone(shared), *launch_spec) {
                eprintln!("rvisor-worker: failed to spawn supervisor thread: {err}");
            }
        }
    }
    Ok(())
}

fn admit_fresh_item(
    shared: &WorkerShared,
    state: &mut WorkerState,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    leader_term: LeaderTerm,
    now_ms: u64,
    item: SpawnItem,
) -> io::Result<ItemAdmission> {
    let prev_leader_term = state.highest_leader_term;
    let leader_term_advanced = leader_term > prev_leader_term;

    // Enforce the exact same `<= now_ms` cutoff used by `prune_expired_entries`
    // and `handle_cancel_request`: once a request's deadline has passed, its
    // tombstone or completed-request record may have been evicted, so a delayed
    // fresh SpawnBatch MUST be refused rather than bypassing cancellation or
    // re-executing a finished attempt.
    let refusal = if item.deadline_unix_ms <= now_ms {
        Some(RefusalReason::Tombstoned)
    } else if state.draining {
        Some(RefusalReason::Draining)
    } else if !matches!(item.source, SpawnSource::ColdBoot { .. }) {
        Some(RefusalReason::UnsupportedBuild)
    } else if state.sandboxes.contains_key(&item.job_id) {
        Some(RefusalReason::InvalidSpec)
    } else if !state.can_fit(item.limits) {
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

    let SpawnSource::ColdBoot { spec: spec_blob } = item.source else {
        unreachable!("checked above");
    };

    let (socket_path, exit_journal_path) =
        shared.sandbox_paths(item.job_id, item.attempt, item.epoch);
    let lease_deadline_ms = state.remaining_fenced_lease_ms(Instant::now());
    let control = Arc::new(SandboxControl::new());
    let key = (item.request_id, item.attempt);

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
        },
    );
    state.request_index.insert(key, RequestOutcome::Starting);

    if let Err(err) = shared.persist_locked(state) {
        // Roll back all in-memory state and capacity; do not admit or launch a warden.
        state.highest_leader_term = prev_leader_term;
        state.sandboxes.remove(&item.job_id);
        state.request_index.remove(&key);
        state.release(item.limits);
        return Err(err);
    }

    Ok(ItemAdmission::Launch(Box::new(FreshLaunchSpec {
        item,
        spec_blob,
        worker_id: state.worker_id,
        lease_deadline_ms,
        socket_path,
        exit_journal_path,
        warden_bin: shared.warden_bin.clone(),
        blob_dir: shared.blob_dir.clone(),
        correlation_id,
        reply_writer: Arc::clone(writer),
        control,
    })))
}

fn handle_cancel_request(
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

        if req.lease_term != state.lease_term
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

fn handle_terminate_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: TerminateRequest,
) -> io::Result<()> {
    enum Lookup {
        Immediate(TerminateStatus),
        Deliver(Arc<SandboxControl>),
    }

    let lookup = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if req.lease_term != state.lease_term
            || state.lease_expired(now)
            || req.leader_term < state.highest_leader_term
        {
            Lookup::Immediate(TerminateStatus::StaleTerm)
        } else {
            if req.leader_term > state.highest_leader_term {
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
                Lookup::Immediate(TerminateStatus::NotFound)
            }
        }
    };

    let status = match lookup {
        Lookup::Immediate(s) => s,
        Lookup::Deliver(control) => match control.request_terminate(req.grace_ms) {
            TerminateDelivery::Delivered => TerminateStatus::Delivered,
            TerminateDelivery::AlreadyGone => TerminateStatus::AlreadyExited,
        },
    };

    let resp = WorkerMessage::TerminateResponse(TerminateResponse {
        job_id: req.job_id,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
    Ok(())
}

fn handle_drain_request(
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
    let _ = writer.send(&WorkerMessage::DrainResponse(resp), correlation_id);
    if should_flush {
        shared.outbox_cv.notify_all();
    }
}

fn handle_exit_ack(shared: &WorkerShared, job_id: JobId, attempt: Attempt, epoch: PlacementEpoch) {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let key = (job_id, attempt, epoch);
    if let Some(removed) = state.exit_outbox.remove(&key) {
        state.trim_exited_sandboxes();
        if let Err(err) = shared.persist_locked(&state) {
            state.exit_outbox.insert(key, removed);
            eprintln!("rvisor-worker: failed to persist worker journal on ExitAck: {err}");
        }
    }
}

fn run_exit_outbox_flusher(shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
    loop {
        let (lease_term, pending): (LeaseTerm, Vec<ExitRecord>) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                if !state.exit_outbox.is_empty() {
                    let mut recs: Vec<ExitRecord> = state.exit_outbox.values().copied().collect();
                    recs.sort_by_key(|r| (r.job_id, r.attempt.0, r.epoch.0));
                    break (state.lease_term, recs);
                }
                state = shared
                    .outbox_cv
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        for record in pending {
            if shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            let msg = WorkerMessage::ExitReport(ExitReport { lease_term, record });
            let corr = shared.next_correlation_id();
            if cp_writer.send(&msg, corr).is_err() {
                return;
            }
        }

        // Sleep until either a new exit/drain/shutdown wakes us or retry interval elapses.
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return;
        }
        let _ = shared
            .outbox_cv
            .wait_timeout(state, EXIT_OUTBOX_RETRY_INTERVAL)
            .unwrap_or_else(|e| e.into_inner());
    }
}

fn bind_tcp_fast(addr: &str) -> io::Result<TcpListener> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpListener::bind(sock)
    } else {
        TcpListener::bind(addr)
    }
}

fn connect_tcp_fast(addr: &str) -> io::Result<TcpStream> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpStream::connect(sock)
    } else {
        TcpStream::connect(addr)
    }
}

fn write_addr_file_atomic(path: &Path, addr: SocketAddr) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = PathBuf::from(tmp);
    {
        let mut f = File::create(&tmp_path)?;
        writeln!(f, "{addr}")?;
    }
    fs::rename(&tmp_path, path)
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_worker_state(lease_duration_ms: u64, fence_margin_ms: u64) -> WorkerState {
        WorkerState {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            lease_granted_at: Instant::now(),
            lease_duration_ms,
            fence_margin_ms,
            total_cpu_millis: 4000,
            total_memory_mib: 4096,
            used_cpu_millis: 0,
            used_memory_mib: 0,
            draining: false,
            shutdown: false,
            drain_deadline: None,
            highest_leader_term: LeaderTerm(1),
            tombstones: HashMap::new(),
            sandboxes: HashMap::new(),
            request_index: HashMap::new(),
            exited_sandboxes: HashMap::new(),
            exited_sandbox_order: VecDeque::new(),
            exit_outbox: HashMap::new(),
        }
    }

    #[test]
    fn lease_fence_edge_cases_and_u64_max_no_panic() {
        let now = Instant::now();

        let equal = test_worker_state(5_000, 5_000);
        assert!(equal.lease_expired(now));
        assert_eq!(equal.remaining_fenced_lease_ms(now), 0);

        let shorter = test_worker_state(3_000, 5_000);
        assert!(shorter.lease_expired(now));
        assert_eq!(shorter.remaining_fenced_lease_ms(now), 0);

        let zero = test_worker_state(0, 0);
        assert!(zero.lease_expired(now));
        assert_eq!(zero.remaining_fenced_lease_ms(now), 0);

        let huge = test_worker_state(u64::MAX, 5_000);
        assert!(!huge.lease_expired(now));
        assert!(huge.remaining_fenced_lease_ms(now) > 0);
    }

    #[test]
    fn prune_expired_entries_evicts_expired_completed_and_tombstones_only() {
        let mut state = test_worker_state(30_000, 5_000);
        state.tombstones.insert(([1; 16], Attempt(1)), 100);
        state.tombstones.insert(([2; 16], Attempt(1)), 500);

        state
            .request_index
            .insert(([3; 16], Attempt(1)), RequestOutcome::Starting);
        state.request_index.insert(
            ([4; 16], Attempt(1)),
            RequestOutcome::Running {
                job_id: JobId::new(1, 4),
                epoch: PlacementEpoch(1),
                control_endpoint: "/tmp/s.sock".into(),
            },
        );
        state.request_index.insert(
            ([5; 16], Attempt(1)),
            RequestOutcome::Exited {
                job_id: JobId::new(1, 5),
                epoch: PlacementEpoch(1),
                deadline_unix_ms: 100,
            },
        );
        state.request_index.insert(
            ([6; 16], Attempt(1)),
            RequestOutcome::Exited {
                job_id: JobId::new(1, 6),
                epoch: PlacementEpoch(1),
                deadline_unix_ms: 500,
            },
        );
        state.request_index.insert(
            ([7; 16], Attempt(1)),
            RequestOutcome::Failed {
                job_id: JobId::new(1, 7),
                epoch: PlacementEpoch(1),
                code: 77,
                message: "expired fail".into(),
                deadline_unix_ms: 200,
            },
        );
        state.request_index.insert(
            ([8; 16], Attempt(1)),
            RequestOutcome::Failed {
                job_id: JobId::new(1, 8),
                epoch: PlacementEpoch(1),
                code: 77,
                message: "live fail".into(),
                deadline_unix_ms: 500,
            },
        );

        assert!(state.prune_expired_entries(200));
        assert!(!state.tombstones.contains_key(&([1; 16], Attempt(1))));
        assert!(state.tombstones.contains_key(&([2; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([3; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([4; 16], Attempt(1))));
        assert!(!state.request_index.contains_key(&([5; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([6; 16], Attempt(1))));
        assert!(!state.request_index.contains_key(&([7; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([8; 16], Attempt(1))));

        // Second prune at same timestamp is a no-op.
        assert!(!state.prune_expired_entries(200));
    }
}
