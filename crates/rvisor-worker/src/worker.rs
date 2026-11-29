#![forbid(unsafe_code)]

//! Core `rvisor-worker` state machine, one-round-trip `join`, batched `spawn`
//! with independent per-item replies, fencing, cancellation tombstones,
//! termination routing, drain handling, and exit outbox delivery.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelResponse, CancelStatus, DrainRequest,
    DrainResponse, ExitRecord, ExitReport, JoinRequest, LeaderTerm, LeaseTerm, PlacementEpoch,
    ReadyOutcome, RefusalReason, RequestId, SandboxId, SandboxLimits, SpawnAdmitReply, SpawnBatch,
    SpawnItem, SpawnReadyEvent, SpawnSource, TerminateRequest, TerminateResponse, TerminateStatus,
    WorkerId, WorkerMessage,
};

use crate::cli::WorkerConfig;
use crate::journal::{
    ActiveSandboxRecord, JournalData, JournalStore, TombstoneRecord, now_unix_ms,
};
use crate::probe::{ProbeOptions, default_identity, probe_host};
use crate::supervisor::{
    FreshLaunchSpec, ReattachedWarden, RecoveryOutcome, SandboxControl, TerminateDelivery,
    probe_and_reattach, spawn_fresh_supervisor, spawn_reattached_supervisor,
};
use crate::wire::{FrameWriter, read_worker_frame, write_worker_frame};

/// Default TTL (1 hour) applied to tombstones recorded by `CancelRequest`,
/// which does not carry a request deadline on the wire.
const DEFAULT_TOMBSTONE_TTL_MS: u64 = 3_600_000;

/// Retry cadence for unacknowledged `ExitReport` outbox entries.
const EXIT_OUTBOX_RETRY_INTERVAL: Duration = Duration::from_millis(250);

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
        sandbox_id: SandboxId,
        epoch: PlacementEpoch,
        control_endpoint: String,
    },
    Failed {
        sandbox_id: SandboxId,
        epoch: PlacementEpoch,
        code: i32,
        message: String,
    },
    Exited,
}

struct ActiveSandboxEntry {
    record: ActiveSandboxRecord,
    control: Arc<SandboxControl>,
}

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
    sandboxes: HashMap<SandboxId, ActiveSandboxEntry>,
    request_index: HashMap<(RequestId, Attempt), RequestOutcome>,
    exited_sandboxes: HashMap<SandboxId, (PlacementEpoch, ExitRecord)>,
    exit_outbox: HashMap<SandboxId, ExitRecord>,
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

        let mut active_sandboxes: Vec<ActiveSandboxRecord> =
            self.sandboxes.values().map(|e| e.record.clone()).collect();
        active_sandboxes.sort_by_key(|s| s.sandbox_id);

        let mut exit_outbox: Vec<ExitRecord> = self.exit_outbox.values().copied().collect();
        exit_outbox.sort_by_key(|r| r.sandbox_id);

        JournalData {
            highest_leader_term: self.highest_leader_term,
            tombstones,
            active_sandboxes,
            exit_outbox,
        }
    }

    fn prune_expired_tombstones(&mut self, now_ms: u64) -> bool {
        let before = self.tombstones.len();
        self.tombstones
            .retain(|_, deadline| *deadline == 0 || *deadline > now_ms);
        self.tombstones.len() != before
    }

    fn lease_expired(&self, now: Instant) -> bool {
        let lease_deadline = self.lease_granted_at + Duration::from_millis(self.lease_duration_ms);
        if now >= lease_deadline {
            return true;
        }
        if self.lease_duration_ms > self.fence_margin_ms {
            let fenced_window_ms = self.lease_duration_ms - self.fence_margin_ms;
            let fenced_deadline = self.lease_granted_at + Duration::from_millis(fenced_window_ms);
            if now >= fenced_deadline {
                return true;
            }
        }
        false
    }

    fn remaining_fenced_lease_ms(&self, now: Instant) -> u64 {
        let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        let fenced_deadline = self.lease_granted_at + Duration::from_millis(fenced_window_ms);
        let rem = fenced_deadline.saturating_duration_since(now);
        u64::try_from(rem.as_millis()).unwrap_or(u64::MAX)
    }

    fn can_fit(&self, limits: SandboxLimits) -> bool {
        let Some(next_cpu) = self.used_cpu_millis.checked_add(limits.cpu_millis) else {
            return false;
        };
        let Some(next_mem) = self.used_memory_mib.checked_add(limits.memory_mib) else {
            return false;
        };
        next_cpu <= self.total_cpu_millis && next_mem <= self.total_memory_mib
    }

    fn reserve(&mut self, limits: SandboxLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_add(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_add(limits.memory_mib);
    }

    fn release(&mut self, limits: SandboxLimits) {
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
    shutdown: AtomicBool,
    next_corr_id: AtomicU64,
}

impl WorkerShared {
    /// Persist the current state snapshot into `--journal-dir` atomically while
    /// holding `state` so journal writes are strictly linearizable.
    fn persist_locked(&self, state: &WorkerState) {
        let data = state.snapshot_journal();
        if let Err(err) = self.journal.save(&data) {
            eprintln!("rvisor-worker: failed to persist worker journal: {err}");
        }
    }

    pub(crate) fn mark_sandbox_running(
        &self,
        sandbox_id: SandboxId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        control_endpoint: String,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.sandboxes.contains_key(&sandbox_id) {
            state.request_index.insert(
                (request_id, attempt),
                RequestOutcome::Running {
                    sandbox_id,
                    epoch,
                    control_endpoint,
                },
            );
        }
    }

    pub(crate) fn record_startup_failure(
        &self,
        sandbox_id: SandboxId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        code: i32,
        message: String,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.remove(&sandbox_id) {
            state.release(entry.record.limits);
        }
        state.request_index.insert(
            (request_id, attempt),
            RequestOutcome::Failed {
                sandbox_id,
                epoch,
                code,
                message,
            },
        );
        self.persist_locked(&state);
    }

    pub(crate) fn record_sandbox_exit(
        &self,
        record: ExitRecord,
        socket_path: &Path,
        exit_journal_path: &Path,
    ) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = state.sandboxes.remove(&record.sandbox_id) {
                state.release(entry.record.limits);
                state.request_index.insert(
                    (entry.record.request_id, entry.record.attempt),
                    RequestOutcome::Exited,
                );
            }
            state
                .exited_sandboxes
                .insert(record.sandbox_id, (record.epoch, record));
            state.exit_outbox.insert(record.sandbox_id, record);
            self.persist_locked(&state);
        }

        // Remove per-sandbox files ONLY after the worker journal has durably
        // captured the ExitRecord in `exit_outbox`.
        let _ = fs::remove_file(socket_path);
        let _ = fs::remove_file(exit_journal_path);

        self.outbox_cv.notify_all();
    }

    fn next_correlation_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    fn sandbox_paths(
        &self,
        sandbox_id: SandboxId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    ) -> (PathBuf, PathBuf) {
        let tag = format!(
            "{:x}-{:x}-{:x}-{:x}",
            sandbox_id.shard, sandbox_id.sequence, attempt.0, epoch.0
        );
        let dir = self.journal.dir();
        (
            dir.join(format!("s-{tag}.sock")),
            dir.join(format!("e-{tag}.bin")),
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
        if t.deadline_unix_ms == 0 || t.deadline_unix_ms > now_ms {
            tombstones.insert((t.request_id, t.attempt), t.deadline_unix_ms);
        } else {
            journal_dirty = true;
        }
    }

    let mut exit_outbox: HashMap<SandboxId, ExitRecord> = HashMap::new();
    let mut exited_sandboxes: HashMap<SandboxId, (PlacementEpoch, ExitRecord)> = HashMap::new();
    for rec in loaded.exit_outbox {
        exit_outbox.insert(rec.sandbox_id, rec);
        exited_sandboxes.insert(rec.sandbox_id, (rec.epoch, rec));
    }

    let mut recovered_sandboxes: HashMap<SandboxId, ActiveSandboxEntry> = HashMap::new();
    let mut request_index: HashMap<(RequestId, Attempt), RequestOutcome> = HashMap::new();
    let mut reattached_wardens: Vec<ReattachedWarden> = Vec::new();
    let mut consumed_exit_journals: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut used_cpu_millis: u32 = 0;
    let mut used_memory_mib: u32 = 0;

    for active in loaded.active_sandboxes {
        match probe_and_reattach(&active) {
            RecoveryOutcome::StillAlive(reattached) => {
                used_cpu_millis = used_cpu_millis.saturating_add(active.limits.cpu_millis);
                used_memory_mib = used_memory_mib.saturating_add(active.limits.memory_mib);
                let endpoint = active.control_socket_path.to_string_lossy().into_owned();
                request_index.insert(
                    (active.request_id, active.attempt),
                    RequestOutcome::Running {
                        sandbox_id: active.sandbox_id,
                        epoch: active.epoch,
                        control_endpoint: endpoint,
                    },
                );
                recovered_sandboxes.insert(
                    active.sandbox_id,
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
                request_index.insert((active.request_id, active.attempt), RequestOutcome::Exited);
                exited_sandboxes.insert(record.sandbox_id, (record.epoch, record));
                exit_outbox.insert(record.sandbox_id, record);
                if consume_exit_journal {
                    consumed_exit_journals
                        .push((active.control_socket_path, active.exit_journal_path));
                } else {
                    let _ = fs::remove_file(&active.control_socket_path);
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

    let join_start = Instant::now();
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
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
    let lease_granted_at = Instant::now();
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
        "join_trace worker_id={} lease_term={} probe_us={} bind_us={} connect_us={} join_rtt_us={} total_us={}",
        join_resp.worker_id,
        join_resp.lease_term.0,
        trace.probe_us,
        trace.bind_us,
        trace.connect_us,
        trace.join_rtt_us,
        trace.total_us,
    );

    let worker_state = WorkerState {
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
        exit_outbox,
    };

    if journal_dirty {
        journal.save(&worker_state.snapshot_journal())?;
        for (sock, ej) in consumed_exit_journals {
            let _ = fs::remove_file(sock);
            let _ = fs::remove_file(ej);
        }
    }

    let shared = Arc::new(WorkerShared {
        blob_dir: config.blob_dir,
        warden_bin,
        journal,
        state: Mutex::new(worker_state),
        outbox_cv: Condvar::new(),
        shutdown: AtomicBool::new(false),
        next_corr_id: AtomicU64::new(1_000_000),
    });

    let cp_writer = Arc::new(FrameWriter::new(cp_stream.try_clone()?));

    // Spawn re-attached warden supervisors recovered from `--journal-dir`.
    for reattached in reattached_wardens {
        spawn_reattached_supervisor(Arc::clone(&shared), reattached);
    }

    // Spawn the exit outbox flusher (flushes recovered exits immediately and retries until ExitAck).
    let flusher_shared = Arc::clone(&shared);
    let flusher_writer = Arc::clone(&cp_writer);
    let flusher_handle = thread::Builder::new()
        .name("exit-outbox".into())
        .spawn(move || run_exit_outbox_flusher(flusher_shared, flusher_writer))?;

    // Spawn inbound `--listen` accept loop so direct control callers (e.g. terminate) also work.
    let listener_shared = Arc::clone(&shared);
    let listener_handle = thread::Builder::new()
        .name("worker-listen".into())
        .spawn(move || run_inbound_listener(listener, listener_shared))?;

    // Main bidirectional control-plane read loop.
    let loop_result = run_connection_loop(cp_stream, cp_writer, Arc::clone(&shared));

    // Clean shutdown without killing live wardens (wardens survive worker process restart).
    // Set `state.shutdown` while holding the mutex paired with `outbox_cv` so the
    // flusher thread can never miss the shutdown wakeup.
    {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        shared.shutdown.store(true, Ordering::Release);
    }
    shared.outbox_cv.notify_all();
    let wake_addr = wake_socket_addr(bound_addr);
    let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(50));
    let _ = flusher_handle.join();
    let _ = listener_handle.join();

    loop_result
}

fn wake_socket_addr(bound: SocketAddr) -> SocketAddr {
    if bound.ip().is_unspecified() {
        match bound.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bound.port()),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), bound.port()),
        }
    } else {
        bound
    }
}

fn run_inbound_listener(listener: TcpListener, shared: Arc<WorkerShared>) {
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_nodelay(true);
                let Ok(write_half) = stream.try_clone() else {
                    continue;
                };
                let writer = Arc::new(FrameWriter::new(write_half));
                let conn_shared = Arc::clone(&shared);
                let _ = thread::Builder::new()
                    .name("worker-peer".into())
                    .spawn(move || {
                        let _ = run_connection_loop(stream, writer, conn_shared);
                    });
            }
            Err(_) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn run_connection_loop(
    mut stream: TcpStream,
    writer: Arc<FrameWriter>,
    shared: Arc<WorkerShared>,
) -> io::Result<()> {
    loop {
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
            Err(e) => return Err(e),
        };

        let (hdr, msg) = frame;
        match msg {
            WorkerMessage::SpawnBatch(batch) => {
                handle_spawn_batch(&shared, &writer, hdr.correlation_id, batch);
            }
            WorkerMessage::CancelRequest(req) => {
                handle_cancel_request(&shared, &writer, hdr.correlation_id, req);
            }
            WorkerMessage::TerminateRequest(req) => {
                handle_terminate_request(&shared, &writer, hdr.correlation_id, req);
            }
            WorkerMessage::DrainRequest(req) => {
                handle_drain_request(&shared, &writer, hdr.correlation_id, req);
            }
            WorkerMessage::ExitAck { sandbox_id } => {
                handle_exit_ack(&shared, sandbox_id);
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
) {
    // 1. Validate batch-level lease_term and leader_term fencing once.
    let batch_refusal: Option<RefusalReason> = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if batch.lease_term != state.lease_term || state.lease_expired(now) {
            Some(RefusalReason::StaleLeaseTerm)
        } else if batch.leader_term < state.highest_leader_term {
            Some(RefusalReason::StaleLeaderTerm)
        } else {
            let mut dirty = state.prune_expired_tombstones(now_unix_ms());
            if batch.leader_term > state.highest_leader_term {
                state.highest_leader_term = batch.leader_term;
                dirty = true;
            }
            if dirty {
                shared.persist_locked(&state);
            }
            None
        }
    };

    if let Some(reason) = batch_refusal {
        for item in batch.items {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                sandbox_id: item.sandbox_id,
                attempt: item.attempt,
                decision: AdmitDecision::Refused(reason),
            });
            let _ = writer.send(&reply, correlation_id);
        }
        return;
    }

    // 2. Process each item independently and emit `SpawnAdmitReply` immediately
    // without waiting for other items in the batch or for warden startup.
    for item in batch.items {
        process_single_spawn_item(shared, writer, correlation_id, item);
    }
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
    item: SpawnItem,
) {
    let admission = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (item.request_id, item.attempt);
        let now_ms = now_unix_ms();

        if let Some(&deadline) = state.tombstones.get(&key) {
            if deadline == 0 || deadline > now_ms {
                ItemAdmission::Refuse(RefusalReason::Tombstoned)
            } else {
                state.tombstones.remove(&key);
                shared.persist_locked(&state);
                admit_fresh_item(shared, &mut state, writer, correlation_id, item)
            }
        } else if let Some(existing) = state.request_index.get(&key).cloned() {
            let ready_replay = match existing {
                RequestOutcome::Starting | RequestOutcome::Exited => None,
                RequestOutcome::Running {
                    sandbox_id,
                    epoch,
                    control_endpoint,
                } => Some(SpawnReadyEvent {
                    request_id: item.request_id,
                    sandbox_id,
                    attempt: item.attempt,
                    epoch,
                    outcome: ReadyOutcome::Ready { control_endpoint },
                }),
                RequestOutcome::Failed {
                    sandbox_id,
                    epoch,
                    code,
                    message,
                } => Some(SpawnReadyEvent {
                    request_id: item.request_id,
                    sandbox_id,
                    attempt: item.attempt,
                    epoch,
                    outcome: ReadyOutcome::Failed { code, message },
                }),
            };
            ItemAdmission::IdempotentAdmitted(ready_replay)
        } else {
            admit_fresh_item(shared, &mut state, writer, correlation_id, item)
        }
    };

    match admission {
        ItemAdmission::Refuse(reason) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                sandbox_id: item.sandbox_id,
                attempt: item.attempt,
                decision: AdmitDecision::Refused(reason),
            });
            let _ = writer.send(&reply, correlation_id);
        }
        ItemAdmission::IdempotentAdmitted(ready_replay) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                sandbox_id: item.sandbox_id,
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
                sandbox_id: item.sandbox_id,
                attempt: item.attempt,
                decision: AdmitDecision::Admitted,
            });
            let _ = writer.send(&reply, correlation_id);
            spawn_fresh_supervisor(Arc::clone(shared), *launch_spec);
        }
    }
}

fn admit_fresh_item(
    shared: &WorkerShared,
    state: &mut WorkerState,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    item: SpawnItem,
) -> ItemAdmission {
    if state.draining {
        return ItemAdmission::Refuse(RefusalReason::Draining);
    }
    let (spec_blob, image_blob) = match item.source {
        SpawnSource::ColdBoot { spec, image } => (spec, image),
        SpawnSource::Manifest(_) => return ItemAdmission::Refuse(RefusalReason::UnsupportedBuild),
    };
    if state.sandboxes.contains_key(&item.sandbox_id) {
        return ItemAdmission::Refuse(RefusalReason::InvalidSpec);
    }
    if !state.can_fit(item.limits) {
        return ItemAdmission::Refuse(RefusalReason::NoCapacity);
    }

    state.reserve(item.limits);
    let (socket_path, exit_journal_path) =
        shared.sandbox_paths(item.sandbox_id, item.attempt, item.epoch);
    let lease_deadline_ms = state.remaining_fenced_lease_ms(Instant::now());
    let control = Arc::new(SandboxControl::new());

    let record = ActiveSandboxRecord {
        sandbox_id: item.sandbox_id,
        request_id: item.request_id,
        attempt: item.attempt,
        epoch: item.epoch,
        worker_id: state.worker_id,
        limits: item.limits,
        deadline_unix_ms: item.deadline_unix_ms,
        control_socket_path: socket_path.clone(),
        exit_journal_path: exit_journal_path.clone(),
    };

    state.sandboxes.insert(
        item.sandbox_id,
        ActiveSandboxEntry {
            record,
            control: Arc::clone(&control),
        },
    );
    state
        .request_index
        .insert((item.request_id, item.attempt), RequestOutcome::Starting);
    shared.persist_locked(state);

    ItemAdmission::Launch(Box::new(FreshLaunchSpec {
        item,
        spec_blob,
        image_blob,
        worker_id: state.worker_id,
        lease_deadline_ms,
        socket_path,
        exit_journal_path,
        warden_bin: shared.warden_bin.clone(),
        blob_dir: shared.blob_dir.clone(),
        correlation_id,
        reply_writer: Arc::clone(writer),
        control,
    }))
}

fn handle_cancel_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: CancelRequest,
) {
    let status = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (req.request_id, req.attempt);

        if req.lease_term != state.lease_term || req.leader_term < state.highest_leader_term {
            // Do not mutate leader term or record a tombstone for a stale cancel.
            match state.request_index.get(&key) {
                Some(RequestOutcome::Exited | RequestOutcome::Failed { .. }) => {
                    CancelStatus::Exited
                }
                _ => CancelStatus::Running,
            }
        } else {
            let mut dirty = state.prune_expired_tombstones(now_unix_ms());
            if req.leader_term > state.highest_leader_term {
                state.highest_leader_term = req.leader_term;
                dirty = true;
            }
            let status = match state.request_index.get(&key) {
                Some(RequestOutcome::Starting | RequestOutcome::Running { .. }) => {
                    CancelStatus::Running
                }
                Some(RequestOutcome::Exited | RequestOutcome::Failed { .. }) => {
                    CancelStatus::Exited
                }
                None => {
                    let deadline = now_unix_ms().saturating_add(DEFAULT_TOMBSTONE_TTL_MS);
                    state.tombstones.insert(key, deadline);
                    dirty = true;
                    CancelStatus::Cancelled
                }
            };
            if dirty {
                shared.persist_locked(&state);
            }
            status
        }
    };

    let resp = WorkerMessage::CancelResponse(CancelResponse {
        request_id: req.request_id,
        attempt: req.attempt,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
}

fn handle_terminate_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: TerminateRequest,
) {
    enum Lookup {
        Immediate(TerminateStatus),
        Deliver(Arc<SandboxControl>),
    }

    let lookup = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if req.lease_term != state.lease_term || req.leader_term < state.highest_leader_term {
            Lookup::Immediate(TerminateStatus::StaleTerm)
        } else {
            if req.leader_term > state.highest_leader_term {
                state.highest_leader_term = req.leader_term;
                shared.persist_locked(&state);
            }
            if let Some(entry) = state.sandboxes.get(&req.sandbox_id) {
                if entry.record.epoch != req.epoch {
                    Lookup::Immediate(TerminateStatus::StaleTerm)
                } else {
                    Lookup::Deliver(Arc::clone(&entry.control))
                }
            } else if let Some((exited_epoch, _)) = state.exited_sandboxes.get(&req.sandbox_id) {
                if *exited_epoch == req.epoch {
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
        sandbox_id: req.sandbox_id,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
}

fn handle_drain_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: DrainRequest,
) {
    let (resp, should_flush) = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let active_sandboxes = u32::try_from(state.sandboxes.len()).unwrap_or(u32::MAX);
        let pending_exits = u32::try_from(state.exit_outbox.len()).unwrap_or(u32::MAX);
        if req.lease_term != state.lease_term {
            (
                DrainResponse {
                    worker_id: state.worker_id,
                    active_sandboxes,
                    pending_exits,
                    accepted: false,
                },
                false,
            )
        } else {
            state.draining = true;
            state.drain_deadline = Some(Instant::now() + Duration::from_millis(req.deadline_ms));
            (
                DrainResponse {
                    worker_id: state.worker_id,
                    active_sandboxes,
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

fn handle_exit_ack(shared: &WorkerShared, sandbox_id: SandboxId) {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.exit_outbox.remove(&sandbox_id).is_some() {
        shared.persist_locked(&state);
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
                    recs.sort_by_key(|r| r.sandbox_id);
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

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}
