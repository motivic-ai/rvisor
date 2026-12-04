//! Public [`SchedulerServer`] lifecycle, operator APIs, and membership bridge sink.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::panic::Location;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, ShardLogConfig, SharedShardLog};
use rvisor_infra_membership::{RegionStatusEvent, RegionStatusRecord};
use rvisor_protocol::{
    Attempt, CancelRequest, CancelStatus, DrainRequest, DrainResponse, ExitReason, JobId,
    LeaseTerm, PlacementEpoch, PlacementRecord, ShapeClassId, TerminateRequest, TerminateResponse,
    WorkerId, WorkerMessage, format_worker_id,
};

use crate::admission_policy::{WorkerCatalogSnapshot, WorkerJoinAdmissionPolicy};
use crate::batch::{
    DEFAULT_MEMBERSHIP_SHARD_PROBE_LIMIT, DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT,
    discover_membership_shard_count_with_mtls, effective_batch_room_shards,
};
use crate::blackout::{BlackoutJobSpec, BlackoutPlan, BlackoutStats};
use crate::diagnostics::{Diagnostics, write_lines};
use crate::hook_chain::{BurstPlacementContext, HookChainHandle};
use crate::log_handle::{LogHandle, RemoteLogHandle};
use crate::membership_bridge::{
    MembershipBridgeConfig, MembershipBridgeHandle, MembershipBridgeStats, MembershipWorkerBridge,
    MembershipWorkerSink,
};
use crate::mtls::SchedulerMtlsListener;
use crate::plugin::{
    BatchDecisionTrace, BatchPlacementRequest, BatchPlacementResult, PluginError, PluginHost,
    PluginHostConfig, RecordedBatch, ShadowDiffReport, ShadowMetrics,
};
use crate::reservations::{
    ReservationTracker, TelemetryReconcileOutcome, WorkerReservedTotals, WorkerTelemetryBatch,
};
use crate::table::{WorkerLocality, WorkerRow, WorkerTable};
use crate::wire::WorkerOutbound;

use super::accept::{AcceptListener, run_accept_loop};
use super::config::{
    CancelPlacementOutcome, LogMode, RefusalKind, SchedulerConfig,
    validate_create_request_for_placement,
};
use super::exit_pipeline::{claim_scheduler_exits, commit_exit, placement_exit};
use super::loops::{
    run_lease_reaper, run_log_poller, run_membership_shard_discovery, run_placement_loop,
    wait_until_deadline_or_stop,
};
use super::session::{apply_telemetry_internal, arm_departure_sweep};
use super::shared::{SchedulerShared, stop_shared};
use super::state::{
    ActivePlacement, ExclusionKind, JobPhase, PendingCancel, ReplySlot, SchedulerState, TrackedJob,
};
use super::{
    SESSION_BACKLOG_TOTAL_BYTES, SHUTDOWN_JOIN_TIMEOUT, bind_tcp_fast, generate_tunnel_key,
};

/// Running `rvisor-infra-scheduler` v0 server with clean RAII shutdown.
pub struct SchedulerServer {
    pub(super) addr: SocketAddr,
    pub(super) shared: Arc<SchedulerShared>,
    pub(super) diagnostic_thread: Option<JoinHandle<()>>,
    pub(super) accept_thread: Option<JoinHandle<()>>,
    pub(super) poller_thread: Option<JoinHandle<()>>,
    pub(super) placer_thread: Option<JoinHandle<()>>,
    pub(super) lease_reaper_thread: Option<JoinHandle<()>>,
    pub(super) shard_discovery_thread: Option<JoinHandle<()>>,
    pub(super) membership_bridge: Mutex<Option<MembershipBridgeHandle>>,
}

pub(super) struct SchedulerBridgeSink {
    shared: Arc<SchedulerShared>,
}

impl MembershipWorkerSink for SchedulerBridgeSink {
    fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker)) {
        let mut state = self.shared.lock_state();
        let state_ref = &mut *state;
        f(&mut state_ref.worker_table, &mut state_ref.reservations);
    }

    fn on_worker_synced(
        &self,
        record: &rvisor_infra_membership::WorkerRecord,
        locality: WorkerLocality,
        lease_expires_at: Instant,
    ) {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&record.worker_id)
            && worker.lease_term <= record.lease_term
        {
            worker.locality = locality;
            if record.status.is_draining() {
                worker.draining = true;
            }
            if !worker.lease_reap_signaled && lease_expires_at > worker.lease_expires_at {
                worker.lease_expires_at = lease_expires_at;
                let lease_term = worker.lease_term;
                state.extend_session_lease(record.worker_id, lease_term, lease_expires_at);
            }
        }
    }

    fn on_worker_draining(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&worker_id)
            && worker.lease_term <= lease_term
        {
            worker.draining = true;
        }
    }

    fn on_worker_departed(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        let (removed, old_outbound, rpcs) = {
            let mut state = self.shared.lock_state();
            if state
                .workers
                .get(&worker_id)
                .is_some_and(|w| w.lease_term <= lease_term)
            {
                let entry = state.workers.remove(&worker_id).expect("checked above");
                let rpcs = state.drain_rpcs_for_session(worker_id, entry.lease_term);
                let session = (entry.lease_term, entry.lease_expires_at);
                (Some(session), Some(entry.outbound), Some(rpcs))
            } else {
                (None, None, None)
            }
        };
        if let Some(outbound) = old_outbound {
            outbound.shutdown();
        }
        if let Some(rpcs) = rpcs {
            rpcs.notify_all();
        }
        if let Some((session_term, lease_expires_at)) = removed
            && !self.shared.is_shutdown()
        {
            let _ = self.shared.log.unregister_worker(worker_id);
            arm_departure_sweep(&self.shared, worker_id, session_term, lease_expires_at);
        }
    }

    fn on_region_status_changed(&self, event: &RegionStatusEvent) {
        let applied = {
            let mut state = self.shared.lock_state();
            state
                .blackout_coordinator
                .as_mut()
                .is_some_and(|coord| coord.apply_event(event))
        };
        if applied {
            self.shared.placement_cv.notify_all();
        }
    }

    fn notify_change(&self) {
        self.shared.placement_cv.notify_all();
    }
}

impl SchedulerServer {
    /// Start the scheduler server, binding `--listen` and launching the accept,
    /// log-poller, and placement threads.
    pub fn start(config: SchedulerConfig) -> io::Result<Self> {
        config.validate()?;
        let tunnel_key = match config.tunnel_key {
            Some(key) => key,
            None => generate_tunnel_key()?,
        };

        let (log_handle, shard_id, initial_leader_term) = match config.log_mode {
            LogMode::Embedded {
                state_dir,
                shard_id,
                leader_term,
                sync_mode,
            } => {
                let mut log_cfg = ShardLogConfig::persistent(state_dir, shard_id, leader_term);
                log_cfg.sync_mode = sync_mode;
                let shard_log = ShardLog::open_with_config(log_cfg)
                    .map_err(|e| io::Error::other(format!("failed to open shard log: {e}")))?;
                let shared_log = SharedShardLog::new(shard_log);
                let (sid, term, _) = shared_log.ping();
                (LogHandle::embedded_log(shared_log), sid, term)
            }
            LogMode::EmbeddedInMemory {
                shard_id,
                leader_term,
            } => {
                let shard_log = ShardLog::in_memory(shard_id, leader_term);
                let shared_log = SharedShardLog::new(shard_log);
                let (sid, term, _) = shared_log.ping();
                (LogHandle::embedded_log(shared_log), sid, term)
            }
            LogMode::EmbeddedShared(shared_log) => {
                let (sid, term, _) = shared_log.ping();
                (LogHandle::embedded_log(shared_log), sid, term)
            }
            LogMode::Remote { addr } => {
                let (remote, (sid, term, _)) = if let Some(log_mtls) = config.log_mtls {
                    RemoteLogHandle::connect_with_mtls(&addr, log_mtls)?
                } else {
                    RemoteLogHandle::connect(&addr)?
                };
                (LogHandle::remote(remote), sid, term)
            }
        };

        let plugin_host = PluginHost::with_builtin_spread(PluginHostConfig::default())
            .map_err(|e| io::Error::other(format!("failed to initialize Wasm plugin host: {e}")))?;

        let listener = bind_tcp_fast(&config.listen)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let accept_listener = if let Some(mtls_cfg) = config.mtls {
            let mtls_listener =
                SchedulerMtlsListener::from_listener(listener, mtls_cfg).map_err(|e| {
                    io::Error::other(format!("failed to initialize scheduler mTLS listener: {e}"))
                })?;
            AcceptListener::Mtls(Arc::new(mtls_listener))
        } else {
            AcceptListener::Plain(listener)
        };

        let membership_addrs = config.membership_addrs;
        let membership_mtls = config.membership_mtls;
        let probe_limit = DEFAULT_MEMBERSHIP_SHARD_PROBE_LIMIT.max(shard_id.saturating_add(1));
        let mut preferred_leader = 0usize;
        let initial_membership_shards = if membership_addrs.is_empty() {
            0
        } else {
            discover_membership_shard_count_with_mtls(
                &membership_addrs,
                &mut preferred_leader,
                DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT,
                probe_limit,
                membership_mtls.as_ref(),
            )
            .unwrap_or(0)
        };

        let (diagnostics, lines) = Diagnostics::channel();
        let log_handle = log_handle.with_diagnostics(diagnostics.clone());
        let mut initial_state = SchedulerState {
            batch_room_shards: config.batch_room_shards.max(1),
            exclusion_initial_backoff_ms: config.exclusion_initial_backoff_ms,
            exclusion_max_backoff_ms: config.exclusion_max_backoff_ms,
            all_excluded_timeout_ms: config.all_excluded_timeout_ms,
            local_region: config.region.clone(),
            blackout_coordinator: config.blackout_coordinator,
            ..SchedulerState::new(shard_id, initial_leader_term, diagnostics.clone())
        };

        // Reload worker identities and currently `Placed`/`Running` jobs from the log so a
        // restarted scheduler tracks active placements and sweeps departed workers (`Issue #520`).
        let mut max_worker_id: WorkerId = 0;
        let mut reloaded_workers: HashSet<WorkerId> = HashSet::new();
        let startup_lease_deadline =
            Instant::now().checked_add(Duration::from_millis(config.lease_duration_ms));

        if let Ok(existing_workers) = log_handle.list_workers() {
            for w in existing_workers {
                max_worker_id = max_worker_id.max(w.worker_id);
                if !w.identity.is_empty() {
                    initial_state
                        .identity_to_worker_id
                        .insert(w.identity, w.worker_id);
                }
            }
        }
        if let Ok(placed_jobs) = log_handle.list_placed_jobs() {
            for snap in placed_jobs {
                if validate_create_request_for_placement(&snap.request).is_err() {
                    continue;
                }
                let p = snap.placement;
                max_worker_id = max_worker_id.max(p.worker_id);
                reloaded_workers.insert(p.worker_id);
                if let Some(dl) = startup_lease_deadline {
                    initial_state.extend_session_lease(p.worker_id, LeaseTerm(0), dl);
                }
                initial_state.jobs.insert(
                    snap.job_id,
                    TrackedJob {
                        create_log_index: 0,
                        request: snap.request,
                        next_attempt: p.attempt.0.saturating_add(1),
                        next_epoch: PlacementEpoch(p.epoch.0.saturating_add(1)),
                        excluded_workers: HashMap::new(),
                        all_excluded_since: None,
                        last_committed_placement: Some((p.worker_id, p.attempt, p.epoch)),
                        phase: JobPhase::Placed,
                        queued: false,
                        exiting: false,
                        retry_after: None,
                        consecutive_failures: 0,
                        active_placement: Some(ActivePlacement {
                            worker_id: p.worker_id,
                            lease_term: LeaseTerm(0),
                            leader_term: initial_leader_term,
                            attempt: p.attempt,
                            epoch: p.epoch,
                            reserved: false,
                            reservation_seq: None,
                            committing: false,
                            admitted: true,
                            ready: snap.ready,
                            control_endpoint: (!snap.control_endpoint.is_empty())
                                .then_some(snap.control_endpoint),
                        }),
                        batch_promote_at: None,
                    },
                );
            }
        }

        let dropped = Arc::clone(&diagnostics.dropped);
        let shared = Arc::new(SchedulerShared {
            diagnostics,
            #[cfg(test)]
            stall_started: None,
            #[cfg(test)]
            before_session_decode: None,
            #[cfg(test)]
            cancel_wait_deadline: None,
            #[cfg(test)]
            pipeline_event: None,
            #[cfg(test)]
            fail_finisher_start: false,
            serial_exits: AtomicBool::new(false),
            lease_duration_ms: config.lease_duration_ms,
            fence_margin_ms: config.fence_margin_ms,
            telemetry_interval_ms: config.telemetry_interval_ms,
            max_connections: config.max_connections,
            session_backlog_bytes: SESSION_BACKLOG_TOTAL_BYTES / config.max_connections,
            tunnel_key,
            log: log_handle,
            plugin_host,
            placement_hook_chain: config.placement_hook_chain,
            hook_chain_evals: AtomicU64::new(0),
            admission_policy: config.admission_policy,
            worker_catalog: config.worker_catalog,
            state: Mutex::new(initial_state),
            placement_cv: Condvar::new(),
            commit_cv: Condvar::new(),
            lease_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            next_worker_id: AtomicU64::new(max_worker_id.saturating_add(1).max(1)),
            next_lease_term: AtomicU64::new(1),
            next_corr_id: AtomicU64::new(1),
            next_sock_id: AtomicU64::new(1),
            unsupported_kind_refusals: AtomicU64::new(0),
            membership_shard_count: AtomicU16::new(initial_membership_shards),
            open_sockets: Mutex::new(HashMap::new()),
            active_connections: Arc::new((Mutex::new(0usize), Condvar::new())),
        });

        if let Some(deadline) = startup_lease_deadline {
            for wid in reloaded_workers {
                arm_departure_sweep(&shared, wid, LeaseTerm(0), deadline);
            }
        }

        let poller_shared = Arc::clone(&shared);
        let poller_thread = thread::Builder::new()
            .name("rvisor-sched-poller".into())
            .spawn(move || run_log_poller(poller_shared))?;

        let placer_shared = Arc::clone(&shared);
        let placer_thread = match thread::Builder::new()
            .name("rvisor-sched-placer".into())
            .spawn(move || run_placement_loop(placer_shared))
        {
            Ok(h) => h,
            Err(err) => {
                stop_shared(&shared);
                let _ = poller_thread.join();
                return Err(err);
            }
        };

        let accept_shared = Arc::clone(&shared);
        let accept_thread = match thread::Builder::new()
            .name("rvisor-sched-accept".into())
            .spawn(move || run_accept_loop(accept_listener, accept_shared))
        {
            Ok(h) => h,
            Err(err) => {
                stop_shared(&shared);
                let _ = poller_thread.join();
                let _ = placer_thread.join();
                return Err(err);
            }
        };

        let lease_reaper_shared = Arc::clone(&shared);
        let lease_reaper_thread = match thread::Builder::new()
            .name("rvisor-sched-lease-reaper".into())
            .spawn(move || run_lease_reaper(lease_reaper_shared))
        {
            Ok(h) => h,
            Err(err) => {
                stop_shared(&shared);
                let _ = accept_thread.join();
                let _ = poller_thread.join();
                let _ = placer_thread.join();
                return Err(err);
            }
        };

        let shard_discovery_thread = if membership_addrs.is_empty() {
            None
        } else {
            let discovery_shared = Arc::clone(&shared);
            match thread::Builder::new()
                .name("rvisor-sched-shard-discovery".into())
                .spawn(move || {
                    run_membership_shard_discovery(
                        discovery_shared,
                        membership_addrs,
                        membership_mtls,
                        preferred_leader,
                        probe_limit,
                    )
                }) {
                Ok(h) => Some(h),
                Err(err) => {
                    stop_shared(&shared);
                    let _ = accept_thread.join();
                    let _ = lease_reaper_thread.join();
                    let _ = poller_thread.join();
                    let _ = placer_thread.join();
                    return Err(err);
                }
            }
        };

        let mut server = Self {
            diagnostic_thread: None,
            addr: local_addr,
            shared,
            accept_thread: Some(accept_thread),
            poller_thread: Some(poller_thread),
            placer_thread: Some(placer_thread),
            lease_reaper_thread: Some(lease_reaper_thread),
            shard_discovery_thread,
            membership_bridge: Mutex::new(None),
        };
        server.diagnostic_thread = Some(
            thread::Builder::new()
                .name("rvisor-sched-diagnostics".into())
                .spawn(move || write_lines(lines, &dropped, |line| io::stderr().write_fmt(line)))?,
        );
        Ok(server)
    }

    /// Return the bound TCP listener address (resolved when bound to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Select serial exit handling for benchmark sessions started after this call.
    #[doc(hidden)]
    pub fn set_serial_exits(&self, serial: bool) {
        self.shared.serial_exits.store(serial, Ordering::Release);
    }

    /// Access the colocated [`SharedShardLog`] when running in embedded log mode.
    pub fn shared_log(&self) -> Option<&SharedShardLog> {
        self.shared.log.embedded()
    }

    /// Return the current number of active connected workers in the worker table.
    pub fn worker_count(&self) -> usize {
        self.shared.lock_state().workers.len()
    }

    /// Return summaries of all currently connected workers sorted by [`WorkerId`].
    pub fn workers(&self) -> Vec<WorkerSummary> {
        let state = self.shared.lock_state();
        let mut list: Vec<WorkerSummary> = state
            .workers
            .values()
            .map(|w| w.to_summary(&state.worker_table, &state.reservations))
            .collect();
        list.sort_unstable_by_key(|w| w.worker_id);
        list
    }

    /// Snapshot all 64-byte columnar [`WorkerRow`] entries sorted by `worker_id`.
    pub fn worker_table_rows(&self) -> Vec<WorkerRow> {
        self.shared.lock_state().worker_table.rows_sorted()
    }

    /// Return the current number of workers in the columnar [`WorkerTable`].
    pub fn worker_table_len(&self) -> usize {
        self.shared.lock_state().worker_table.len()
    }

    /// Look up one 64-byte [`WorkerRow`] in the columnar [`WorkerTable`].
    pub fn worker_table_row(&self, worker_id: WorkerId) -> Option<WorkerRow> {
        self.shared.lock_state().worker_table.row_by_id(worker_id)
    }

    /// Return the interned [`rvisor_protocol::GpuSlotClass`] inventory advertised by `worker_id`.
    pub fn worker_gpu_classes(&self, worker_id: WorkerId) -> Vec<rvisor_protocol::GpuSlotClass> {
        self.shared
            .lock_state()
            .worker_table
            .worker_gpu_classes(worker_id)
    }

    /// Return all worker IDs in the columnar [`WorkerTable`] matching `req`.
    pub fn filter_workers_by_gpu_requirement(
        &self,
        req: &crate::gpu_class::GpuClassRequirement,
    ) -> Vec<WorkerId> {
        self.shared
            .lock_state()
            .worker_table
            .filter_workers_by_gpu_requirement(req)
    }

    /// Evaluate a batch of placement requests against this scheduler's live columnar
    /// [`WorkerTable`], active [`ReservationTracker`], and live WebAssembly [`PluginHost`].
    pub fn place_batch(&self, requests: &[BatchPlacementRequest]) -> BatchPlacementResult {
        let mut state = self.shared.lock_state();
        let now = Instant::now();
        state.worker_table.refresh_host_eligibility(now);
        state.worker_table.sync_soa_bytes();
        let seed = state.placement_seed;
        self.shared.plugin_host.place_batch(
            &state.worker_table,
            &state.reservations,
            requests,
            seed,
            now,
        )
    }

    /// Batch jobs waiting for room, with their wall-clock start deadlines from the create record.
    pub fn deferred_batch_jobs(&self) -> Vec<(JobId, u64)> {
        let state = self.shared.lock_state();
        state
            .batch_backlog
            .iter()
            .filter_map(|(at, job_id)| {
                let job = state.jobs.get(&job_id)?;
                (job.phase == JobPhase::Pending && job.batch_promote_at == Some(at))
                    .then_some((job_id, job.request.batch_start_deadline_unix_ms))
            })
            .collect()
    }

    /// Record an unreflected pending placement reservation against `worker_id`,
    /// returning the assigned monotonic shard sequence number.
    pub fn record_reservation(
        &self,
        worker_id: WorkerId,
        job_id: JobId,
        cpu_millis: u32,
        memory_mib: u32,
    ) -> u64 {
        self.shared
            .lock_state()
            .reservations
            .record(worker_id, job_id, cpu_millis, memory_mib)
    }

    /// Return the aggregated unreflected reservations currently held for `worker_id`.
    pub fn reservation_totals(&self, worker_id: WorkerId) -> WorkerReservedTotals {
        self.shared.lock_state().reservations.totals_for(worker_id)
    }

    /// Return the total count of unreflected reservations across all workers.
    pub fn total_reservations(&self) -> usize {
        self.shared.lock_state().reservations.total_count()
    }

    /// Return the cumulative count of ingested jobs refused because their
    /// [`JobKind`] is unsupported by this scheduler (e.g. `JobKind::ImageBuild`).
    pub fn unsupported_kind_refusals(&self) -> u64 {
        self.shared
            .unsupported_kind_refusals
            .load(Ordering::Acquire)
    }

    /// Return the permanent refusal reason for `job_id`, if this scheduler
    /// explicitly refused it without placing or enqueueing it (retained up to
    /// [`MAX_REFUSED_JOBS_HISTORY`] entries in FIFO order).
    pub fn refused_job_reason(&self, job_id: JobId) -> Option<RefusalKind> {
        let state = self.shared.lock_state();
        state.refused_jobs.get(&job_id).map(|&(_, reason)| reason)
    }

    /// Attach a live [`MembershipWorkerBridge`] keeping this scheduler's columnar
    /// [`WorkerTable`] and [`ReservationTracker`] synchronized with C0 membership.
    ///
    /// Replaces and cleanly shuts down any previously attached bridge. The attached
    /// bridge is shut down and joined automatically when [`Self::shutdown`] or `Drop` runs.
    pub fn attach_membership_bridge(&self, config: MembershipBridgeConfig) -> io::Result<()> {
        let sink = SchedulerBridgeSink {
            shared: Arc::clone(&self.shared),
        };
        let handle = MembershipWorkerBridge::spawn(config, sink)?;
        let prev = self
            .membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(handle);
        if let Some(old) = prev {
            old.shutdown();
        }
        Ok(())
    }

    /// Snapshot statistics for the currently attached membership bridge, if any.
    pub fn membership_bridge_stats(&self) -> Option<MembershipBridgeStats> {
        self.membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(MembershipBridgeHandle::stats)
    }

    /// Return the effective shard divisor currently applied to batch fleet headroom
    /// (`max(batch_room_shards, membership_shards, telemetry_shards, 1)`).
    pub fn effective_batch_room_shards(&self) -> u16 {
        let mut state = self.shared.lock_state();
        state.worker_table.refresh_host_eligibility(Instant::now());
        let membership = self.shared.membership_shard_count.load(Ordering::Acquire);
        let telemetry = state
            .reservations
            .telemetry_shard_count(&state.worker_table);
        effective_batch_room_shards(state.batch_room_shards, membership, telemetry)
    }

    /// Update a connected worker's shape class and `(region, az, vpc)` locality metadata.
    pub fn set_worker_metadata(
        &self,
        worker_id: WorkerId,
        shape_class: ShapeClassId,
        locality: WorkerLocality,
    ) -> bool {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&worker_id) {
            worker.shape_class = shape_class;
            worker.locality = locality;
        }
        let updated = state
            .worker_table
            .set_metadata(worker_id, shape_class, locality);
        if updated {
            self.shared.placement_cv.notify_all();
        }
        updated
    }

    /// Apply a worker telemetry batch, updating the columnar worker table, reconciling
    /// ONLY reservations with `shard_seq <= last_applied_sequence`, clearing transient
    /// `NoCapacity` exclusions when capacity frees up (`Issue #521`), and reconciling
    /// stale prior-term placements when a rejoined worker reports zero active jobs (`Issue #520`).
    pub fn apply_telemetry(&self, batch: WorkerTelemetryBatch) -> TelemetryReconcileOutcome {
        apply_telemetry_internal(&self.shared, batch, 0, None)
    }

    /// Reconcile a live worker's reported active `(job_id, epoch)` set against this
    /// scheduler's tracked prior-term placements (`active.lease_term < lease_term`).
    ///
    /// - Placements present in `active_jobs` are updated to `lease_term` and remain tracked
    ///   (so `terminate_job` and later departure sweeps work).
    /// - Prior-term placements absent from `active_jobs` (e.g. worker rejoined after losing
    ///   its journal) are ended cleanly via the exit-retry queue (`Issue #520` + `#523`).
    ///
    /// Returns the number of stranded prior-term placements scheduled for exit.
    pub fn reconcile_worker_jobs(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        active_jobs: &[(JobId, PlacementEpoch)],
    ) -> usize {
        let active_set: HashSet<(JobId, PlacementEpoch)> = active_jobs.iter().copied().collect();
        let stale_exits = {
            let mut state = self
                .shared
                .after_worker_exits(worker_id, |term| term < lease_term);
            if state.shutdown
                || !state
                    .workers
                    .get(&worker_id)
                    .is_some_and(|w| w.lease_term == lease_term)
            {
                return 0;
            }
            let mut exits = Vec::new();
            for (&job_id, job) in state.jobs.iter_mut() {
                if job.exiting {
                    continue;
                }
                let Some(a) = job.active_placement.as_mut() else {
                    continue;
                };
                if a.worker_id != worker_id || a.lease_term >= lease_term || a.committing {
                    continue;
                }
                if active_set.contains(&(job_id, a.epoch)) {
                    a.lease_term = lease_term;
                } else {
                    let reason = if a.ready {
                        ExitReason::Killed
                    } else {
                        ExitReason::Failed
                    };
                    let rec = placement_exit(job_id, a, reason);
                    let msg = (reason == ExitReason::Failed).then(|| {
                        format!(
                            "worker {} rejoined under lease {} without job {}",
                            format_worker_id(worker_id),
                            lease_term.0,
                            job_id
                        )
                    });
                    job.exiting = true;
                    exits.push((rec, msg));
                }
            }
            claim_scheduler_exits(&self.shared, &mut state, exits)
        };

        let count = stale_exits.len();
        for (flight, rec, msg) in stale_exits {
            commit_exit(flight, rec, msg, false);
        }
        count
    }

    /// Atomically swap the active placement plugin to raw `.wasm` bytes (zero downtime).
    pub fn swap_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_plugin_bytes(name, wasm_bytes)
    }

    /// Atomically swap the active placement plugin to the built-in compiled `pack.wasm` policy.
    pub fn swap_builtin_pack(&self) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_builtin_pack()
    }

    /// Atomically swap the active placement plugin to the built-in compiled `spread.wasm` policy.
    pub fn swap_builtin_spread(&self) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_builtin_spread()
    }

    /// Return the active plugin's `(name, version)`.
    pub fn active_plugin_info(&self) -> Option<(String, u64)> {
        self.shared.plugin_host.active_plugin_info()
    }

    /// Install a candidate shadow plugin running in parallel without affecting live placements.
    pub fn set_shadow_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<(), PluginError> {
        self.shared
            .plugin_host
            .set_shadow_plugin_bytes(name, wasm_bytes)
    }

    /// Detach any active shadow plugin.
    pub fn clear_shadow_plugin(&self) {
        self.shared.plugin_host.clear_shadow_plugin();
    }

    /// Wait for all queued shadow evaluations to finish.
    pub fn flush_shadow(&self) {
        self.shared.plugin_host.flush_shadow();
    }

    /// Read cumulative shadow-mode agreement and fallback metrics.
    pub fn shadow_metrics(&self) -> ShadowMetrics {
        self.shared.plugin_host.shadow_metrics()
    }

    /// Drain completed shadow diff reports.
    pub fn take_shadow_reports(&self) -> Vec<ShadowDiffReport> {
        self.shared.plugin_host.take_shadow_reports()
    }

    /// Enable or disable deterministic batch recording for offline replay.
    pub fn set_recording_enabled(&self, enabled: bool) {
        self.shared.plugin_host.set_recording_enabled(enabled);
    }

    /// Snapshot retained [`RecordedBatch`]es.
    pub fn recorded_batches(&self) -> Vec<RecordedBatch> {
        self.shared.plugin_host.recorded_batches()
    }

    /// Return retained recent [`BatchDecisionTrace`]s.
    pub fn recent_traces(&self) -> Vec<BatchDecisionTrace> {
        self.shared.plugin_host.recent_traces()
    }

    /// Set the deterministic tie-breaking `seed` used for placement batches (`0` = lowest worker ID).
    pub fn set_placement_seed(&self, seed: u64) {
        self.shared.lock_state().placement_seed = seed;
    }

    /// Access the underlying [`PluginHost`].
    pub fn plugin_host(&self) -> &PluginHost {
        &self.shared.plugin_host
    }

    /// Access the active placement [`HookChainHandle`], if configured.
    pub fn placement_hook_chain(
        &self,
    ) -> Option<&HookChainHandle<BurstPlacementContext, Option<WorkerId>>> {
        self.shared.placement_hook_chain.as_ref()
    }

    /// Total number of live placement evaluations executed via [`Self::placement_hook_chain`].
    pub fn hook_chain_evaluations(&self) -> u64 {
        self.shared.hook_chain_evals.load(Ordering::Acquire)
    }

    /// Access the configured [`WorkerJoinAdmissionPolicy`], if any.
    pub fn admission_policy(&self) -> Option<&Arc<WorkerJoinAdmissionPolicy>> {
        self.shared.admission_policy.as_ref()
    }

    /// Access the configured [`WorkerCatalogSnapshot`], if any.
    pub fn worker_catalog(&self) -> Option<&Arc<WorkerCatalogSnapshot>> {
        self.shared.worker_catalog.as_ref()
    }

    /// Apply a replicated [`RegionStatusEvent`] directly into the scheduler's
    /// [`crate::blackout::RegionBlackoutCoordinator`] (if configured) and wake placement.
    pub fn apply_region_status_event(&self, event: &RegionStatusEvent) -> bool {
        let applied = {
            let mut state = self.shared.lock_state();
            state
                .blackout_coordinator
                .as_mut()
                .is_some_and(|coord| coord.apply_event(event))
        };
        if applied {
            self.shared.placement_cv.notify_all();
        }
        applied
    }

    /// Apply a replicated [`RegionStatusRecord`] snapshot into the scheduler's
    /// [`crate::blackout::RegionBlackoutCoordinator`] (if configured) and wake placement.
    pub fn apply_region_status_record(&self, record: &RegionStatusRecord) -> bool {
        let applied = {
            let mut state = self.shared.lock_state();
            state
                .blackout_coordinator
                .as_mut()
                .is_some_and(|coord| coord.apply_record(record))
        };
        if applied {
            self.shared.placement_cv.notify_all();
        }
        applied
    }

    /// Returns `true` if `region_id` is currently admitting new placements (or if no
    /// [`crate::blackout::RegionBlackoutCoordinator`] is configured).
    pub fn is_region_admitting(&self, region_id: u16) -> bool {
        let state = self.shared.lock_state();
        state
            .blackout_coordinator
            .as_ref()
            .is_none_or(|coord| coord.is_admitting_new_placements(region_id))
    }

    /// Produce a deterministic [`BlackoutPlan`] for `jobs` in `region_id` using the
    /// scheduler's [`crate::blackout::RegionBlackoutCoordinator`], if configured.
    pub fn plan_region_blackout(
        &self,
        region_id: u16,
        jobs: &[BlackoutJobSpec],
    ) -> Option<BlackoutPlan> {
        let mut state = self.shared.lock_state();
        state
            .blackout_coordinator
            .as_mut()
            .map(|coord| coord.plan_blackout(region_id, jobs))
    }

    /// Return cumulative [`BlackoutStats`] tracked by the scheduler's blackout coordinator.
    pub fn blackout_stats(&self) -> Option<BlackoutStats> {
        let state = self.shared.lock_state();
        state
            .blackout_coordinator
            .as_ref()
            .map(|coord| coord.stats())
    }

    /// Look up the current live [`PlacementRecord`] for `job_id` in the backing log.
    pub fn placement(&self, job_id: JobId) -> Result<Option<PlacementRecord>, String> {
        self.shared.log.placement(job_id)
    }

    /// Safely attempt to cancel a job's active placement before re-placement.
    ///
    /// Waits for any in-flight `append_placement` commit to settle first, sends
    /// [`WorkerMessage::CancelRequest`] to the currently assigned worker, and
    /// NEVER re-places a non-refused job unless:
    /// - The worker confirms [`CancelStatus::Cancelled`], OR
    /// - The worker's monotonic lease has expired (`Instant::now() >= lease_expires_at`).
    pub fn cancel_placement(
        &self,
        job_id: JobId,
        timeout: Duration,
    ) -> Result<CancelPlacementOutcome, String> {
        let call_deadline = Instant::now() + timeout;

        enum CancelPlan {
            LeaseAlreadyExpired {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
            },
            DisconnectedLeaseLive {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
                lease_expires_at: Instant,
            },
            SendCancel {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
                lease_expires_at: Instant,
                corr: u64,
                outbound: Arc<WorkerOutbound>,
                req: CancelRequest,
                slot: Arc<ReplySlot<CancelStatus>>,
            },
        }

        let plan = {
            let mut state = self.shared.lock_state();
            // Gate behind any in-flight `append_placement` so we never race between
            // `prepare_dispatches` and `execute_dispatches`.
            loop {
                state = self.shared.after_exit(state, job_id);
                if state.shutdown {
                    return Ok(CancelPlacementOutcome::TimedOutLeaseLive);
                }
                let is_committing = state
                    .jobs
                    .get(&job_id)
                    .and_then(|j| j.active_placement.as_ref())
                    .is_some_and(|a| a.committing);
                if !is_committing {
                    break;
                }
                let now = Instant::now();
                if now >= call_deadline {
                    return Ok(CancelPlacementOutcome::TimedOutLeaseLive);
                }
                let (next, _) = self
                    .shared
                    .commit_cv
                    .wait_timeout(state, call_deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
                state.taken = (Instant::now(), Location::caller());
            }

            let now = Instant::now();
            let leader_term = state.leader_term;
            let Some(job) = state.jobs.get(&job_id) else {
                return Ok(CancelPlacementOutcome::NotPlaced);
            };
            let Some(active) = job.active_placement.clone() else {
                return Ok(CancelPlacementOutcome::NotPlaced);
            };
            let request_id = job.request.request_id;
            let deadline_unix_ms = job.request.deadline_unix_ms;

            let lease_expires_at = state
                .session_lease_expires_at(active.worker_id, active.lease_term)
                .unwrap_or(now);
            if now >= lease_expires_at {
                CancelPlan::LeaseAlreadyExpired {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                }
            } else if let Some(worker) = state
                .workers
                .get(&active.worker_id)
                .filter(|w| w.lease_term == active.lease_term)
            {
                let outbound = Arc::clone(&worker.outbound);
                let corr = self.shared.next_correlation_id();
                let slot = ReplySlot::new();
                state.pending_cancels.insert(
                    (active.worker_id, active.lease_term, corr),
                    PendingCancel {
                        request_id,
                        attempt: active.attempt,
                        slot: Arc::clone(&slot),
                    },
                );
                CancelPlan::SendCancel {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                    lease_expires_at,
                    corr,
                    outbound,
                    req: CancelRequest {
                        leader_term,
                        lease_term: active.lease_term,
                        request_id,
                        attempt: active.attempt,
                        deadline_unix_ms,
                    },
                    slot,
                }
            } else {
                CancelPlan::DisconnectedLeaseLive {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                    lease_expires_at,
                }
            }
        };

        match plan {
            CancelPlan::LeaseAlreadyExpired {
                worker_id,
                lease_term,
                attempt,
                epoch,
            } => Ok(self.requeue_after_cancel_or_expiry(
                job_id,
                worker_id,
                lease_term,
                attempt,
                epoch,
                CancelPlacementOutcome::LeaseExpiredAndRequeued,
            )),
            CancelPlan::DisconnectedLeaseLive {
                worker_id,
                lease_term,
                attempt,
                epoch,
                lease_expires_at,
            } => {
                // Worker is gone, but its monotonic lease is still live. Wait up to
                // `min(call_deadline, lease_expires_at)` before deciding.
                wait_until_deadline_or_stop(call_deadline.min(lease_expires_at), &self.shared.stop);
                if Instant::now() >= lease_expires_at {
                    Ok(self.requeue_after_cancel_or_expiry(
                        job_id,
                        worker_id,
                        lease_term,
                        attempt,
                        epoch,
                        CancelPlacementOutcome::LeaseExpiredAndRequeued,
                    ))
                } else {
                    Ok(CancelPlacementOutcome::TimedOutLeaseLive)
                }
            }
            CancelPlan::SendCancel {
                worker_id,
                lease_term,
                attempt,
                epoch,
                lease_expires_at,
                corr,
                outbound,
                req,
                slot,
            } => {
                let send_ok = outbound
                    .enqueue(&WorkerMessage::CancelRequest(req), corr)
                    .is_ok();

                #[cfg(test)]
                let lease_expires_at =
                    if send_ok && let Some(hook) = &self.shared.cancel_wait_deadline {
                        hook(lease_expires_at)
                    } else {
                        lease_expires_at
                    };
                let wait_deadline = call_deadline.min(lease_expires_at);
                let status = if send_ok {
                    slot.wait_until(wait_deadline, &self.shared.stop)
                } else {
                    None
                };

                {
                    let mut state = self.shared.lock_state();
                    state.pending_cancels.remove(&(worker_id, lease_term, corr));
                }

                // If send failed or worker disconnected before `wait_deadline`, honor
                // `min(call_deadline, lease_expires_at)` so a lease expiring within the
                // caller's timeout still fences cleanly.
                if status.is_none() && !self.shared.is_shutdown() {
                    wait_until_deadline_or_stop(wait_deadline, &self.shared.stop);
                }

                match status {
                    Some(CancelStatus::Cancelled) => Ok(self.requeue_after_cancel_or_expiry(
                        job_id,
                        worker_id,
                        lease_term,
                        attempt,
                        epoch,
                        CancelPlacementOutcome::CancelledAndRequeued,
                    )),
                    Some(CancelStatus::Running) => Ok(CancelPlacementOutcome::AlreadyRunning),
                    Some(CancelStatus::Exited) => Ok(CancelPlacementOutcome::AlreadyExited),
                    None => {
                        if Instant::now() >= lease_expires_at {
                            Ok(self.requeue_after_cancel_or_expiry(
                                job_id,
                                worker_id,
                                lease_term,
                                attempt,
                                epoch,
                                CancelPlacementOutcome::LeaseExpiredAndRequeued,
                            ))
                        } else {
                            Ok(CancelPlacementOutcome::TimedOutLeaseLive)
                        }
                    }
                }
            }
        }
    }

    pub(super) fn requeue_after_cancel_or_expiry(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        attempt: Attempt,
        epoch: PlacementEpoch,
        outcome: CancelPlacementOutcome,
    ) -> CancelPlacementOutcome {
        let (requeued, summary) = {
            let mut state = self.shared.after_exit(self.shared.lock_state(), job_id);
            if state.shutdown {
                return CancelPlacementOutcome::TimedOutLeaseLive;
            }
            if outcome == CancelPlacementOutcome::LeaseExpiredAndRequeued
                && state
                    .session_lease_expires_at(worker_id, lease_term)
                    .is_some_and(|at| Instant::now() < at)
            {
                return CancelPlacementOutcome::TimedOutLeaseLive;
            }
            let release_res = {
                let Some(job) = state.jobs.get_mut(&job_id) else {
                    return CancelPlacementOutcome::NotPlaced;
                };
                let matches = job.active_placement.as_ref().is_some_and(|a| {
                    a.worker_id == worker_id
                        && a.lease_term == lease_term
                        && a.attempt == attempt
                        && a.epoch == epoch
                        && !a.committing
                });
                if !matches {
                    return CancelPlacementOutcome::NotPlaced;
                }
                let active = job.active_placement.take().expect("checked above");
                job.phase = JobPhase::Pending;
                job.retry_after = None;
                active.reserved.then_some(active.reservation_seq)
            };

            state.exclude_worker_for_job(
                job_id,
                worker_id,
                ExclusionKind::Transient,
                Instant::now(),
            );
            let summary = release_res
                .and_then(|res_seq| state.release_active_reservation(worker_id, res_seq, job_id));
            state.enqueue_pending_front(job_id);
            self.shared.placement_cv.notify_all();
            (true, summary)
        };

        if let Some(s) = summary {
            let _ = self.shared.log.register_worker(s);
        }
        if requeued {
            outcome
        } else {
            CancelPlacementOutcome::NotPlaced
        }
    }

    /// Cordon a worker locally, send [`WorkerMessage::DrainRequest`], and wait for
    /// [`DrainResponse`] up to `timeout`.
    pub fn drain_worker(
        &self,
        worker_id: WorkerId,
        deadline_ms: u64,
        timeout: Duration,
    ) -> Result<Option<DrainResponse>, String> {
        let corr = self.shared.next_correlation_id();
        let (outbound, lease_term, summary, slot) = {
            let mut state = self.shared.lock_state();
            let (outbound, lease_term) = {
                let Some(worker) = state.workers.get_mut(&worker_id) else {
                    return Ok(None);
                };
                worker.draining = true;
                (Arc::clone(&worker.outbound), worker.lease_term)
            };
            state.worker_table.set_draining(worker_id, true);
            let summary = state
                .worker_summary(worker_id)
                .expect("worker exists above");
            let slot = ReplySlot::new();
            state
                .pending_drains
                .insert((worker_id, lease_term, corr), Arc::clone(&slot));
            (outbound, lease_term, summary, slot)
        };

        let _ = self.shared.log.register_worker(summary);
        let send_res = outbound.enqueue(
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term,
                deadline_ms,
            }),
            corr,
        );
        let resp = if send_res.is_ok() {
            slot.wait_until(Instant::now() + timeout, &self.shared.stop)
        } else {
            None
        };
        {
            let mut state = self.shared.lock_state();
            state.pending_drains.remove(&(worker_id, lease_term, corr));
        }
        Ok(resp)
    }

    /// Forward a [`TerminateRequest`] for `job_id` to its currently hosting worker.
    ///
    /// Supports workers that rejoined with a newer `LeaseTerm` (re-attached live wardens)
    /// by addressing the worker with its current `LeaseTerm`.
    pub fn terminate_job(
        &self,
        job_id: JobId,
        grace_ms: u32,
        timeout: Duration,
    ) -> Result<Option<TerminateResponse>, String> {
        let corr = self.shared.next_correlation_id();
        let (worker_id, worker_lease_term, outbound, req, slot) = {
            let mut state = self.shared.after_exit(self.shared.lock_state(), job_id);
            if state.shutdown {
                return Ok(None);
            }
            let leader_term = state.leader_term;
            let Some(active) = state
                .jobs
                .get(&job_id)
                .and_then(|j| j.active_placement.clone())
            else {
                return Ok(None);
            };
            let Some(worker) = state
                .workers
                .get(&active.worker_id)
                .filter(|w| w.lease_term >= active.lease_term)
            else {
                return Ok(None);
            };
            let outbound = Arc::clone(&worker.outbound);
            let current_lease_term = worker.lease_term;
            let slot = ReplySlot::new();
            state.pending_terminates.insert(
                (active.worker_id, current_lease_term, corr),
                Arc::clone(&slot),
            );
            (
                active.worker_id,
                current_lease_term,
                outbound,
                TerminateRequest {
                    leader_term,
                    lease_term: current_lease_term,
                    job_id,
                    epoch: active.epoch,
                    grace_ms,
                },
                slot,
            )
        };

        let send_res = outbound.enqueue(&WorkerMessage::TerminateRequest(req), corr);
        let resp = if send_res.is_ok() {
            slot.wait_until(Instant::now() + timeout, &self.shared.stop)
        } else {
            None
        };
        {
            let mut state = self.shared.lock_state();
            state
                .pending_terminates
                .remove(&(worker_id, worker_lease_term, corr));
        }
        Ok(resp)
    }

    /// Stop accepting connections, shut down any attached membership bridge, close
    /// all open sockets (pre-handshake, `"RVSC"`, and `"RVSP"`), wake all background
    /// threads, and join cleanly. Idempotent.
    pub fn shutdown(&mut self) {
        // Signal shared stop and abort any blocked log RPCs BEFORE joining the
        // membership bridge so an in-flight `on_worker_departed` callback calling
        // `unregister_worker` cannot stall shutdown.
        stop_shared(&self.shared);
        if let Some(bridge) = self
            .membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            bridge.shutdown();
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.poller_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.placer_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.lease_reaper_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.shard_discovery_thread.take() {
            let _ = handle.join();
        }

        let (lock, cv) = &*self.shared.active_connections;
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_count, wait_res) = cv
                .wait_timeout(count, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            count = next_count;
            if wait_res.timed_out() {
                break;
            }
        }
        drop(count);
        if let Some(handle) = self.diagnostic_thread.take() {
            self.shared.diagnostics.stop();
            let _ = handle.join();
        }
    }
}

impl Drop for SchedulerServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
