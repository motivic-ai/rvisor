//! Session bootstrap helpers: cgroup/pager lifecycle hooks, journal recovery & warden re-attach,
//! and GPU broker / scrub adapter initialization.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, JobId, JobRuntime, LeaderTerm, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome,
    RequestId,
};

use crate::cgroup::{CgroupPolicy, CgroupV2Hook, detect_delegated_cgroup_root};
use crate::cli::WorkerConfig;
use crate::exposure::{ExposureConfig, ExposureTracker};
use crate::gpu_broker::{GpuBrokerConfig, GpuBrokerManager};
use crate::hooks::{
    CommandGpuScrubber, EgressSecretProxyHook, GpuCleanupHook, JobLifecycleHook, ScrubThread,
};
use crate::journal::{CompletedOutcome, ExitOutboxRecord, JournalData, now_unix_ms};
use crate::pager_hook::PagerLifecycleHook;
use crate::supervisor::{ReattachedWarden, RecoveryOutcome, probe_and_reattach_with_version};
use crate::telemetry::WatermarkTracker;
use crate::worker::gpu_reconcile::{open_host_gpu_cleanup, reconcile_gpu_jobs};
use crate::worker::shared::resolve_exit_result;
use crate::worker::state::{ActiveSandboxEntry, ExitOutboxKey, RequestOutcome, WorkerState};
use rvisor_worker_switch::egress_proxy::{DEFAULT_EGRESS_PROXY_GATEWAY_IP, EgressProxyAdminClient};

pub(super) struct RecoveredJournalState {
    pub(super) highest_leader_term: LeaderTerm,
    pub(super) tombstones: HashMap<(RequestId, Attempt), u64>,
    pub(super) watermarks: WatermarkTracker,
    pub(super) exposure: ExposureTracker,
    pub(super) exit_outbox: HashMap<ExitOutboxKey, ExitOutboxRecord>,
    pub(super) exited_sandboxes: HashMap<JobId, PlacementEpoch>,
    pub(super) exited_sandbox_order: VecDeque<JobId>,
    pub(super) request_index: HashMap<(RequestId, Attempt), RequestOutcome>,
    pub(super) recovered_sandboxes: HashMap<JobId, ActiveSandboxEntry>,
    pub(super) reattached_wardens: Vec<ReattachedWarden>,
    pub(super) consumed_exit_journals: Vec<(PathBuf, PathBuf, bool)>,
    pub(super) recovered_exits: Vec<(JobId, u32, PlacementEpoch)>,
    pub(super) used_cpu_millis: u32,
    pub(super) used_memory_mib: u32,
    pub(super) journal_dirty: bool,
}

pub(super) type LifecycleHooksBundle = (
    Vec<Arc<dyn JobLifecycleHook>>,
    Option<Arc<CgroupV2Hook>>,
    Option<Arc<PagerLifecycleHook>>,
    Option<Arc<EgressSecretProxyHook>>,
);

pub(super) fn init_job_lifecycle_hooks(
    config: &mut WorkerConfig,
) -> io::Result<LifecycleHooksBundle> {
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
    let mut pager_hook: Option<Arc<PagerLifecycleHook>> = None;
    if let Some(ref admin_sock) = config.pager_admin_sock {
        let hook = Arc::new(PagerLifecycleHook::new(admin_sock.clone()));
        job_lifecycle_hooks.push(Arc::clone(&hook) as Arc<dyn JobLifecycleHook>);
        pager_hook = Some(hook);
    }
    let mut egress_secret_hook: Option<Arc<EgressSecretProxyHook>> = None;
    if let Some(ref admin_sock) = config.egress_proxy_admin_socket {
        let client = EgressProxyAdminClient::connect(admin_sock);
        let gateway_addr = config
            .egress_proxy_gateway_addr
            .or_else(|| client.health().ok().map(|h| h.gateway_addr))
            .unwrap_or_else(|| SocketAddr::new(DEFAULT_EGRESS_PROXY_GATEWAY_IP, 3128));
        let ca_stage_root = config.journal_dir.join("egress-ca");
        let hook = Arc::new(EgressSecretProxyHook::with_switch_admin(
            client,
            gateway_addr,
            ca_stage_root,
        ));
        job_lifecycle_hooks.push(Arc::clone(&hook) as Arc<dyn JobLifecycleHook>);
        egress_secret_hook = Some(hook);
    }
    Ok((
        job_lifecycle_hooks,
        cgroup_hook,
        pager_hook,
        egress_secret_hook,
    ))
}

pub(super) fn recover_journal_state(
    loaded: JournalData,
    config: &WorkerConfig,
) -> RecoveredJournalState {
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
                let warden = active.runtime == JobRuntime::Warden && !active.is_image_build;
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
                        vivid_cpu_tag: None,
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

    RecoveredJournalState {
        highest_leader_term: loaded.highest_leader_term,
        tombstones,
        watermarks,
        exposure,
        exit_outbox,
        exited_sandboxes,
        exited_sandbox_order,
        request_index,
        recovered_sandboxes,
        reattached_wardens,
        consumed_exit_journals,
        recovered_exits,
        used_cpu_millis,
        used_memory_mib,
        journal_dirty,
    }
}

/// Wire confined `gpuio` broker manager and crash-safe GPU scrub adapter strictly
/// off the join critical path.
pub(super) fn init_gpu_broker_and_cleanup(
    config: &mut WorkerConfig,
    worker_binary: &impl Fn() -> io::Result<PathBuf>,
    journal_dir: &Path,
    inventory: rvisor_warden_gpu::inventory::HostGpuInventory,
    reattached_wardens: &[ReattachedWarden],
    worker_state: &mut WorkerState,
) -> io::Result<(
    Option<Arc<GpuBrokerManager>>,
    GpuCleanupHook,
    Option<ScrubThread>,
)> {
    let gpu_slots = inventory
        .nvidia
        .as_ref()
        .map(|nv| nv.assignable_slots())
        .unwrap_or_default();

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
                journal_dir.join("gpu-brokers"),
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
    let recovery = reconcile_gpu_jobs(gpu_broker.as_deref(), &reattached_jobs, worker_state);
    let (mut gpu_cleanup, scrub_thread) = if let Some(adapter) = config.gpu_scrub_adapter.take() {
        let mut hook = GpuCleanupHook::new(adapter);
        hook.recover_injected(recovery);
        (hook, None)
    } else {
        let command = if let Some(command) = config.gpu_scrub_command.take() {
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
                temp_root: journal_dir.join("gpu-scrub-tmp"),
            })
        } else {
            None
        };
        open_host_gpu_cleanup(
            gpu_slots,
            gpu_broker.as_ref().map(|m| m.config().sysfs_root.as_path()),
            gpu_broker.is_some(),
            journal_dir.join("gpu-clean-marks"),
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

    Ok((gpu_broker, gpu_cleanup, scrub_thread))
}

/// Reconcile a committed live-upgrade handover during standby takeover: separates surviving
/// live jobs from jobs whose NIC was left out or that exited mid-handover, detaches dead jobs
/// from the standby [`crate::net::WorkerNet`], and prunes stale/orphaned job directories under
/// `run_root`.
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn reconcile_standby_handover(
    committed: crate::live_upgrade::CommittedWorkerHandover,
    run_root: Option<&Path>,
) -> io::Result<crate::live_upgrade::HandoverReconciliation> {
    committed.reconcile(run_root)
}
