//! Top-level worker run loop and session orchestration.

mod join;
mod recovery;

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_svid::{SEALED_SECRETS_KEY_LEN, read_secrets_seal_key_file};
use rvisor_protocol::PROTOCOL_VERSION;

use crate::cli::WorkerConfig;
use crate::console::ConsoleHub;
use crate::drain_control::DrainControl;
#[cfg(unix)]
use crate::drain_control::DrainControlServer;
use crate::exposure::WardenSnapshotBackend;
use crate::hooks::{ReadOnlyLocalDirSpecValidator, SpecValidatorHook, TlsSignerHook, WorkerHooks};
use crate::imds::{ImdsConfig, ImdsEndpoint};
use crate::job_series::JobSeriesStore;
use crate::journal::JournalStore;
use crate::peer_auth::PeerKey;
use crate::pool::{WardenPool, WardenPoolConfig};
use crate::supervisor::{SandboxControl, spawn_reattached_supervisor};
use crate::telemetry::WorkerLocality;
use crate::wire::FrameWriter;

use super::console_cache::ExitedConsoleCache;
use super::exec;
use super::exit_outbox::run_exit_outbox_flusher;
use super::inbound::{Peer, run_connection_loop, run_inbound_listener};
use super::lifecycle::run_warden_renew_loop;
use super::loops::{
    run_imds_poller, run_lease_monitor, run_pager_monitor, run_pass_scheduler, run_telemetry_loop,
};
use super::runtime_io;
use super::shared::WorkerShared;
use super::state::{LeaseWake, TelemetryWake, WardenRenewQueue, WorkerState};
use super::{
    CP_WRITE_TIMEOUT, EXITED_CONSOLE_BUDGET_BYTES, WardenDataConfig, bind_tcp_fast, elapsed_us,
    raise_nofile_soft_limit_to_hard, remove_inactive_job_dirs,
};

use join::probe_and_join;
use recovery::{init_gpu_broker_and_cleanup, init_job_lifecycle_hooks, recover_journal_state};

pub fn run(config: WorkerConfig) -> io::Result<()> {
    run_with(config, env::current_exe)
}

/// Run with an explicit worker bundle for the GPU scrub trampoline and default broker.
pub fn run_with_worker_binary(config: WorkerConfig, worker_binary: PathBuf) -> io::Result<()> {
    run_with(config, || Ok(worker_binary.clone()))
}

pub(super) fn run_with(
    config: WorkerConfig,
    worker_binary: impl Fn() -> io::Result<PathBuf>,
) -> io::Result<()> {
    config
        .validate_gpu_broker()
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
    let _ = WardenDataConfig::from_options(
        config.data_socket.clone(),
        config.data_worker_socket.clone(),
        config.data_namespace_prefix.clone(),
    )
    .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;
    let peer_key = config
        .peer_key_file
        .as_deref()
        .map(PeerKey::read)
        .transpose()?;
    if config.egress_proxy_gateway_addr.is_some() && config.egress_proxy_admin_socket.is_none() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "--egress-proxy-gateway-addr requires --egress-proxy-admin-socket",
        ));
    }
    let secrets_seal_key = config
        .secrets_seal_key_file
        .as_deref()
        .map(|p| {
            read_secrets_seal_key_file(p).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
        })
        .transpose()?;

    // Bind `--listen` once for the worker's lifetime so its port stays stable across
    // control-plane reconnects and `--tls-*` / `--upgrade-handover-sock` fail closed
    // before `--addr-file` is written or the control plane is dialed.
    let bind_start = Instant::now();
    let listener = bind_tcp_fast(&config.listen)?;
    listener.set_nonblocking(true)?;
    let bound_addr = listener.local_addr()?;

    let mtls_runtime = match config.tls.as_ref() {
        Some(tls) => Some(runtime_io::WorkerMtlsRuntime::init(
            tls,
            listener.try_clone()?,
        )?),
        None => {
            if peer_key.is_none() && !bound_addr.ip().is_loopback() {
                eprintln!(
                    "rvisor-worker: no --peer-key-file: requests on --listen {bound_addr} are served to loopback peers only"
                );
            }
            None
        }
    };

    #[cfg(unix)]
    let handover_endpoint = config
        .upgrade_handover_sock
        .clone()
        .map(runtime_io::UpgradeHandoverEndpoint::bind)
        .transpose()?;

    let drain_control = config
        .drain_control
        .clone()
        .unwrap_or_else(|| Arc::new(DrainControl::new()));
    #[cfg(unix)]
    let _drain_server = config
        .drain_sock
        .clone()
        .map(|sock| DrainControlServer::bind(sock, Arc::clone(&drain_control)))
        .transpose()?;

    if let Some(ref addr_file) = config.addr_file {
        rvisor_common::fs::write_addr_file(addr_file, bound_addr)?;
    }
    let bind_us = elapsed_us(bind_start);

    let term_watcher = runtime_io::TermSignalWatcher::install()?;

    let mut session_idx: u64 = 0;
    let mut rejoin_backoff = Duration::from_millis(50);
    loop {
        if term_watcher.is_requested() {
            return Ok(());
        }
        let session_started = Instant::now();
        let session_res = run_session(
            config.clone(),
            &worker_binary,
            &listener,
            bound_addr,
            bind_us,
            peer_key.clone(),
            secrets_seal_key,
            mtls_runtime.as_ref(),
            #[cfg(unix)]
            handover_endpoint.as_ref(),
            Arc::clone(&drain_control),
            &term_watcher,
            session_idx,
        );
        if term_watcher.is_requested() {
            return Ok(());
        }
        match session_res {
            Ok(SessionOutcome::RejoinAfterFence) => {
                session_idx = session_idx.saturating_add(1);
                eprintln!(
                    "rvisor-worker: all fenced sandboxes ended; rejoining scheduler (session {session_idx})"
                );
                if session_started.elapsed() < Duration::from_millis(500) {
                    thread::sleep(rejoin_backoff);
                    rejoin_backoff = (rejoin_backoff * 2).min(Duration::from_secs(1));
                } else {
                    rejoin_backoff = Duration::from_millis(50);
                }
            }
            Ok(SessionOutcome::Ended) => {
                if mtls_runtime.is_none() {
                    return Ok(());
                }
                rejoin_backoff = Duration::from_millis(50);
                session_idx = session_idx.saturating_add(1);
            }
            Err(err) => {
                if session_idx == 0 {
                    return Err(err);
                }
                eprintln!("rvisor-worker: rejoin session {session_idx} failed: {err}; retrying");
                thread::sleep(rejoin_backoff);
                rejoin_backoff = (rejoin_backoff * 2).min(Duration::from_secs(1));
                session_idx = session_idx.saturating_add(1);
            }
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SessionOutcome {
    Ended,
    RejoinAfterFence,
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    mut config: WorkerConfig,
    worker_binary: &impl Fn() -> io::Result<PathBuf>,
    listener: &TcpListener,
    bound_addr: SocketAddr,
    bind_us: u64,
    peer_key: Option<PeerKey>,
    secrets_seal_key: Option<[u8; SEALED_SECRETS_KEY_LEN]>,
    mtls_runtime: Option<&runtime_io::WorkerMtlsRuntime>,
    #[cfg(unix)] handover_endpoint: Option<&runtime_io::UpgradeHandoverEndpoint>,
    drain_control: Arc<DrainControl>,
    term_watcher: &runtime_io::TermSignalWatcher,
    session_idx: u64,
) -> io::Result<SessionOutcome> {
    let total_start = Instant::now();
    let data_config = WardenDataConfig::from_options(
        config.data_socket.clone(),
        config.data_worker_socket.clone(),
        config.data_namespace_prefix.clone(),
    )
    .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;
    // Taken first: a second worker on this directory stops before it touches a cgroup or warden.
    let journal = JournalStore::open(config.journal_dir.clone())?;
    raise_nofile_soft_limit_to_hard();
    let (job_lifecycle_hooks, cgroup_hook, pager_hook, egress_secret_hook) =
        init_job_lifecycle_hooks(&mut config)?;
    fs::create_dir_all(&config.blob_dir)?;
    let loaded = journal.load()?;
    let recovered = recover_journal_state(loaded, &config);

    let warden_bin = config.resolved_warden_bin();
    let Some(joined) = probe_and_join(
        &config,
        &warden_bin,
        bound_addr,
        bind_us,
        total_start,
        mtls_runtime,
        term_watcher,
        session_idx,
    )?
    else {
        return Ok(SessionOutcome::Ended);
    };

    let negotiated_protocol_version = joined.join_resp.negotiated_protocol_version;
    let locality = WorkerLocality {
        region_id: config.region_id,
        az_id: config.az_id,
        vpc_id: config.vpc_id,
    };

    let initially_expired = joined.join_resp.lease_duration_ms <= joined.join_resp.fence_margin_ms;
    let mut recovered_activity = crate::telemetry::JobActivityTracker::new();
    let recover_now_ms = crate::journal::now_unix_ms();
    for &job_id in recovered.recovered_sandboxes.keys() {
        recovered_activity.register(job_id, recover_now_ms);
    }

    let mut worker_state = WorkerState {
        worker_id: joined.join_resp.worker_id,
        lease_term: joined.join_resp.lease_term,
        lease_granted_at: joined.lease_granted_at,
        lease_duration_ms: joined.join_resp.lease_duration_ms,
        fence_margin_ms: joined.join_resp.fence_margin_ms,
        self_fenced: initially_expired,
        rejoin_on_fence: false,
        pending_lease_renews: VecDeque::new(),
        last_renew_sent_at: None,
        locality,
        total_cpu_millis: joined.probe.total_cpu_millis,
        total_memory_mib: joined.probe.total_memory_mib,
        used_cpu_millis: recovered.used_cpu_millis,
        used_memory_mib: recovered.used_memory_mib,
        draining: false,
        shutdown: false,
        drain_deadline: None,
        reclaim_notice_received: false,
        reclaim_deadline: None,
        rebalance_notice_received: false,
        highest_leader_term: recovered.highest_leader_term,
        tombstones: recovered.tombstones,
        terminate_tombstones: HashSet::new(),
        terminate_tombstone_order: VecDeque::new(),
        sandboxes: recovered.recovered_sandboxes,
        request_index: recovered.request_index,
        exited_sandboxes: recovered.exited_sandboxes,
        exited_sandbox_order: recovered.exited_sandbox_order,
        exited_consoles: ExitedConsoleCache::new(EXITED_CONSOLE_BUDGET_BYTES),
        exit_outbox: recovered.exit_outbox,
        rewritten_exit_min_corr: HashMap::new(),
        outbox_flush_gen: 0,
        watermarks: recovered.watermarks,
        job_activity: recovered_activity,
        exposure: recovered.exposure,
    };
    worker_state.trim_exited_sandboxes();

    if recovered.journal_dirty {
        journal.save(&worker_state.snapshot_journal())?;
        for (sock, exit_journal, consumed) in recovered.consumed_exit_journals {
            let _ = fs::remove_file(sock);
            if consumed {
                let _ = fs::remove_file(exit_journal);
            }
        }
    }

    remove_inactive_job_dirs(journal.dir(), &worker_state);

    let net = joined
        .bound_net
        .zip(config.net.as_ref())
        .map(|(bound, cfg)| {
            bound.start(
                cfg,
                joined.join_resp.worker_id,
                config.region_id,
                joined.join_resp.tunnel_key,
            )
        })
        .transpose()?;

    // Start the pre-started idle warden pool strictly OFF the join critical path.
    // Disabled when `data_config.is_some()` because per-tenant `--data-namespace`
    // is bound at warden process spawn and cannot be assigned to a pre-started pool
    // warden.
    let consoles = if config.inherit_warden_stdout {
        None
    } else {
        Some(ConsoleHub::start()?)
    };
    let pool = if config.warden_pool_size > 0 && !initially_expired && data_config.is_none() {
        WardenPool::start_with_consoles(
            WardenPoolConfig {
                target_size: config.warden_pool_size,
                warden_bin: warden_bin.clone(),
                blob_dir: config.blob_dir.clone(),
                socket_dir: journal.dir().to_path_buf(),
                inherit_stdout: config.inherit_warden_stdout,
                nic_socket: net.is_some(),
                pager_sock: config.pager_sock.clone(),
            },
            consoles.clone(),
        )?
    } else {
        WardenPool::disabled()
    };

    let imds_config = match config.imds_endpoint.as_deref() {
        Some(raw) => {
            let ep =
                ImdsEndpoint::parse(raw).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
            Some(ImdsConfig::new(
                ep,
                config.imds_poll_interval_ms,
                config.reclaim_notice_ms,
            ))
        }
        None => None,
    };
    let pass_interval = (config.reclaimable && config.pass_interval_ms > 0)
        .then(|| Duration::from_millis(config.pass_interval_ms));

    // Install the configured spec validator (or default strictly read-only
    // `ReadOnlyLocalDirSpecValidator` backed by `--blob-dir`, performing zero
    // directory creation and never failing post-join) strictly OFF the join path.
    let spec_validator: Option<Arc<dyn SpecValidatorHook>> =
        Some(config.spec_validator.take().unwrap_or_else(|| {
            Arc::new(ReadOnlyLocalDirSpecValidator::new(config.blob_dir.clone()))
        }));
    let snapshot_committed_hook = config.snapshot_committed_hook.take();

    let (gpu_broker, gpu_cleanup, scrub_thread) = init_gpu_broker_and_cleanup(
        &mut config,
        worker_binary,
        journal.dir(),
        joined.inventory,
        &recovered.reattached_wardens,
        &mut worker_state,
    )?;

    let hooks = WorkerHooks {
        tls_signer: Arc::new(TlsSignerHook::default()),
        gpu_cleanup,
    };

    let shared = Arc::new(WorkerShared {
        blob_dir: config.blob_dir,
        warden_bin,
        pager_sock: config.pager_sock,
        inherit_warden_stdout: config.inherit_warden_stdout,
        consoles,
        peer_key,
        journal,
        negotiated_protocol_version,
        telemetry_interval_ms: joined.join_resp.telemetry_interval_ms,
        pool,
        net,
        vivid: joined.vivid,
        data_config,
        snapshot_backend: Arc::new(WardenSnapshotBackend),
        spec_validator,
        snapshot_committed_hook,
        job_series: JobSeriesStore::new(cgroup_hook.is_some()),
        cgroup_hook,
        pager_hook,
        egress_secret_hook,
        secrets_seal_key,
        bucket_credential_resolver: config.bucket_credential_resolver,
        job_lifecycle_hooks,
        gpu_broker,
        hooks,
        drain_control: Arc::clone(&drain_control),
        state: Mutex::new(worker_state),
        outbox_cv: Condvar::new(),
        outbox_ack_cv: Condvar::new(),
        telemetry_mu: Mutex::new(TelemetryWake::default()),
        telemetry_cv: Condvar::new(),
        lease_mu: Mutex::new(LeaseWake::default()),
        lease_cv: Condvar::new(),
        warden_renew_mu: Mutex::new(WardenRenewQueue::default()),
        warden_renew_cv: Condvar::new(),
        shutdown_mu: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        shutdown: AtomicBool::new(false),
        active_supervisors: AtomicUsize::new(0),
        self_fence_cleanup_active: AtomicUsize::new(0),
        session_threads: Mutex::new(Vec::new()),
        in_flight_snapshots: AtomicUsize::new(0),
        in_flight_execs: AtomicUsize::new(0),
        exec_replay: Mutex::new(exec::ExecReplayCache::new()),
        next_corr_id: AtomicU64::new(1_000_000),
        next_snapshot_id: AtomicU64::new(1),
    });

    for (job_id, attempt, epoch) in recovered.recovered_exits {
        shared.run_on_exit_committed_hooks(job_id, attempt, epoch);
    }

    {
        let weak_shared = Arc::downgrade(&shared);
        drain_control.on_change(move |_| {
            if let Some(s) = weak_shared.upgrade() {
                s.request_immediate_telemetry();
                s.notify_lease_updated();
            }
        });
        if drain_control.is_draining() {
            shared.request_immediate_telemetry();
            shared.notify_lease_updated();
        }
    }

    let (cp_reader, cp_writer) = joined.cp_stream.split(negotiated_protocol_version)?;
    let _ = cp_writer.set_write_timeout(Some(CP_WRITE_TIMEOUT));
    term_watcher.register_session(Arc::clone(&shared), Arc::clone(&cp_writer));

    let had_reattached = !recovered.reattached_wardens.is_empty();
    let reattached_controls: Vec<Arc<SandboxControl>> = recovered
        .reattached_wardens
        .iter()
        .map(|r| Arc::clone(&r.control))
        .collect();

    // Spawn re-attached warden supervisors recovered from `--journal-dir`.
    for reattached in recovered.reattached_wardens {
        let handle = spawn_reattached_supervisor(Arc::clone(&shared), reattached)?;
        shared.track_session_thread(handle);
    }

    // Signal initial READY (and resync any tracked registrations) to the pager daemon
    // after re-attaching surviving wardens so `--hold-sandbox-socket` unblocks promptly.
    if let Some(ref pager_hook) = shared.pager_hook
        && let Err(err) = pager_hook.resync_after_restart()
    {
        eprintln!("rvisor-worker: initial pager resync/READY deferred: {err}");
    }

    if initially_expired && had_reattached {
        // Surviving wardens from before a restart must be fenced immediately
        // when the control plane grants an already-expired lease window.
        shared.trigger_self_fence_no_rejoin("joined with already-expired lease window");
    } else if !initially_expired {
        // Negotiate v2 per-warden via v1-framed `Hello` so v2 wardens upgrade
        // cleanly upon `HelloAck` while older v1 wardens stay safely at v1.
        for control in &reattached_controls {
            control.send_hello_negotiate(negotiated_protocol_version);
        }
    }

    let mut bg_threads: Vec<JoinHandle<()>> = Vec::with_capacity(7);

    // Spawn the exit outbox flusher (flushes recovered exits immediately and retries until ExitAck).
    let flusher_shared = Arc::clone(&shared);
    let flusher_writer = Arc::clone(&cp_writer);
    bg_threads.push(
        thread::Builder::new()
            .name("exit-outbox".into())
            .spawn(move || run_exit_outbox_flusher(flusher_shared, flusher_writer))?,
    );

    // Spawn inbound `--listen` accept loop so direct control callers (e.g. terminate) also work.
    // A peer there negotiated nothing, so it is answered at a version an N-1 caller reads.
    let listener_shared = Arc::clone(&shared);
    let peer_version = negotiated_protocol_version.min(PROTOCOL_VERSION);
    let accept_listener = listener.try_clone()?;
    let mtls_listener = mtls_runtime.map(|m| Arc::clone(m.listener()));
    match thread::Builder::new()
        .name("worker-listen".into())
        .spawn(move || {
            run_inbound_listener(
                accept_listener,
                mtls_listener,
                listener_shared,
                peer_version,
            )
        }) {
        Ok(h) => bg_threads.push(h),
        Err(err) => {
            term_watcher.clear_session();
            signal_shutdown(&shared, &cp_writer, scrub_thread);
            shared.pool.shutdown();
            for h in bg_threads {
                let _ = h.join();
            }
            return Err(err);
        }
    }

    // Spawn optional `--upgrade-handover-sock` accept loop (Unix).
    #[cfg(unix)]
    if let Some(endpoint) = handover_endpoint {
        let handover_listener = endpoint.try_clone_listener()?;
        let handover_tcp = listener.try_clone()?;
        let handover_shared = Arc::clone(&shared);
        match thread::Builder::new()
            .name("upgrade-handover".into())
            .spawn(move || {
                runtime_io::run_upgrade_handover_loop(
                    handover_listener,
                    handover_tcp,
                    handover_shared,
                )
            }) {
            Ok(h) => bg_threads.push(h),
            Err(err) => {
                term_watcher.clear_session();
                signal_shutdown(&shared, &cp_writer, scrub_thread);
                shared.pool.shutdown();
                for h in bg_threads {
                    let _ = h.join();
                }
                return Err(err);
            }
        }
    }

    // Spawn periodic telemetry emitter & warden lease renewal fan-out worker.
    {
        let tel_shared = Arc::clone(&shared);
        let tel_writer = Arc::clone(&cp_writer);
        if let Ok(h) = thread::Builder::new()
            .name("worker-telemetry".into())
            .spawn(move || run_telemetry_loop(tel_shared, tel_writer))
        {
            bg_threads.push(h);
        }

        let renew_shared = Arc::clone(&shared);
        match thread::Builder::new()
            .name("warden-renew".into())
            .spawn(move || run_warden_renew_loop(renew_shared))
        {
            Ok(h) => bg_threads.push(h),
            Err(err) => {
                term_watcher.clear_session();
                signal_shutdown(&shared, &cp_writer, scrub_thread);
                shared.pool.shutdown();
                for h in bg_threads {
                    let _ = h.join();
                }
                return Err(err);
            }
        }
    }

    // Spawn monotonic lease renewal & self-fencing monitor (mandatory for safety).
    {
        let lease_shared = Arc::clone(&shared);
        let lease_writer = Arc::clone(&cp_writer);
        match thread::Builder::new()
            .name("lease-monitor".into())
            .spawn(move || run_lease_monitor(lease_shared, lease_writer))
        {
            Ok(h) => bg_threads.push(h),
            Err(err) => {
                term_watcher.clear_session();
                signal_shutdown(&shared, &cp_writer, scrub_thread);
                shared.pool.shutdown();
                for h in bg_threads {
                    let _ = h.join();
                }
                return Err(err);
            }
        }
    }

    // Spawn optional IMDSv2 reclaim & rebalance notice poller.
    if let Some(cfg) = imds_config {
        let imds_shared = Arc::clone(&shared);
        if let Ok(h) = thread::Builder::new()
            .name("imds-poller".into())
            .spawn(move || run_imds_poller(imds_shared, cfg))
        {
            bg_threads.push(h);
        }
    }

    // Spawn optional background pass snapshot scheduler on reclaimable workers.
    if let Some(interval) = pass_interval {
        let pass_shared = Arc::clone(&shared);
        if let Ok(h) = thread::Builder::new()
            .name("pass-scheduler".into())
            .spawn(move || run_pass_scheduler(pass_shared, interval))
        {
            bg_threads.push(h);
        }
    }

    // Spawn lightweight shutdown-aware pager reconnect monitor so a restarted
    // `--hold-sandbox-socket` pager receives live registration replay + READY promptly
    // even when no new sandbox spawns.
    if let Some(ref pager_hook) = shared.pager_hook {
        let pager_shared = Arc::clone(&shared);
        let pager_hook = Arc::clone(pager_hook);
        if let Ok(h) = thread::Builder::new()
            .name("pager-monitor".into())
            .spawn(move || run_pager_monitor(pager_shared, pager_hook))
        {
            bg_threads.push(h);
        }
    }

    // Spawn optional background mTLS X.509-SVID renewal loop (`POST /v1/renew`).
    if let (Some(mtls), Some(tls)) = (mtls_runtime, config.tls.as_ref())
        && let Some(ref renew_url) = tls.renew_url
    {
        let paths = rvisor_infra_svid::SvidPemPaths::new(
            &tls.cert_path,
            &tls.key_path,
            &tls.trust_bundle_path,
            &tls.trust_domain,
        );
        let renew_cfg = crate::svid_renew::SvidRenewConfig::new(
            renew_url.clone(),
            paths,
            Arc::clone(mtls.resolver()),
            mtls.trust_bundle().clone(),
        )
        .with_reloader(mtls.reloader().clone());
        let renew_shared = Arc::clone(&shared);
        if let Ok(h) = thread::Builder::new()
            .name("svid-renew".into())
            .spawn(move || crate::svid_renew::run_worker_svid_renew_loop(renew_shared, renew_cfg))
        {
            bg_threads.push(h);
        }
    }

    // Main bidirectional control-plane read loop.
    let loop_result = run_connection_loop(
        cp_reader,
        Arc::clone(&cp_writer),
        Arc::clone(&shared),
        Peer::ControlPlane,
    );

    // Clean shutdown without killing live active wardens (active wardens survive
    // worker process restart for re-attach), while cleanly reaping all idle
    // pre-started wardens in `WardenPool` and joining every background thread.
    // When tearing down after a self-fence to rejoin, join every supervisor and
    // self-fence cleanup thread first so every fenced sandbox has exited, written
    // its exit record to the journal, and released `JournalStore`'s lock before
    // the next session starts.
    let rejoin_after_fence = shared.should_rejoin_after_fence() && !term_watcher.is_requested();
    if rejoin_after_fence {
        cp_writer.shutdown();
        shared.join_session_threads();
    }
    term_watcher.clear_session();
    signal_shutdown(&shared, &cp_writer, scrub_thread);
    shared.pool.shutdown();
    for handle in bg_threads {
        let _ = handle.join();
    }
    if rejoin_after_fence {
        shared.join_session_threads();
    }
    drop(cp_writer);
    drop(shared);

    if rejoin_after_fence {
        Ok(SessionOutcome::RejoinAfterFence)
    } else {
        loop_result.map(|()| SessionOutcome::Ended)
    }
}

pub(crate) fn signal_shutdown(
    shared: &WorkerShared,
    cp_writer: &FrameWriter,
    scrub_thread: Option<crate::hooks::ScrubThread>,
) {
    if let Some(net) = &shared.net {
        net.stop();
    }
    {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        shared.shutdown.store(true, Ordering::Release);
    }
    {
        let mut flag = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
        *flag = true;
    }
    {
        let mut wake = shared
            .telemetry_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        wake.shutdown = true;
    }
    {
        let mut wake = shared.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
        wake.shutdown = true;
    }
    {
        let mut queue = shared
            .warden_renew_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        queue.shutdown = true;
        queue.latest = None;
    }
    shared.outbox_cv.notify_all();
    shared.outbox_ack_cv.notify_all();
    shared.shutdown_cv.notify_all();
    shared.telemetry_cv.notify_all();
    shared.lease_cv.notify_all();
    shared.warden_renew_cv.notify_all();
    cp_writer.shutdown();
    if let Some(hub) = &shared.consoles {
        hub.shutdown();
    }
    drop(scrub_thread);
}
