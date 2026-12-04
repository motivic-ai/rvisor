//! Top-level worker run loop, control-plane `join` handshake, and session orchestration.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_svid::MtlsClientStream;
use rvisor_protocol::{
    Attempt, JobId, JobRuntime, JoinRequest, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome,
    RequestId, WorkerMessage, is_supported_version,
};

use crate::cgroup::{CgroupPolicy, CgroupV2Hook, detect_delegated_cgroup_root};
use crate::cli::WorkerConfig;
use crate::console::ConsoleHub;
use crate::exposure::{ExposureConfig, ExposureTracker, WardenSnapshotBackend};
use crate::gpu_broker::{GpuBrokerConfig, GpuBrokerManager};
use crate::hooks::{
    CommandGpuScrubber, GpuCleanupHook, JobLifecycleHook, ReadOnlyLocalDirSpecValidator,
    SpecValidatorHook, TlsSignerHook, WorkerHooks,
};
use crate::imds::{ImdsConfig, ImdsEndpoint};
use crate::job_series::JobSeriesStore;
use crate::journal::{CompletedOutcome, ExitOutboxRecord, JournalStore, now_unix_ms};
use crate::net::WorkerNet;
use crate::pager_hook::PagerLifecycleHook;
use crate::peer_auth::PeerKey;
use crate::pool::{WardenPool, WardenPoolConfig};
use crate::probe::{ProbeOptions, default_identity, probe_with_gpus};
use crate::supervisor::{
    ReattachedWarden, RecoveryOutcome, SandboxControl, probe_and_reattach_with_version,
    spawn_reattached_supervisor,
};
use crate::telemetry::{WatermarkTracker, WorkerLocality};
use crate::wire::{
    FrameWriter, SharedMtlsReader, SharedMtlsStream, read_worker_frame,
    write_worker_frame_with_version,
};

use super::console_cache::ExitedConsoleCache;
use super::exec::{self};
use super::exit_outbox::run_exit_outbox_flusher;
use super::gpu_reconcile::{
    advertised_gpus, host_gpu_inventory, open_host_gpu_cleanup, reconcile_gpu_jobs,
};
use super::inbound::{ConnectionReader, Peer, run_connection_loop, run_inbound_listener};
use super::lifecycle::run_warden_renew_loop;
use super::loops::{run_imds_poller, run_lease_monitor, run_pass_scheduler, run_telemetry_loop};
use super::runtime_io;
use super::shared::{WorkerShared, resolve_exit_result};
use super::state::{
    ActiveSandboxEntry, ExitOutboxKey, LeaseWake, RequestOutcome, TelemetryWake, WardenRenewQueue,
    WorkerState,
};
use super::{
    CP_WRITE_TIMEOUT, EXITED_CONSOLE_BUDGET_BYTES, JoinTrace, WardenDataConfig, bind_tcp_fast,
    connect_tcp_fast, elapsed_us, join_request_frame_version, raise_nofile_soft_limit_to_hard,
    remove_inactive_job_dirs,
};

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
            mtls_runtime.as_ref(),
            #[cfg(unix)]
            handover_endpoint.as_ref(),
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

enum ControlPlaneConnect {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl ControlPlaneConnect {
    fn set_nodelay(&self, nodelay: bool) {
        match self {
            Self::Plain(s) => {
                let _ = s.set_nodelay(nodelay);
            }
            Self::Mtls(s) => {
                let _ = s.get_ref().set_nodelay(nodelay);
            }
        }
    }

    fn set_io_timeouts(&self, read: Option<Duration>, write: Option<Duration>) {
        match self {
            Self::Plain(s) => {
                let _ = s.set_read_timeout(read);
                let _ = s.set_write_timeout(write);
            }
            Self::Mtls(s) => {
                let _ = s.get_ref().set_read_timeout(read);
                let _ = s.get_ref().set_write_timeout(write);
            }
        }
    }

    fn write_join_request(&mut self, version: u16, msg: &WorkerMessage) -> io::Result<()> {
        match self {
            Self::Plain(s) => write_worker_frame_with_version(s, version, msg, 1),
            Self::Mtls(s) => {
                write_worker_frame_with_version(&mut **s, version, msg, 1)?;
                s.flush()
            }
        }
    }

    fn read_join_response(
        &mut self,
    ) -> io::Result<Option<(rvisor_protocol::FrameHeader, WorkerMessage)>> {
        match self {
            Self::Plain(s) => read_worker_frame(s),
            Self::Mtls(s) => read_worker_frame(&mut **s),
        }
    }

    fn split(
        self,
        negotiated_protocol_version: u16,
    ) -> io::Result<(ConnectionReader, Arc<FrameWriter>)> {
        match self {
            Self::Plain(tcp) => {
                let writer = Arc::new(FrameWriter::with_protocol_version(
                    tcp.try_clone()?,
                    negotiated_protocol_version,
                ));
                Ok((ConnectionReader::Plain(tcp), writer))
            }
            Self::Mtls(mtls) => {
                let shared = SharedMtlsStream::new(*mtls)?;
                let writer = Arc::new(FrameWriter::with_mtls_client(
                    Arc::clone(&shared),
                    negotiated_protocol_version,
                ));
                Ok((
                    ConnectionReader::MtlsClient(SharedMtlsReader::new(shared)),
                    writer,
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    mut config: WorkerConfig,
    worker_binary: &impl Fn() -> io::Result<PathBuf>,
    listener: &TcpListener,
    bound_addr: SocketAddr,
    bind_us: u64,
    peer_key: Option<PeerKey>,
    mtls_runtime: Option<&runtime_io::WorkerMtlsRuntime>,
    #[cfg(unix)] handover_endpoint: Option<&runtime_io::UpgradeHandoverEndpoint>,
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
    let mut job_lifecycle_hooks = std::mem::take(&mut config.job_lifecycle_hooks);
    let mut cgroup_hook: Option<Arc<CgroupV2Hook>> = None;
    if let Some(ref cgroup_root) = config.cgroup_root {
        let hook = Arc::new(CgroupV2Hook::open(cgroup_root, CgroupPolicy::default())?);
        // Install cgroup v2 first so `after_spawn` applies limits before downstream
        // hooks run, and `on_exit_committed` tears down the cgroup last (LIFO).
        job_lifecycle_hooks.insert(0, Arc::clone(&hook) as Arc<dyn JobLifecycleHook>);
        cgroup_hook = Some(hook);
    } else if let Some(detected_root) = detect_delegated_cgroup_root() {
        if let Ok(hook) = CgroupV2Hook::open(&detected_root, CgroupPolicy::default()) {
            let hook = Arc::new(hook);
            job_lifecycle_hooks.insert(0, Arc::clone(&hook) as Arc<dyn JobLifecycleHook>);
            cgroup_hook = Some(hook);
        } else {
            eprintln!(
                "rvisor-worker: cgroup v2 limits disabled (detected subtree `{}` is unusable)",
                detected_root.display()
            );
        }
    } else {
        eprintln!(
            "rvisor-worker: cgroup v2 limits disabled \
             (no --cgroup-root configured and no delegated cgroup v2 subtree detected)"
        );
    }
    if let Some(ref admin_sock) = config.pager_admin_sock {
        job_lifecycle_hooks.push(Arc::new(PagerLifecycleHook::new(admin_sock.clone())));
    }
    fs::create_dir_all(&config.blob_dir)?;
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

    let mut watermarks = WatermarkTracker::new();
    let mut exposure = ExposureTracker::new(ExposureConfig::from_worker_flags(
        config.reclaimable,
        config.reclaim_notice_ms,
        config.exposure_reserve_ms,
        config.initial_drain_rate_bps,
    ));

    let mut exit_outbox: HashMap<ExitOutboxKey, ExitOutboxRecord> = HashMap::new();
    let mut exited_sandboxes: HashMap<JobId, PlacementEpoch> = HashMap::new();
    let mut exited_sandbox_order: VecDeque<JobId> = VecDeque::new();
    for entry in loaded.exit_outbox {
        let rec = entry.record;
        watermarks.record_applied(rec.job_id);
        exit_outbox.insert((rec.job_id, rec.attempt, rec.epoch), entry);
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
        watermarks.record_applied(c.job_id);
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
    let mut consumed_exit_journals: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut recovered_exits: Vec<(JobId, u32, PlacementEpoch)> = Vec::new();
    let mut used_cpu_millis: u32 = 0;
    let mut used_memory_mib: u32 = 0;

    for active in loaded.active_jobs {
        watermarks.record_applied(active.job_id);
        match probe_and_reattach_with_version(&active, PROTOCOL_VERSION) {
            RecoveryOutcome::StillAlive(reattached) => {
                if reattached.record.process_pid != active.process_pid
                    || reattached.record.process_start_ticks != active.process_start_ticks
                {
                    journal_dirty = true;
                }
                let recovered_record = reattached.record.clone();
                used_cpu_millis = used_cpu_millis.saturating_add(active.limits.cpu_millis);
                used_memory_mib = used_memory_mib.saturating_add(active.limits.memory_mib);
                let initial_bytes = u64::from(active.limits.memory_mib).saturating_mul(1024 * 1024);
                let warden = active.runtime == JobRuntime::Rvisor && !active.is_image_build;
                let outcome = if warden {
                    PreemptionOutcome::Move
                } else {
                    PreemptionOutcome::Terminate
                };
                exposure.register_job(active.job_id, initial_bytes, outcome, Instant::now());
                let endpoint = active.control_socket_path.to_string_lossy().into_owned();
                request_index.insert(
                    (active.request_id, active.attempt),
                    RequestOutcome::Running {
                        job_id: active.job_id,
                        epoch: active.epoch,
                        control_endpoint: endpoint,
                    },
                );
                let is_checkpointable = warden;
                recovered_sandboxes.insert(
                    active.job_id,
                    ActiveSandboxEntry {
                        record: recovered_record,
                        control: Arc::clone(&reattached.control),
                        console: None,
                        tenant_id: 0,
                        is_checkpointable,
                        has_gpu: false,
                        gpu_vram_mib: 0,
                    },
                );
                reattached_wardens.push(reattached);
            }
            RecoveryOutcome::RecoveredExit {
                mut record,
                consume_exit_journal,
            } => {
                journal_dirty = true;
                let result = resolve_exit_result(
                    active.is_image_build,
                    &mut record,
                    &active.exit_journal_path,
                    None,
                );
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
                recovered_exits.push((record.job_id, record.attempt.0, record.epoch));
                exit_outbox.insert(
                    (record.job_id, record.attempt, record.epoch),
                    ExitOutboxRecord { record, result },
                );
                consumed_exit_journals.push((
                    active.control_socket_path,
                    active.exit_journal_path,
                    consume_exit_journal,
                ));
            }
        }
    }

    let warden_bin = config.resolved_warden_bin();

    // 1. Fast host capability probe (off network/DNS).
    let probe_start = Instant::now();
    let root = config
        .gpu_broker_manager
        .as_ref()
        .map_or(Path::new("/"), |m| m.config().sysfs_root.as_path());
    let inventory = host_gpu_inventory(root, &mut io::stderr());
    let gpu_slots = inventory
        .nvidia
        .as_ref()
        .map(|nv| nv.assignable_slots())
        .unwrap_or_default();
    let (count, classes) = advertised_gpus(&inventory, config.gpu_scrub_command.is_some());
    let mut probe = probe_with_gpus(
        &ProbeOptions {
            reclaimable: config.reclaimable,
            reclaim_notice_ms: config.reclaim_notice_ms,
            warden_bin: warden_bin.clone(),
        },
        count,
        classes,
    );
    let tool_dirs: Vec<PathBuf> =
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
    let vivid = crate::vivid::advertise(config.vivid.clone(), &mut probe, &tool_dirs);
    let identity = config.identity.clone().unwrap_or_else(default_identity);
    let probe_us = elapsed_us(probe_start);

    // 2. Bind the switch tunnel UDP socket (with `--net`) so the tunnel address is
    // known for `JoinRequest`. `--listen` was already bound in `run_with`.
    let bound_net = config.net.as_ref().map(WorkerNet::bind).transpose()?;

    // 3. Connect to `--control-plane` (TCP_NODELAY) and complete one-round-trip join.
    let connect_start = Instant::now();
    let mut cp_stream = match mtls_runtime {
        Some(mtls) => {
            if session_idx == 0 {
                ControlPlaneConnect::Mtls(Box::new(mtls.connect_scheduler(&config.control_plane)?))
            } else {
                let mut backoff = Duration::from_millis(50);
                loop {
                    if term_watcher.is_requested() {
                        return Ok(SessionOutcome::Ended);
                    }
                    match mtls.connect_scheduler(&config.control_plane) {
                        Ok(stream) => break ControlPlaneConnect::Mtls(Box::new(stream)),
                        Err(err) => {
                            eprintln!(
                                "rvisor-worker: reconnect to scheduler {} failed: {err}; retrying",
                                config.control_plane
                            );
                            thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_millis(250));
                        }
                    }
                }
            }
        }
        None => {
            if session_idx == 0 {
                ControlPlaneConnect::Plain(connect_tcp_fast(&config.control_plane)?)
            } else {
                let mut backoff = Duration::from_millis(50);
                loop {
                    if term_watcher.is_requested() {
                        return Ok(SessionOutcome::Ended);
                    }
                    match connect_tcp_fast(&config.control_plane) {
                        Ok(stream) => break ControlPlaneConnect::Plain(stream),
                        Err(err) => {
                            eprintln!(
                                "rvisor-worker: reconnect to scheduler {} failed: {err}; retrying",
                                config.control_plane
                            );
                            thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_millis(250));
                        }
                    }
                }
            }
        }
    };
    cp_stream.set_nodelay(true);
    let connect_us = elapsed_us(connect_start);

    // Anchor lease grant time BEFORE sending JoinRequest so network RTT never
    // shifts the worker fence past the control plane's grant window.
    let join_start = Instant::now();
    let tunnel_addr = bound_net
        .as_ref()
        .map(|net| net.tunnel_addr().to_string())
        .unwrap_or_default();
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity,
        listen_addr: bound_addr.to_string(),
        tunnel_addr,
        probe: probe.clone(),
    });
    // Frame `JoinRequest` at `PROTOCOL_VERSION`; every join carries `tunnel_addr`
    // and `gpu_classes`.
    if session_idx > 0 {
        cp_stream.set_io_timeouts(Some(CP_WRITE_TIMEOUT), Some(CP_WRITE_TIMEOUT));
    }
    let join_frame_version = join_request_frame_version(&probe);
    cp_stream.write_join_request(join_frame_version, &join_req)?;

    let join_resp = match cp_stream.read_join_response()? {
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
    if session_idx > 0 {
        cp_stream.set_io_timeouts(None, Some(CP_WRITE_TIMEOUT));
    }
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

    let locality = WorkerLocality {
        region_id: config.region_id,
        az_id: config.az_id,
        vpc_id: config.vpc_id,
    };

    let initially_expired = join_resp.lease_duration_ms <= join_resp.fence_margin_ms;
    let mut worker_state = WorkerState {
        worker_id: join_resp.worker_id,
        lease_term: join_resp.lease_term,
        lease_granted_at,
        lease_duration_ms: join_resp.lease_duration_ms,
        fence_margin_ms: join_resp.fence_margin_ms,
        self_fenced: initially_expired,
        rejoin_on_fence: false,
        pending_lease_renews: VecDeque::new(),
        last_renew_sent_at: None,
        locality,
        total_cpu_millis: probe.total_cpu_millis,
        total_memory_mib: probe.total_memory_mib,
        used_cpu_millis,
        used_memory_mib,
        draining: false,
        shutdown: false,
        drain_deadline: None,
        reclaim_notice_received: false,
        reclaim_deadline: None,
        rebalance_notice_received: false,
        highest_leader_term: loaded.highest_leader_term,
        tombstones,
        terminate_tombstones: HashSet::new(),
        terminate_tombstone_order: VecDeque::new(),
        sandboxes: recovered_sandboxes,
        request_index,
        exited_sandboxes,
        exited_sandbox_order,
        exited_consoles: ExitedConsoleCache::new(EXITED_CONSOLE_BUDGET_BYTES),
        exit_outbox,
        rewritten_exit_min_corr: HashMap::new(),
        outbox_flush_gen: 0,
        watermarks,
        exposure,
    };
    worker_state.trim_exited_sandboxes();

    if journal_dirty {
        journal.save(&worker_state.snapshot_journal())?;
        for (sock, exit_journal, consumed) in consumed_exit_journals {
            let _ = fs::remove_file(sock);
            if consumed {
                let _ = fs::remove_file(exit_journal);
            }
        }
    }

    remove_inactive_job_dirs(journal.dir(), &worker_state);

    if data_config.is_some() && negotiated_protocol_version < PROTOCOL_VERSION {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "rvisor-worker: data service isolation requires wire protocol >= \
                 {PROTOCOL_VERSION} for per-job tenant_id \
                 (scheduler negotiated v{negotiated_protocol_version}); refusing to start \
                 to prevent cross-tenant --data-namespace collapse"
            ),
        ));
    }

    if config.net.is_some() && negotiated_protocol_version < PROTOCOL_VERSION {
        eprintln!(
            "rvisor-worker: protocol {negotiated_protocol_version} names no tenant per job; \
             every sandbox on this worker shares --net-tenant's network"
        );
    }
    let net = bound_net
        .zip(config.net.as_ref())
        .map(|(bound, cfg)| {
            bound.start(
                cfg,
                join_resp.worker_id,
                config.region_id,
                join_resp.tunnel_key,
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
        Some(config.spec_validator.unwrap_or_else(|| {
            Arc::new(ReadOnlyLocalDirSpecValidator::new(config.blob_dir.clone()))
        }));
    let snapshot_committed_hook = config.snapshot_committed_hook;

    // Wire confined `gpuio` broker manager and crash-safe GPU scrub adapter strictly
    // off the join critical path.
    let gpu_broker: Option<Arc<GpuBrokerManager>> = if let Some(mgr) =
        config.gpu_broker_manager.take()
    {
        Some(mgr)
    } else if let (Some(cgroup_parent), Some(uid), Some(gid)) = (
        config.gpu_broker_cgroup_parent.clone(),
        config.gpu_broker_uid,
        config.gpu_broker_gid,
    ) {
        if uid == 0 {
            eprintln!(
                "rvisor-worker: refusing --gpu-broker-uid 0 (root); confined gpuio broker disabled"
            );
            None
        } else {
            let broker_binary = worker_binary()?;
            let mut broker_cfg = GpuBrokerConfig::new(
                cgroup_parent,
                journal.dir().join("gpu-brokers"),
                broker_binary,
                uid,
                gid,
            );
            broker_cfg.nvidia_driver_layer = config.nvidia_driver_layer.clone();
            Some(Arc::new(GpuBrokerManager::new(broker_cfg)))
        }
    } else {
        None
    };

    let reattached_jobs = reattached_wardens.iter().map(|r| r.record.job_id).collect();
    let recovery = reconcile_gpu_jobs(gpu_broker.as_deref(), &reattached_jobs, &mut worker_state);
    let (mut gpu_cleanup, scrub_thread) = if let Some(adapter) = config.gpu_scrub_adapter.take() {
        let mut hook = GpuCleanupHook::new(adapter);
        hook.recover_injected(recovery);
        (hook, None)
    } else {
        let command = if let Some(command) = config.gpu_scrub_command {
            let scrub_uid = gpu_broker
                .as_ref()
                .map(|m| m.config().broker_uid)
                .or(config.gpu_broker_uid);
            let scrub_gid = gpu_broker
                .as_ref()
                .map(|m| m.config().broker_gid)
                .or(config.gpu_broker_gid);
            Some(CommandGpuScrubber {
                worker_binary: worker_binary()?,
                command,
                timeout: Duration::from_millis(config.gpu_scrub_timeout_ms),
                stop: Arc::new(AtomicBool::new(false)),
                uid: scrub_uid,
                gid: scrub_gid,
                temp_root: journal.dir().join("gpu-scrub-tmp"),
            })
        } else {
            None
        };
        open_host_gpu_cleanup(
            gpu_slots,
            gpu_broker.as_ref().map(|m| m.config().sysfs_root.as_path()),
            gpu_broker.is_some(),
            journal.dir().join("gpu-clean-marks"),
            command,
            recovery,
        )?
    };
    if let Some(nv) = inventory.nvidia {
        gpu_cleanup.set_models(
            nv.gpus
                .into_iter()
                .filter_map(|gpu| Some((gpu.uuid?, gpu.model)))
                .collect(),
        );
    }
    if let Some(manager) = &gpu_broker {
        gpu_cleanup = gpu_cleanup.with_broker_cleaner(manager.clone());
    }

    let hooks = WorkerHooks {
        tls_signer: Arc::new(TlsSignerHook::default()),
        gpu_cleanup,
    };

    let shared = Arc::new(WorkerShared {
        blob_dir: config.blob_dir,
        warden_bin,
        inherit_warden_stdout: config.inherit_warden_stdout,
        consoles,
        peer_key,
        journal,
        negotiated_protocol_version,
        telemetry_interval_ms: join_resp.telemetry_interval_ms,
        pool,
        net,
        vivid,
        data_config,
        snapshot_backend: Arc::new(WardenSnapshotBackend),
        spec_validator,
        snapshot_committed_hook,
        job_series: JobSeriesStore::new(cgroup_hook.is_some()),
        cgroup_hook,
        job_lifecycle_hooks,
        gpu_broker,
        hooks,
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

    for (job_id, attempt, epoch) in recovered_exits {
        shared.run_on_exit_committed_hooks(job_id, attempt, epoch);
    }

    let (cp_reader, cp_writer) = cp_stream.split(negotiated_protocol_version)?;
    let _ = cp_writer.set_write_timeout(Some(CP_WRITE_TIMEOUT));
    term_watcher.register_session(Arc::clone(&shared), Arc::clone(&cp_writer));

    let had_reattached = !reattached_wardens.is_empty();
    let reattached_controls: Vec<Arc<SandboxControl>> = reattached_wardens
        .iter()
        .map(|r| Arc::clone(&r.control))
        .collect();

    // Spawn re-attached warden supervisors recovered from `--journal-dir`.
    for reattached in reattached_wardens {
        let handle = spawn_reattached_supervisor(Arc::clone(&shared), reattached)?;
        shared.track_session_thread(handle);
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

    // Spawn periodic v2 telemetry emitter & warden lease renewal fan-out worker
    // ONLY when wire protocol >= 2 was negotiated.
    if negotiated_protocol_version >= 2 {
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
