use std::collections::BTreeMap;
use std::time::Instant;

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, DrainRequest, ExitReason, FrameHeader, HashAlgorithm,
    JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, PreemptionOutcome, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    TerminateRequest, WorkerMessage,
};

use crate::null_worker::{NullWorkerConfig, NullWorkerState, OutboundFrame};

use super::{DrainConfig, DrainReport, GpuDrainSummary, percentile};

#[derive(Clone, Copy)]
enum SimJobKind {
    Cpu(PreemptionOutcome),
    GpuCheckpointable(usize),
    GpuNonCheckpointable,
}

pub(super) fn run_simulated_drain(cfg: &DrainConfig) -> Result<DrainReport, String> {
    let total_gpu_jobs = cfg
        .gpu_checkpointable_jobs
        .checked_add(cfg.gpu_non_checkpointable_jobs)
        .ok_or_else(|| "total GPU drain job count overflows usize".to_owned())?;
    let total_jobs = cfg
        .jobs
        .checked_add(total_gpu_jobs)
        .ok_or_else(|| "total drain job count overflows usize".to_owned())?;
    let jobs_u32 = u32::try_from(total_jobs)
        .map_err(|_| format!("drain total jobs {total_jobs} exceeds u32::MAX"))?;
    let worker_cfg = NullWorkerConfig {
        capacity: jobs_u32.max(16),
        reclaimable: true,
        reclaim_notice_ms: cfg.notice_window_ms.min(u32::MAX as u64) as u32,
        ..NullWorkerConfig::default()
    };
    let join_resp = JoinResponse {
        negotiated_protocol_version: PROTOCOL_VERSION,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 60_000,
        fence_margin_ms: 10_000,
        tunnel_key: [0x11; 32],
        telemetry_interval_ms: 5_000,
    };
    let mut state = NullWorkerState::new(worker_cfg, "127.0.0.1:0".to_owned(), &join_resp)?;

    let dummy_hdr = |corr: u64| FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: 0,
        payload_len: 0,
        correlation_id: corr,
    };

    // Spawn `cfg.jobs` CPU spot jobs (even mix of Move / Stop / Terminate) plus any
    // configured checkpointable and non-checkpointable GPU sandboxes.
    let mut jobs_by_id: BTreeMap<JobId, SimJobKind> = BTreeMap::new();
    let mut batch_items = Vec::with_capacity(total_jobs);
    let spec_blob = BlobId {
        tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest: [0x22; 32],
    };
    for idx in 0..total_jobs {
        let job_id = JobId::new(0, (idx + 1) as u64);
        let kind = if idx < cfg.jobs {
            let outcome = match idx % 3 {
                0 => PreemptionOutcome::Move,
                1 => PreemptionOutcome::Stop,
                _ => PreemptionOutcome::Terminate,
            };
            SimJobKind::Cpu(outcome)
        } else if idx < cfg.jobs + cfg.gpu_checkpointable_jobs {
            SimJobKind::GpuCheckpointable(idx - cfg.jobs)
        } else {
            SimJobKind::GpuNonCheckpointable
        };
        jobs_by_id.insert(job_id, kind);
        let mut req_id = [0u8; 16];
        req_id[..8].copy_from_slice(&(idx as u64 + 1).to_le_bytes());
        batch_items.push(SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: req_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::ColdBoot { spec: spec_blob },
            mode: SpawnMode::Resume,
            runtime: JobRuntime::Warden,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 0,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        });
    }

    let now = Instant::now();
    let mut out: Vec<OutboundFrame> = Vec::new();
    state.handle_message(
        dummy_hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: batch_items,
        }),
        now,
        &mut out,
    );
    state.poll_timers(now, &mut out);
    out.clear();

    // First send DrainRequest so the worker cordons itself and refuses new spawns.
    let drain_start = Instant::now();
    state.handle_message(
        dummy_hdr(2),
        WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: cfg.notice_window_ms,
        }),
        drain_start,
        &mut out,
    );
    out.clear();
    if !state.is_draining() {
        return Err("NullWorkerState did not enter draining state after DrainRequest".to_owned());
    }

    // Execute termination across all active jobs, verifying every job emits an ExitReport
    // and clears its outbox on ExitAck.
    let mut per_job_ms = Vec::with_capacity(total_jobs);
    let mut graceful_moves = 0usize;
    let mut graceful_stops = 0usize;
    let mut graceful_terminates = 0usize;
    let mut hard_kills = 0usize;
    let mut accounted = 0usize;

    let mut gpu_ckpt_ms = Vec::with_capacity(cfg.gpu_checkpointable_jobs);
    let mut gpu_non_ckpt_ms = Vec::with_capacity(cfg.gpu_non_checkpointable_jobs);
    let mut checkpointable_moved = 0usize;
    let mut checkpointable_hard_killed = 0usize;
    let mut non_checkpointable_terminated = 0usize;
    let mut non_checkpointable_hard_killed = 0usize;
    let mut pre_lock_refusals = 0usize;
    let mut max_sim_gpu_ms: f64 = 0.0;

    for (idx, (&job_id, &kind)) in jobs_by_id.iter().enumerate() {
        let t0 = Instant::now();
        out.clear();
        state.handle_message(
            dummy_hdr(100 + idx as u64),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch: PlacementEpoch(1),
                grace_ms: cfg.grace_ms,
            }),
            t0,
            &mut out,
        );

        let mut exit_reason: Option<ExitReason> = None;
        let responses = std::mem::take(&mut out);
        for frame in responses {
            if let WorkerMessage::ExitReport(report) = frame.message
                && report.record.job_id == job_id
            {
                exit_reason = Some(report.record.reason);
                let mut ack_out = Vec::new();
                state.handle_message(
                    dummy_hdr(100_000 + idx as u64),
                    WorkerMessage::ExitAck {
                        job_id: report.record.job_id,
                        attempt: report.record.attempt,
                        epoch: report.record.epoch,
                    },
                    Instant::now(),
                    &mut ack_out,
                );
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        match kind {
            SimJobKind::Cpu(outcome) => {
                per_job_ms.push(elapsed_ms);
                if let Some(reason) = exit_reason {
                    accounted += 1;
                    if matches!(reason, ExitReason::Killed) {
                        hard_kills += 1;
                    } else {
                        match outcome {
                            PreemptionOutcome::Move => graceful_moves += 1,
                            PreemptionOutcome::Stop => graceful_stops += 1,
                            PreemptionOutcome::Terminate => graceful_terminates += 1,
                        }
                    }
                }
            }
            SimJobKind::GpuCheckpointable(gpu_idx) => {
                // Deterministic live GPU+memory checkpoint latency model:
                // lock/gate/STW overhead (25 ms) + VRAM transfer at configured bandwidth + small per-slot spread.
                let vram_transfer_ms =
                    (cfg.gpu_vram_mib as f64 / cfg.gpu_checkpoint_bw_mib_s as f64) * 1000.0;
                let sim_ms = elapsed_ms + 25.0 + vram_transfer_ms + (gpu_idx as f64) * 2.5;
                per_job_ms.push(sim_ms);
                gpu_ckpt_ms.push(sim_ms);
                max_sim_gpu_ms = max_sim_gpu_ms.max(sim_ms);
                if let Some(reason) = exit_reason {
                    accounted += 1;
                    if matches!(reason, ExitReason::Killed) || sim_ms > cfg.notice_window_ms as f64
                    {
                        hard_kills += 1;
                        checkpointable_hard_killed += 1;
                    } else {
                        graceful_moves += 1;
                        checkpointable_moved += 1;
                    }
                }
            }
            SimJobKind::GpuNonCheckpointable => {
                // Non-checkpointable GPU (UVM / MIG / graphics) is refused before any
                // cuCheckpointProcessLock call and takes immediate Terminate disposition.
                pre_lock_refusals += 1;
                let sim_ms = elapsed_ms + 0.5;
                per_job_ms.push(sim_ms);
                gpu_non_ckpt_ms.push(sim_ms);
                max_sim_gpu_ms = max_sim_gpu_ms.max(sim_ms);
                if let Some(reason) = exit_reason {
                    accounted += 1;
                    if matches!(reason, ExitReason::Killed) || sim_ms > cfg.notice_window_ms as f64
                    {
                        hard_kills += 1;
                        non_checkpointable_hard_killed += 1;
                    } else {
                        graceful_terminates += 1;
                        non_checkpointable_terminated += 1;
                    }
                }
            }
        }
    }

    let wall_drain_ms = drain_start.elapsed().as_secs_f64() * 1000.0;
    let total_drain_ms = if total_gpu_jobs > 0 {
        wall_drain_ms.max(max_sim_gpu_ms)
    } else {
        wall_drain_ms
    };
    per_job_ms.sort_by(|a, b| a.total_cmp(b));
    gpu_ckpt_ms.sort_by(|a, b| a.total_cmp(b));
    gpu_non_ckpt_ms.sort_by(|a, b| a.total_cmp(b));

    let gpu_drain = if total_gpu_jobs > 0 {
        Some(GpuDrainSummary {
            checkpointable_jobs: cfg.gpu_checkpointable_jobs,
            checkpointable_moved,
            checkpointable_hard_killed,
            non_checkpointable_jobs: cfg.gpu_non_checkpointable_jobs,
            non_checkpointable_terminated,
            non_checkpointable_hard_killed,
            pre_lock_refusals,
            gpu_vram_mib_per_job: cfg.gpu_vram_mib,
            checkpointable_p50_ms: percentile(&gpu_ckpt_ms, 50.0),
            checkpointable_p95_ms: percentile(&gpu_ckpt_ms, 95.0),
            checkpointable_max_ms: gpu_ckpt_ms.last().copied().unwrap_or(0.0),
            non_checkpointable_p50_ms: percentile(&gpu_non_ckpt_ms, 50.0),
            non_checkpointable_max_ms: gpu_non_ckpt_ms.last().copied().unwrap_or(0.0),
        })
    } else {
        None
    };

    let pending_or_active = state.active_count() + state.pending_exits_count();
    let unaccounted_jobs = total_jobs.saturating_sub(accounted).max(pending_or_active);
    Ok(DrainReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        mode: "sim".to_owned(),
        host_os: std::env::consts::OS,
        host_arch: std::env::consts::ARCH,
        host_cpus: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        notice_window_ms: cfg.notice_window_ms,
        total_jobs,
        graceful_moves,
        graceful_stops,
        graceful_terminates,
        hard_kills,
        unaccounted_jobs,
        p50_ms: percentile(&per_job_ms, 50.0),
        p95_ms: percentile(&per_job_ms, 95.0),
        p99_ms: percentile(&per_job_ms, 99.0),
        max_ms: per_job_ms.last().copied().unwrap_or(0.0),
        total_drain_ms,
        pending_reason: None,
        gpu_drain,
    })
}
