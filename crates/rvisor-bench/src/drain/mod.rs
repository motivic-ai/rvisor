//! Spot worker drain scoreboard (`spot.md`).
//!
//! Tracks the primary invariant — **completeness first, speed second**:
//! every active job on a draining reclaimable host must reach a terminal
//! disposition (`moved`, `stopped`, `terminated`, or `hard_killed`) with
//! `unaccounted_jobs == 0`, while reporting latency percentiles (`p50`/`p95`/`p99`/`max`)
//! against the configured notice window.

mod live;
mod mock_cp;
mod report;
mod sim;

use std::path::PathBuf;
use std::process::Child;
use std::thread;
use std::time::{Duration, Instant};

pub use report::{DrainReport, GpuDrainSummary};
pub(crate) use report::{
    escape_json, extract_json_f64, extract_json_object, extract_json_u64, percentile, write_atomic,
};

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
        sim::run_simulated_drain(cfg)
    } else {
        live::run_live_drain(cfg)
    }
}
