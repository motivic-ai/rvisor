//! Spot worker drain scoreboard (`spot.md`).
//!
//! Tracks the primary invariant — **completeness first, speed second**:
//! every active job on a draining reclaimable host must reach a terminal
//! disposition (`moved`, `stopped`, `terminated`, or `hard_killed`) with
//! `unaccounted_jobs == 0`, while reporting latency percentiles (`p50`/`p95`/`p99`/`max`)
//! against the configured notice window.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, DrainRequest, ExitReason, FrameHeader,
    HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseRenewResponse,
    LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome, ReadyOutcome, RefusalReason,
    SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest, WorkerMessage,
    negotiate_protocol_version,
};

use crate::null_worker::{NullWorkerConfig, NullWorkerState, OutboundFrame};
use crate::runtime::{ProbeArtifact, RuntimeBenchConfig, prepare_probe_binary};

/// RAII child process guard that kills and reaps its child on drop so panics
/// or early returns never leak background processes on shared machines.
pub(crate) struct ChildGuard {
    child: Option<Child>,
    reap_timeout: Option<Duration>,
}

impl ChildGuard {
    pub(crate) fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            reap_timeout: None,
        }
    }

    pub(crate) fn inner_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child already taken")
    }

    pub(crate) fn kill_and_wait(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Kills the child and waits up to `timeout` for it. A child that was not reaped is an error
    /// that names its pid; the guard keeps it, and from then on its drop waits `timeout` too.
    pub(crate) fn kill_and_wait_for(&mut self, timeout: Duration) -> Result<(), String> {
        let Some(c) = self.child.as_mut() else {
            return Ok(());
        };
        self.reap_timeout = Some(timeout);
        let pid = c.id();
        let _ = c.kill();
        let deadline = Instant::now() + timeout;
        loop {
            match c.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    return Err(format!("pid {pid} still running {timeout:?} after SIGKILL"));
                }
                Err(e) => return Err(format!("try_wait on pid {pid} after SIGKILL: {e}")),
            }
        }
        self.child = None;
        Ok(())
    }

    pub(crate) fn mark_reaped(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        match self.reap_timeout {
            Some(timeout) => {
                let _ = self.kill_and_wait_for(timeout);
            }
            None => self.kill_and_wait(),
        }
    }
}

/// Default reclaim notice window (e.g. cloud spot preemption notice).
pub const DEFAULT_NOTICE_WINDOW_MS: u64 = 30_000;

/// Default active job count for `--sim` and `--live --worker null`.
pub const DEFAULT_SIM_JOBS: usize = 100;

/// Default active job count for `--live --worker real`.
pub const DEFAULT_LIVE_REAL_JOBS: usize = 8;

/// Default `RVISOR_PLATFORM` value for `--live --worker real`.
pub fn default_rvisor_platform() -> String {
    if cfg!(target_arch = "x86_64") {
        "systrap"
    } else {
        "ptrace"
    }
    .to_owned()
}

/// Target worker implementation for `drain --live`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum DrainWorkerKind {
    /// Spawn `rvisor-bench null-worker` speaking `rvisor-protocol`.
    #[default]
    Null,
    /// Spawn real `rvisor-worker` + `rvisor-warden` processes.
    Real,
}

impl DrainWorkerKind {
    /// Parse a `--worker` flag value (`null` or `real`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "null" => Ok(Self::Null),
            "real" => Ok(Self::Real),
            other => Err(format!(
                "invalid --worker `{other}` (expected `null` or `real`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Real => "real",
        }
    }
}

/// Default GPU VRAM footprint per checkpointable GPU sandbox in `--sim` mode (MiB).
pub const DEFAULT_GPU_VRAM_MIB: u64 = 256;

/// Default simulated GPU checkpoint transfer bandwidth in `--sim` mode (MiB/s).
pub const DEFAULT_GPU_CHECKPOINT_BW_MIB_S: u64 = 2048;

/// Configuration for a drain scoreboard run.
#[derive(Clone, Debug)]
pub struct DrainConfig {
    /// Run a local deterministic protocol simulation using `NullWorkerState`.
    pub sim: bool,
    /// Run a live loopback control-plane drain against a spawned worker process.
    pub live: bool,
    /// Worker implementation used when `live` is true (`Null` or `Real`).
    pub worker: DrainWorkerKind,
    /// Number of active CPU jobs on the draining worker.
    pub jobs: usize,
    /// Number of checkpointable compute-only GPU sandboxes draining via live GPU+memory
    /// checkpoint (`Move` disposition) inside the notice window.
    pub gpu_checkpointable_jobs: usize,
    /// Number of non-checkpointable GPU sandboxes (UVM / MIG / graphics) refused before
    /// any lock and drained via immediate `Terminate` disposition.
    pub gpu_non_checkpointable_jobs: usize,
    /// Simulated VRAM in use per checkpointable GPU sandbox (MiB, default `256`).
    pub gpu_vram_mib: u64,
    /// Simulated GPU VRAM checkpoint bandwidth in `--sim` mode (MiB/s, default `2048`).
    pub gpu_checkpoint_bw_mib_s: u64,
    /// Reclaim notice window in milliseconds.
    pub notice_window_ms: u64,
    /// Grace window sent on `TerminateRequest` in milliseconds.
    pub grace_ms: u32,
    /// Optional directory containing `rvisor-worker` and `rvisor-warden` binaries
    /// (defaults to the directory of the current executable).
    pub bin_dir: Option<PathBuf>,
    /// `RVISOR_PLATFORM` value passed to `rvisor-worker` in `--worker real` mode.
    pub platform: String,
}

impl Default for DrainConfig {
    fn default() -> Self {
        Self {
            sim: false,
            live: false,
            worker: DrainWorkerKind::Null,
            jobs: DEFAULT_SIM_JOBS,
            gpu_checkpointable_jobs: 0,
            gpu_non_checkpointable_jobs: 0,
            gpu_vram_mib: DEFAULT_GPU_VRAM_MIB,
            gpu_checkpoint_bw_mib_s: DEFAULT_GPU_CHECKPOINT_BW_MIB_S,
            notice_window_ms: DEFAULT_NOTICE_WINDOW_MS,
            grace_ms: 5_000,
            bin_dir: None,
            platform: default_rvisor_platform(),
        }
    }
}

/// Summary of GPU sandbox drain outcomes inside a reclaim notice window (Step 13).
#[derive(Clone, Debug, PartialEq)]
pub struct GpuDrainSummary {
    pub checkpointable_jobs: usize,
    pub checkpointable_moved: usize,
    pub checkpointable_hard_killed: usize,
    pub non_checkpointable_jobs: usize,
    pub non_checkpointable_terminated: usize,
    pub non_checkpointable_hard_killed: usize,
    pub pre_lock_refusals: usize,
    pub gpu_vram_mib_per_job: u64,
    pub checkpointable_p50_ms: f64,
    pub checkpointable_p95_ms: f64,
    pub checkpointable_max_ms: f64,
    pub non_checkpointable_p50_ms: f64,
    pub non_checkpointable_max_ms: f64,
}

/// Complete spot drain scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct DrainReport {
    pub binary_version: String,
    pub mode: String,
    pub host_os: &'static str,
    pub host_arch: &'static str,
    pub host_cpus: usize,
    pub notice_window_ms: u64,
    pub total_jobs: usize,
    pub graceful_moves: usize,
    pub graceful_stops: usize,
    pub graceful_terminates: usize,
    pub hard_kills: usize,
    pub unaccounted_jobs: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub total_drain_ms: f64,
    pub pending_reason: Option<String>,
    pub gpu_drain: Option<GpuDrainSummary>,
}

impl DrainReport {
    /// Skeleton report when real M5 C6 drain RPCs are not targeted.
    pub fn unimplemented_skeleton(notice_window_ms: u64) -> Self {
        Self {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
            mode: "live".to_owned(),
            host_os: std::env::consts::OS,
            host_arch: std::env::consts::ARCH,
            host_cpus: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            notice_window_ms,
            total_jobs: 0,
            graceful_moves: 0,
            graceful_stops: 0,
            graceful_terminates: 0,
            hard_kills: 0,
            unaccounted_jobs: 0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
            total_drain_ms: 0.0,
            pending_reason: Some(
                "requires M5 C6 spot drain controller (pass `--sim` for local protocol-level drain simulation)"
                    .to_owned(),
            ),
            gpu_drain: None,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.pending_reason.is_none()
            && self.unaccounted_jobs == 0
            && (self.graceful_moves
                + self.graceful_stops
                + self.graceful_terminates
                + self.hard_kills)
                == self.total_jobs
    }

    pub fn within_notice_budget(&self) -> bool {
        self.pending_reason.is_none() && self.total_drain_ms <= self.notice_window_ms as f64
    }

    /// Format a human-readable drain scoreboard table.
    pub fn format_table(&self) -> String {
        let mut out = String::new();
        out.push_str("=== rvisor drain scoreboard (completeness first, speed second) ===\n");
        out.push_str(&format!(
            "mode: {} | host: {}/{} ({} CPUs) | notice_window: {} ms | binary_version: {}\n",
            self.mode,
            self.host_os,
            self.host_arch,
            self.host_cpus,
            self.notice_window_ms,
            self.binary_version
        ));
        if let Some(ref reason) = self.pending_reason {
            out.push_str(&format!("\nstatus: pending ({reason})\n"));
            return out;
        }
        out.push_str("\nCompleteness (primary invariant):\n");
        out.push_str(&format!("  total_jobs          : {}\n", self.total_jobs));
        out.push_str(&format!(
            "  unaccounted_jobs    : {}  (target: 0)\n",
            self.unaccounted_jobs
        ));
        out.push_str(&format!(
            "  graceful_moves      : {}\n",
            self.graceful_moves
        ));
        out.push_str(&format!(
            "  graceful_stops      : {}\n",
            self.graceful_stops
        ));
        out.push_str(&format!(
            "  graceful_terminates : {}\n",
            self.graceful_terminates
        ));
        out.push_str(&format!("  hard_kills          : {}\n", self.hard_kills));
        out.push_str(&format!(
            "  completeness        : {}\n",
            if self.is_complete() { "PASS" } else { "FAIL" }
        ));
        out.push_str("\nSpeed (secondary):\n");
        out.push_str(&format!("  drain_p50_ms        : {:.3} ms\n", self.p50_ms));
        out.push_str(&format!("  drain_p95_ms        : {:.3} ms\n", self.p95_ms));
        out.push_str(&format!("  drain_p99_ms        : {:.3} ms\n", self.p99_ms));
        out.push_str(&format!("  drain_max_ms        : {:.3} ms\n", self.max_ms));
        out.push_str(&format!(
            "  total_drain_ms      : {:.3} ms  (within {} ms notice: {})\n",
            self.total_drain_ms,
            self.notice_window_ms,
            self.within_notice_budget()
        ));
        if let Some(ref gpu) = self.gpu_drain {
            out.push_str("\nGPU Sandbox Drain (Step 13):\n");
            out.push_str(&format!(
                "  gpu_checkpointable  : {} jobs (moved={}, hard_killed={}, vram={} MiB/job, p50={:.2} ms, p95={:.2} ms, max={:.2} ms)\n",
                gpu.checkpointable_jobs,
                gpu.checkpointable_moved,
                gpu.checkpointable_hard_killed,
                gpu.gpu_vram_mib_per_job,
                gpu.checkpointable_p50_ms,
                gpu.checkpointable_p95_ms,
                gpu.checkpointable_max_ms,
            ));
            out.push_str(&format!(
                "  gpu_non_ckpt        : {} jobs (terminated={}, hard_killed={}, pre_lock_refusals={}, p50={:.2} ms, max={:.2} ms)\n",
                gpu.non_checkpointable_jobs,
                gpu.non_checkpointable_terminated,
                gpu.non_checkpointable_hard_killed,
                gpu.pre_lock_refusals,
                gpu.non_checkpointable_p50_ms,
                gpu.non_checkpointable_max_ms,
            ));
        }
        out
    }

    /// Format compact JSON without external dependencies.
    pub fn format_json(&self) -> String {
        let status = match &self.pending_reason {
            Some(reason) => format!(
                "\"status\":\"pending\",\"reason\":\"{}\"",
                escape_json(reason)
            ),
            None => format!(
                "\"status\":\"measured\",\"complete\":{},\"within_notice_budget\":{}",
                self.is_complete(),
                self.within_notice_budget()
            ),
        };
        let gpu_json = match &self.gpu_drain {
            None => String::new(),
            Some(gpu) => format!(
                ",\"gpu_drain\":{{\"checkpointable_jobs\":{},\"checkpointable_moved\":{},\"checkpointable_hard_killed\":{},\"non_checkpointable_jobs\":{},\"non_checkpointable_terminated\":{},\"non_checkpointable_hard_killed\":{},\"pre_lock_refusals\":{},\"gpu_vram_mib_per_job\":{},\"checkpointable_p50_ms\":{:.3},\"checkpointable_p95_ms\":{:.3},\"checkpointable_max_ms\":{:.3},\"non_checkpointable_p50_ms\":{:.3},\"non_checkpointable_max_ms\":{:.3}}}",
                gpu.checkpointable_jobs,
                gpu.checkpointable_moved,
                gpu.checkpointable_hard_killed,
                gpu.non_checkpointable_jobs,
                gpu.non_checkpointable_terminated,
                gpu.non_checkpointable_hard_killed,
                gpu.pre_lock_refusals,
                gpu.gpu_vram_mib_per_job,
                gpu.checkpointable_p50_ms,
                gpu.checkpointable_p95_ms,
                gpu.checkpointable_max_ms,
                gpu.non_checkpointable_p50_ms,
                gpu.non_checkpointable_max_ms,
            ),
        };
        format!(
            "{{\"scoreboard\":\"drain\",\"binary_version\":\"{}\",\"mode\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},{},\"notice_window_ms\":{},\"completeness\":{{\"total_jobs\":{},\"unaccounted_jobs\":{},\"graceful_moves\":{},\"graceful_stops\":{},\"graceful_terminates\":{},\"hard_kills\":{}}},\"latency_ms\":{{\"p50\":{:.3},\"p95\":{:.3},\"p99\":{:.3},\"max\":{:.3},\"total_drain\":{:.3}}}{gpu_json}}}",
            escape_json(&self.binary_version),
            escape_json(&self.mode),
            self.host_os,
            self.host_arch,
            self.host_cpus,
            status,
            self.notice_window_ms,
            self.total_jobs,
            self.unaccounted_jobs,
            self.graceful_moves,
            self.graceful_stops,
            self.graceful_terminates,
            self.hard_kills,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.max_ms,
            self.total_drain_ms
        )
    }

    /// Save this report atomically to `path` as JSON.
    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.format_json() + "\n"))
    }

    /// Compare this report against a saved baseline JSON file.
    pub fn compare_baseline_file(&self, baseline_path: &Path) -> Result<String, String> {
        let raw = fs::read_to_string(baseline_path).map_err(|e| {
            format!(
                "failed to read drain baseline `{}`: {e}",
                baseline_path.display()
            )
        })?;
        if !raw.contains("\"status\":\"measured\"") {
            return Err(format!(
                "drain baseline `{}` is not measured (status is pending); cannot compare",
                baseline_path.display()
            ));
        }
        let completeness_obj = extract_json_object(&raw, "\"completeness\":")
            .ok_or_else(|| "baseline JSON missing `completeness` object".to_owned())?;
        let latency_obj = extract_json_object(&raw, "\"latency_ms\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms` object".to_owned())?;
        let base_p50 = extract_json_f64(latency_obj, "\"p50\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms.p50`".to_owned())?;
        let base_p99 = extract_json_f64(latency_obj, "\"p99\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms.p99`".to_owned())?;
        let base_total = extract_json_f64(latency_obj, "\"total_drain\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms.total_drain`".to_owned())?;
        let base_unacc = extract_json_u64(completeness_obj, "\"unaccounted_jobs\":")
            .ok_or_else(|| "baseline JSON missing `completeness.unaccounted_jobs`".to_owned())?;

        Ok(format!(
            "--- Drain Comparison vs Baseline ({}) ---\n\
             \x20 unaccounted_jobs : {} vs {} (delta {:+})\n\
             \x20 drain_p50_ms     : {:.3} ms vs {:.3} ms ({:+.3} ms)\n\
             \x20 drain_p99_ms     : {:.3} ms vs {:.3} ms ({:+.3} ms)\n\
             \x20 total_drain_ms   : {:.3} ms vs {:.3} ms ({:+.3} ms)\n",
            baseline_path.display(),
            self.unaccounted_jobs,
            base_unacc,
            self.unaccounted_jobs as i64 - base_unacc as i64,
            self.p50_ms,
            base_p50,
            self.p50_ms - base_p50,
            self.p99_ms,
            base_p99,
            self.p99_ms - base_p99,
            self.total_drain_ms,
            base_total,
            self.total_drain_ms - base_total,
        ))
    }
}

/// Run the drain scoreboard according to `cfg`.
pub fn run_drain_scoreboard(cfg: &DrainConfig) -> Result<DrainReport, String> {
    if cfg.sim && cfg.live {
        return Err("cannot combine `--sim` and `--live`".to_owned());
    }
    if !cfg.sim && !cfg.live {
        return Ok(DrainReport::unimplemented_skeleton(cfg.notice_window_ms));
    }
    let total_gpu_jobs = cfg
        .gpu_checkpointable_jobs
        .checked_add(cfg.gpu_non_checkpointable_jobs)
        .ok_or_else(|| "total GPU drain job count overflows usize".to_owned())?;
    if cfg.jobs == 0 && total_gpu_jobs == 0 {
        return Err("drain --jobs must be at least 1".to_owned());
    }
    if cfg.gpu_checkpointable_jobs > 0 && cfg.gpu_checkpoint_bw_mib_s == 0 {
        return Err("drain --gpu-checkpoint-bw-mib-s must be at least 1".to_owned());
    }
    if cfg.live && total_gpu_jobs > 0 {
        return Err(
            "GPU sandbox drain modeling is currently supported in `--sim` mode (pass `--sim --with-gpu`)"
                .to_owned(),
        );
    }
    if cfg.sim {
        run_simulated_drain(cfg)
    } else {
        run_live_drain(cfg)
    }
}

#[derive(Clone, Copy)]
enum SimJobKind {
    Cpu(PreemptionOutcome),
    GpuCheckpointable(usize),
    GpuNonCheckpointable,
}

fn run_simulated_drain(cfg: &DrainConfig) -> Result<DrainReport, String> {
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
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 0,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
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

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create temp dir `{}`: {e}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn resolve_worker_bins(explicit: Option<&Path>) -> Result<(PathBuf, PathBuf), String> {
    let mut candidates = Vec::new();
    if let Some(dir) = explicit {
        candidates.push(dir.to_path_buf());
    } else {
        let exe = std::env::current_exe()
            .map_err(|e| format!("failed to locate current executable: {e}"))?;
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
            // During `cargo test`, test binaries live under `target/<profile>/deps`.
            if let Some(parent) = dir.parent() {
                candidates.push(parent.to_path_buf());
            }
        }
    }

    for dir in &candidates {
        let worker = dir.join("rvisor-worker");
        let warden = dir.join("rvisor-warden");
        if worker.is_file() && warden.is_file() {
            return Ok((worker, warden));
        }
    }

    let searched: Vec<String> = candidates.iter().map(|d| d.display().to_string()).collect();
    Err(format!(
        "could not locate `rvisor-worker` and `rvisor-warden` in [{}] (pass `--bin-dir <dir>` or build them with `cargo build --release -p rvisor-worker -p rvisor-warden`)",
        searched.join(", ")
    ))
}

fn tail_stderr(path: &Path) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let tail: Vec<&str> = text.lines().rev().take(6).collect();
    if tail.is_empty() {
        String::new()
    } else {
        format!(
            " [worker stderr: {}]",
            tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
        )
    }
}

struct LiveDrainStats {
    graceful_moves: usize,
    graceful_stops: usize,
    graceful_terminates: usize,
    hard_kills: usize,
    unaccounted_jobs: usize,
    per_job_ms: Vec<f64>,
    total_drain_ms: f64,
}

fn run_live_drain(cfg: &DrainConfig) -> Result<DrainReport, String> {
    let tmp = TempDir::new("rvisor-drain-live")?;
    let stderr_path = tmp.path().join("worker.stderr");
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("failed to bind ephemeral control-plane mock: {e}"))?;
    let cp_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read mock listener addr: {e}"))?;

    let notice_ms_u32 = cfg.notice_window_ms.min(u32::MAX as u64) as u32;
    let (spec_blob, mut child_guard) = match cfg.worker {
        DrainWorkerKind::Null => {
            let exe = std::env::current_exe()
                .map_err(|e| format!("failed to locate current rvisor-bench executable: {e}"))?;
            // Capacity strictly exceeds `cfg.jobs` so the post-cordon probe is refused
            // specifically for `RefusalReason::Draining`, not `NoCapacity`.
            let capacity = u32::try_from(cfg.jobs.saturating_add(16).max(32))
                .map_err(|_| format!("drain --jobs {} exceeds u32 capacity", cfg.jobs))?;
            let stderr_file = File::create(&stderr_path)
                .map_err(|e| format!("failed to create `{}`: {e}", stderr_path.display()))?;
            let child = Command::new(&exe)
                .args([
                    "null-worker",
                    "--control-plane",
                    &cp_addr.to_string(),
                    "--listen",
                    "127.0.0.1:0",
                    "--capacity",
                    &capacity.to_string(),
                    "--identity",
                    "drain-bench-null-worker",
                    "--reclaimable",
                    "--reclaim-notice-ms",
                    &notice_ms_u32.to_string(),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(stderr_file)
                .spawn()
                .map_err(|e| format!("failed to spawn null-worker `{}`: {e}", exe.display()))?;
            let dummy_spec = BlobId {
                tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                digest: [0x22; 32],
            };
            (dummy_spec, ChildGuard::new(child))
        }
        DrainWorkerKind::Real => {
            let (worker_bin, warden_bin) = resolve_worker_bins(cfg.bin_dir.as_deref())?;
            let blob_dir = tmp.path().join("blobs");
            let journal_dir = tmp.path().join("journal");
            fs::create_dir_all(&blob_dir).map_err(|e| format!("failed to create blob dir: {e}"))?;
            fs::create_dir_all(&journal_dir)
                .map_err(|e| format!("failed to create journal dir: {e}"))?;

            let probe_path = match prepare_probe_binary(&RuntimeBenchConfig::default(), tmp.path())?
            {
                ProbeArtifact::FullStatic {
                    path,
                    freestanding: true,
                } => path,
                _ => {
                    return Err(
                        "drain --live --worker real requires the freestanding static probe (gcc/cc/clang on Linux)"
                            .to_owned(),
                    );
                }
            };
            let store = LocalDirStore::open(&blob_dir)
                .map_err(|e| format!("failed to open LocalDirStore: {e}"))?;
            let elf =
                fs::read(&probe_path).map_err(|e| format!("failed to read probe binary: {e}"))?;
            let (image, _) = store
                .put_data(&elf)
                .map_err(|e| format!("failed to store probe ELF blob: {e}"))?;
            let sleep_ms = cfg.notice_window_ms.saturating_add(60_000).max(60_000);
            let spec = ColdBootSpec {
                image,
                argv: vec!["probe".into(), "sleep".into(), sleep_ms.to_string()],
                env: Vec::new(),
                tty: false,
                options: Default::default(),
            };
            let (spec_blob, _) = store
                .put_cold_boot_spec(&spec)
                .map_err(|e| format!("failed to store ColdBootSpec blob: {e}"))?;

            let stderr_file = File::create(&stderr_path)
                .map_err(|e| format!("failed to create `{}`: {e}", stderr_path.display()))?;
            let child = Command::new(&worker_bin)
                .env("RVISOR_PLATFORM", &cfg.platform)
                .args([
                    "--control-plane",
                    &cp_addr.to_string(),
                    "--listen",
                    "127.0.0.1:0",
                    "--blob-dir",
                ])
                .arg(&blob_dir)
                .arg("--journal-dir")
                .arg(&journal_dir)
                .arg("--warden-bin")
                .arg(&warden_bin)
                .args([
                    "--identity",
                    "drain-bench-real-worker",
                    "--reclaimable",
                    "--reclaim-notice-ms",
                    &notice_ms_u32.to_string(),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(stderr_file)
                .spawn()
                .map_err(|e| {
                    format!(
                        "failed to spawn rvisor-worker `{}`: {e}",
                        worker_bin.display()
                    )
                })?;
            (spec_blob, ChildGuard::new(child))
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_server = Arc::clone(&stop);
    let server_cfg = cfg.clone();
    let (tx, rx) = mpsc::channel::<Result<LiveDrainStats, String>>();
    let server_thread = thread::spawn(move || {
        let res = run_mock_drain_cp(listener, &server_cfg, spec_blob, &stop_server);
        let _ = tx.send(res);
    });
    struct ServerJoinGuard {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }
    impl Drop for ServerJoinGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
    let _server_guard = ServerJoinGuard {
        stop,
        handle: Some(server_thread),
    };

    let overall_timeout = Duration::from_millis(
        cfg.notice_window_ms
            .saturating_add(u64::from(cfg.grace_ms))
            .saturating_add(30_000)
            .max(45_000),
    );
    let deadline = Instant::now() + overall_timeout;
    let stats_res = loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(res) => break res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(Some(status)) = child_guard.inner_mut().try_wait() {
                    child_guard.mark_reaped();
                    break Err(format!(
                        "worker ({}) exited early with {status} before completing drain{}",
                        cfg.worker.as_str(),
                        tail_stderr(&stderr_path)
                    ));
                }
                if Instant::now() >= deadline {
                    break Err(format!(
                        "timed out waiting for live drain ({}) to complete{}",
                        cfg.worker.as_str(),
                        tail_stderr(&stderr_path)
                    ));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(format!(
                    "mock control-plane thread terminated unexpectedly{}",
                    tail_stderr(&stderr_path)
                ));
            }
        }
    };

    child_guard.kill_and_wait();
    drop(_server_guard);

    let mut stats = stats_res.map_err(|e| {
        if e.contains("[worker stderr:") {
            e
        } else {
            format!("{e}{}", tail_stderr(&stderr_path))
        }
    })?;
    stats.per_job_ms.sort_by(|a, b| a.total_cmp(b));

    let mode = match cfg.worker {
        DrainWorkerKind::Null => "live-null",
        DrainWorkerKind::Real => "live-real",
    };

    Ok(DrainReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        mode: mode.to_owned(),
        host_os: std::env::consts::OS,
        host_arch: std::env::consts::ARCH,
        host_cpus: thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        notice_window_ms: cfg.notice_window_ms,
        total_jobs: cfg.jobs,
        graceful_moves: stats.graceful_moves,
        graceful_stops: stats.graceful_stops,
        graceful_terminates: stats.graceful_terminates,
        hard_kills: stats.hard_kills,
        unaccounted_jobs: stats.unaccounted_jobs,
        p50_ms: percentile(&stats.per_job_ms, 50.0),
        p95_ms: percentile(&stats.per_job_ms, 95.0),
        p99_ms: percentile(&stats.per_job_ms, 99.0),
        max_ms: stats.per_job_ms.last().copied().unwrap_or(0.0),
        total_drain_ms: stats.total_drain_ms,
        pending_reason: None,
        gpu_drain: None,
    })
}

fn send_worker_frame(
    stream: &mut TcpStream,
    version: u16,
    correlation_id: u64,
    msg: &WorkerMessage,
) -> Result<(), String> {
    let encoded = msg
        .encode_frame_with_version(version, correlation_id)
        .map_err(|e| format!("encode worker frame: {e}"))?;
    stream
        .write_all(&encoded)
        .map_err(|e| format!("write worker frame: {e}"))
}

fn read_exact_until(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<bool, String> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err("worker closed control-plane TCP connection".to_owned()),
            Ok(n) => filled += n,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                if stop.load(Ordering::Acquire) {
                    return Err("mock control-plane cancelled while reading".to_owned());
                }
                if Instant::now() >= deadline {
                    if filled == 0 {
                        return Ok(false);
                    }
                    return Err("timed out mid-frame while reading from worker".to_owned());
                }
            }
            Err(e) => return Err(format!("read worker frame failed: {e}")),
        }
    }
    Ok(true)
}

fn read_worker_frame_until(
    stream: &mut TcpStream,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Option<(FrameHeader, WorkerMessage)>, String> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    if !read_exact_until(stream, &mut hdr_buf, deadline, stop)? {
        return Ok(None);
    }
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| format!("decode frame header: {e}"))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        if !read_exact_until(stream, &mut payload, deadline, stop)? {
            return Err("timed out waiting for frame payload".to_owned());
        }
        full.extend_from_slice(&payload);
    }
    let decoded =
        WorkerMessage::decode_frame(&full).map_err(|e| format!("decode worker frame: {e}"))?;
    Ok(Some(decoded))
}

fn handle_housekeeping_frame(
    stream: &mut TcpStream,
    version: u16,
    hdr: FrameHeader,
    msg: &WorkerMessage,
) -> Result<bool, String> {
    match msg {
        WorkerMessage::TelemetryBatch(_) => Ok(true),
        WorkerMessage::LeaseRenewRequest(req) => {
            let reply = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 1,
                lease_term: req.current_lease_term,
                lease_duration_ms: 60_000,
                fence_margin_ms: 10_000,
                accepted: true,
            });
            send_worker_frame(stream, version, hdr.correlation_id, &reply)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn run_mock_drain_cp(
    listener: TcpListener,
    cfg: &DrainConfig,
    spec_blob: BlobId,
    stop: &AtomicBool,
) -> Result<LiveDrainStats, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking on mock listener failed: {e}"))?;
    let accept_deadline = Instant::now() + Duration::from_secs(10);
    let mut accept_polls = 0u32;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if stop.load(Ordering::Acquire) {
                    return Err("mock control-plane cancelled before accept".to_owned());
                }
                if Instant::now() >= accept_deadline {
                    return Err("timed out waiting for worker TCP connection".to_owned());
                }
                accept_polls = accept_polls.saturating_add(1);
                if accept_polls <= 20 {
                    thread::yield_now();
                } else if accept_polls <= 60 {
                    thread::sleep(Duration::from_micros(50));
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Err(e) => return Err(format!("accept worker failed: {e}")),
        }
    };

    stream
        .set_nonblocking(false)
        .map_err(|e| format!("set_nonblocking(false) failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    // 1. Handshake: JoinRequest -> JoinResponse.
    let join_deadline = Instant::now() + Duration::from_secs(10);
    let (join_hdr, join_msg) = read_worker_frame_until(&mut stream, join_deadline, stop)?
        .ok_or_else(|| "timed out waiting for JoinRequest".to_owned())?;
    let negotiated = match join_msg {
        WorkerMessage::JoinRequest(req) => {
            negotiate_protocol_version(req.min_protocol_version, req.max_protocol_version)
                .ok_or_else(|| "no compatible protocol version in JoinRequest".to_owned())?
        }
        other => return Err(format!("expected JoinRequest, got {other:?}")),
    };
    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: negotiated,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 60_000,
        fence_margin_ms: 10_000,
        tunnel_key: [0x11; 32],
        telemetry_interval_ms: 5_000,
    });
    send_worker_frame(&mut stream, negotiated, join_hdr.correlation_id, &join_resp)?;

    // 2. Spawn `cfg.jobs` active jobs and wait for every job to be admitted and ready.
    let spawn_deadline_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .saturating_add(300_000);
    let mut job_ids = Vec::with_capacity(cfg.jobs);
    let mut batch_items = Vec::with_capacity(cfg.jobs);
    for idx in 0..cfg.jobs {
        let job_id = JobId::new(0, (idx + 1) as u64);
        job_ids.push(job_id);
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
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: spawn_deadline_unix_ms,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
        });
    }
    send_worker_frame(
        &mut stream,
        negotiated,
        2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: batch_items,
        }),
    )?;

    let mut admitted: HashSet<JobId> = HashSet::with_capacity(cfg.jobs);
    let mut ready: HashSet<JobId> = HashSet::with_capacity(cfg.jobs);
    let spawn_deadline = Instant::now() + Duration::from_secs(30);
    while admitted.len() < cfg.jobs || ready.len() < cfg.jobs {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, spawn_deadline, stop)? else {
            return Err(format!(
                "timed out waiting for jobs to become ready (admitted={}/{}, ready={}/{})",
                admitted.len(),
                cfg.jobs,
                ready.len(),
                cfg.jobs
            ));
        };
        if handle_housekeeping_frame(&mut stream, negotiated, hdr, &msg)? {
            continue;
        }
        match msg {
            WorkerMessage::SpawnAdmitReply(reply) => match reply.decision {
                AdmitDecision::Admitted => {
                    admitted.insert(reply.job_id);
                }
                AdmitDecision::Refused(reason) => {
                    return Err(format!(
                        "job {:?} refused during setup: {reason:?}",
                        reply.job_id
                    ));
                }
            },
            WorkerMessage::SpawnReadyEvent(ev) => match ev.outcome {
                ReadyOutcome::Ready { .. } => {
                    ready.insert(ev.job_id);
                }
                ReadyOutcome::Failed { code, message } => {
                    return Err(format!(
                        "job {:?} failed to start (code={code}): {message}",
                        ev.job_id
                    ));
                }
            },
            WorkerMessage::ExitReport(report) => {
                return Err(format!(
                    "job {:?} exited prematurely before drain started (reason={:?}, code={})",
                    report.record.job_id, report.record.reason, report.record.exit_code
                ));
            }
            _ => {}
        }
    }

    // 3. Start drain timer: send DrainRequest and verify cordon acceptance.
    let drain_start = Instant::now();
    let drain_deadline = drain_start
        + Duration::from_millis(
            cfg.notice_window_ms
                .saturating_add(u64::from(cfg.grace_ms))
                .saturating_add(10_000)
                .max(20_000),
        );

    send_worker_frame(
        &mut stream,
        negotiated,
        3,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: cfg.notice_window_ms,
        }),
    )?;
    loop {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, drain_deadline, stop)? else {
            return Err("timed out waiting for DrainResponse".to_owned());
        };
        if handle_housekeeping_frame(&mut stream, negotiated, hdr, &msg)? {
            continue;
        }
        if let WorkerMessage::DrainResponse(resp) = msg {
            if !resp.accepted {
                return Err(format!("worker rejected DrainRequest: {resp:?}"));
            }
            break;
        }
    }

    // 4. Post-cordon probe: a new SpawnBatch MUST be refused with RefusalReason::Draining.
    let probe_job_id = JobId::new(0, (cfg.jobs + 1) as u64);
    let mut probe_req_id = [0u8; 16];
    probe_req_id[..8].copy_from_slice(&((cfg.jobs + 1) as u64).to_le_bytes());
    send_worker_frame(
        &mut stream,
        negotiated,
        4,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![SpawnItem {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                request_id: probe_req_id,
                job_id: probe_job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                source: SpawnSource::ColdBoot { spec: spec_blob },
                mode: SpawnMode::Resume,
                runtime: JobRuntime::Rvisor,
                limits: JobLimits {
                    cpu_millis: 100,
                    memory_mib: 64,
                },
                deadline_unix_ms: spawn_deadline_unix_ms,
                tenant_id: 0,
                environment_id: 0,
                mesh_ids: [0; 4],
            }],
        }),
    )?;
    loop {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, drain_deadline, stop)? else {
            return Err("timed out waiting for post-cordon SpawnAdmitReply".to_owned());
        };
        if handle_housekeeping_frame(&mut stream, negotiated, hdr, &msg)? {
            continue;
        }
        if let WorkerMessage::SpawnAdmitReply(reply) = msg
            && reply.job_id == probe_job_id
        {
            match reply.decision {
                AdmitDecision::Refused(RefusalReason::Draining) => break,
                other => {
                    return Err(format!(
                        "cordon probe expected RefusalReason::Draining, got {other:?}"
                    ));
                }
            }
        }
    }

    // 5. Terminate all active jobs and collect every ExitReport (acking immediately).
    struct DrainCollector {
        remaining: HashSet<JobId>,
        per_job_ms: Vec<f64>,
        graceful_moves: usize,
        graceful_stops: usize,
        graceful_terminates: usize,
        hard_kills: usize,
        drain_start: Instant,
        negotiated: u16,
    }

    impl DrainCollector {
        fn handle_frame(
            &mut self,
            stream: &mut TcpStream,
            hdr: FrameHeader,
            msg: WorkerMessage,
        ) -> Result<(), String> {
            if handle_housekeeping_frame(stream, self.negotiated, hdr, &msg)? {
                return Ok(());
            }
            if let WorkerMessage::ExitReport(report) = msg {
                let ack = WorkerMessage::ExitAck {
                    job_id: report.record.job_id,
                    attempt: report.record.attempt,
                    epoch: report.record.epoch,
                };
                send_worker_frame(stream, self.negotiated, hdr.correlation_id, &ack)?;
                if self.remaining.remove(&report.record.job_id) {
                    self.per_job_ms
                        .push(self.drain_start.elapsed().as_secs_f64() * 1000.0);
                    match report.record.reason {
                        ExitReason::Moved => self.graceful_moves += 1,
                        ExitReason::Exited => self.graceful_terminates += 1,
                        ExitReason::Signaled => {
                            if report.record.exit_code == 9 {
                                self.hard_kills += 1;
                            } else {
                                self.graceful_terminates += 1;
                            }
                        }
                        ExitReason::Killed => self.hard_kills += 1,
                        ExitReason::Failed => {
                            // Left unaccounted so `is_complete()` truthfully flags runtime failures.
                        }
                    }
                }
            }
            Ok(())
        }
    }

    let mut collector = DrainCollector {
        remaining: job_ids.iter().copied().collect(),
        per_job_ms: Vec::with_capacity(cfg.jobs),
        graceful_moves: 0,
        graceful_stops: 0,
        graceful_terminates: 0,
        hard_kills: 0,
        drain_start,
        negotiated,
    };
    let mut next_corr = 100u64;

    // Send TerminateRequests in chunks of 64 to keep socket buffers bounded even for large `--jobs`.
    for chunk in job_ids.chunks(64) {
        let mut buf = Vec::with_capacity(chunk.len() * 64);
        for &job_id in chunk {
            let msg = WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch: PlacementEpoch(1),
                grace_ms: cfg.grace_ms,
            });
            let encoded = msg
                .encode_frame_with_version(negotiated, next_corr)
                .map_err(|e| format!("encode TerminateRequest: {e}"))?;
            next_corr += 1;
            buf.extend_from_slice(&encoded);
        }
        stream
            .write_all(&buf)
            .map_err(|e| format!("write TerminateRequest batch: {e}"))?;

        // Drain any replies already buffered on the socket before writing the next chunk.
        if job_ids.len() > 64 {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(1)));
            let poll_end = Instant::now() + Duration::from_millis(2);
            while !collector.remaining.is_empty()
                && let Some((hdr, msg)) = read_worker_frame_until(&mut stream, poll_end, stop)?
            {
                collector.handle_frame(&mut stream, hdr, msg)?;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        }
    }

    while !collector.remaining.is_empty() {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, drain_deadline, stop)? else {
            break;
        };
        collector.handle_frame(&mut stream, hdr, msg)?;
    }

    let total_drain_ms = drain_start.elapsed().as_secs_f64() * 1000.0;
    let accounted = collector.graceful_moves
        + collector.graceful_stops
        + collector.graceful_terminates
        + collector.hard_kills;
    let unaccounted_jobs = cfg
        .jobs
        .saturating_sub(accounted)
        .max(collector.remaining.len());

    Ok(LiveDrainStats {
        graceful_moves: collector.graceful_moves,
        graceful_stops: collector.graceful_stops,
        graceful_terminates: collector.graceful_terminates,
        hard_kills: collector.hard_kills,
        unaccounted_jobs,
        per_job_ms: collector.per_job_ms,
        total_drain_ms,
    })
}

pub(crate) fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((pct / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub(crate) fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
    }
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("bench");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("failed to write `{}`: {e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to rename `{}`: {e}", path.display()));
    }
    Ok(())
}

/// Extract the brace-balanced JSON object `{...}` immediately following `key`
/// (e.g. `"\"native\":"`), respecting JSON string literals and backslash escapes.
/// Ensures baseline comparisons stay strictly scoped within the target object and
/// never bleed into sibling columns or fields.
pub(crate) fn extract_json_object<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    let idx = raw.find(key)?;
    let after_key = &raw[idx + key.len()..];
    let trimmed = after_key.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escape = false;
    for (pos, &b) in bytes.iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&trimmed[..=pos]);
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn extract_json_f64(raw: &str, key: &str) -> Option<f64> {
    let idx = raw.find(key)?;
    let rest = raw[idx + key.len()..].trim_start();
    let end = rest
        .find(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+' | 'e' | 'E'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f64>().ok()
}

pub(crate) fn extract_json_u64(raw: &str, key: &str) -> Option<u64> {
    let idx = raw.find(key)?;
    let rest = raw[idx + key.len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u64>().ok()
}

pub(crate) fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}
