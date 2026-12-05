//! Public [`SchedulerServer`] lifecycle, operator APIs, and membership bridge sink.

mod api;
mod bridge;
mod rpcs;

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::{ShardLog, ShardLogConfig, SharedShardLog};
use rvisor_protocol::{LeaseTerm, PlacementEpoch, WorkerId};

use crate::batch::{
    DEFAULT_MEMBERSHIP_SHARD_PROBE_LIMIT, DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT,
    discover_membership_shard_count_with_mtls,
};
use crate::diagnostics::{Diagnostics, write_lines};
use crate::log_handle::{LogHandle, RemoteLogHandle};
use crate::membership_bridge::MembershipBridgeHandle;
use crate::mtls::SchedulerMtlsListener;
use crate::plugin::{PluginHost, PluginHostConfig};

use super::accept::{AcceptListener, run_accept_loop};
use super::config::{LogMode, SchedulerConfig, validate_create_request_for_placement};
use super::loops::{
    run_lease_reaper, run_log_poller, run_membership_shard_discovery, run_placement_loop,
};
use super::session::arm_departure_sweep;
use super::shared::{SchedulerShared, stop_shared};
use super::state::{ActivePlacement, JobPhase, SchedulerState, TrackedJob};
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
            billing: config.billing.clone(),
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
                        gpu_exact_class: None,
                        vivid_snapshot_view: None,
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
            billing: config.billing,
            job_activity_sink: Mutex::new(None),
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
