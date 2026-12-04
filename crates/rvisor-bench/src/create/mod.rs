//! End-to-end create latency scoreboard (M5 demo 2).
//!
//! Each trial runs the same static `probe hello` (writes `hello\n`, exits 0) under:
//! native Linux, gVisor `runsc do`, `rvisor-warden --run`, and through the real control
//! plane (`rvisor-infra-scheduler` + `rvisor-infra-api` + `rvisor-worker` + `rvisor-warden`)
//! with a cold warden and with the pre-started warden pool.
//!
//! Control-plane creates are sequential `POST /v1/sandboxes` with `wait_ready=true`.
//! Client-side totals use the bench's monotonic clock. The per-stage breakdown joins
//! `RVISOR_STAGE_TRACE` lines written by the control processes; those and the bench's
//! own stage stamps are `CLOCK_REALTIME` nanoseconds on one host, and each trial
//! reports how far realtime drifted from monotonic over the trial.

mod control_plane;
mod process;
mod report;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::runtime::{
    ProbeArtifact, RuntimeBenchConfig, prepare_probe_binary, probe_runsc_version,
    resolve_runsc_bin, runsc_checkpoint_restore_samples,
};

use self::control_plane::{run_plane_samples, run_plane_snapshot};
use self::process::{BinDir, new_temp_dir, run_proc_samples};
use self::report::{format_spread, format_trial};

const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// Guest for the snapshot rows: `probe snapshot <pages> <naps>` touches `pages` pages, prints
/// `ready`, then parks in 50 ms naps long enough to outlive a trial.
const SNAP_PAGES: usize = 1024;
const SNAP_NAPS: u64 = 1200;
/// Stages of a create up to its return; the clone row's breakdown.
const CREATE_STAGES: usize = 10;

/// `(stage, measured from)`; the first group chains, the rest name their origin.
const STAGES: &[(&str, &str)] = &[
    ("api_accept", "post"),
    ("create_committed", "api_accept"),
    ("sched_seen", "create_committed"),
    ("placed", "sched_seen"),
    ("pushed", "placed"),
    ("worker_recv", "pushed"),
    ("boot_sent", "worker_recv"),
    ("warden_ready", "boot_sent"),
    ("ready_committed", "warden_ready"),
    ("create_returned", "ready_committed"),
    ("first_output", "boot_sent"),
    ("warden_exited", "first_output"),
    ("exit_recorded", "warden_exited"),
    ("exit_sent", "exit_recorded"),
    ("exit_committed", "exit_sent"),
    ("exit_observed", "exit_committed"),
];

const ROW_CLONE: &str = "rvisor plane: clone from manifest (create returned, ready)";
const ROW_STOP: &str = "rvisor plane: stop snapshot (returned, sandbox exited)";
const ROW_RESUME: &str = "rvisor plane: resume from manifest (create returned, ready)";
const ROW_CKPT: &str = "runsc checkpoint (container stopped)";
const ROW_RESTORE: &str = "runsc restore --detach (running)";

#[derive(Clone, Debug)]
pub struct CreateBenchConfig {
    pub creates: usize,
    pub warmup: usize,
    pub trials: usize,
    /// Pre-started warden pool size for the pooled row (`0` skips the row).
    pub pool_size: usize,
    /// `RVISOR_PLATFORM` for every warden.
    pub platform: String,
    pub runsc_bin: Option<PathBuf>,
    pub runsc_platform: String,
    pub skip_runsc: bool,
    /// `runsc checkpoint` + `restore` cycles per trial beside the clone and resume rows.
    pub restores: usize,
    /// Skip the snapshot rows (clone, stop, resume, runsc checkpoint/restore).
    pub skip_snapshot: bool,
    /// Directory holding the scheduler, api, worker and warden binaries.
    pub bin_dir: Option<PathBuf>,
}

impl Default for CreateBenchConfig {
    fn default() -> Self {
        Self {
            creates: 100,
            warmup: 5,
            trials: 3,
            pool_size: 4,
            platform: if cfg!(target_arch = "x86_64") {
                "systrap"
            } else {
                "ptrace"
            }
            .to_owned(),
            runsc_bin: None,
            runsc_platform: "systrap".to_owned(),
            skip_runsc: false,
            restores: 100,
            skip_snapshot: false,
            bin_dir: None,
        }
    }
}

/// One timed process run: first stdout line and exit, in ms from spawn.
#[derive(Clone, Copy, Debug)]
struct ProcSample {
    first_output_ms: f64,
    exit_ms: f64,
}

/// One control-plane create: client totals (monotonic) and stage offsets (realtime).
#[derive(Clone, Debug, Default)]
struct CreateSample {
    create_ms: f64,
    stages_ns: HashMap<&'static str, u64>,
    job: String,
    pool_hit: bool,
}

enum Column {
    Proc(Result<Vec<ProcSample>, String>),
    Plane(Result<Vec<CreateSample>, String>),
}

struct Trial {
    columns: Vec<(String, Column)>,
    snapshot: Snapshot,
    clock_drift_us: f64,
}

/// Snapshot rows: per-row samples in ms, plus the clone creates for their stage breakdown.
#[derive(Default)]
struct Snapshot {
    rows: Vec<(&'static str, Result<Vec<f64>, String>)>,
    clones: Vec<CreateSample>,
}

pub fn run_create_scoreboard(cfg: &CreateBenchConfig) -> Result<String, String> {
    if cfg.creates == 0 || cfg.trials == 0 {
        return Err("--creates and --trials must be >= 1".into());
    }
    let bins = BinDir::resolve(cfg.bin_dir.as_deref())?;
    let tmp = new_temp_dir("rvisor-create-bench")?;
    let probe = match prepare_probe_binary(&RuntimeBenchConfig::default(), tmp.path())? {
        ProbeArtifact::FullStatic {
            path,
            freestanding: true,
        } => path,
        _ => return Err("needs the freestanding static probe (gcc/cc/clang on Linux)".into()),
    };
    let runsc = if cfg.skip_runsc {
        Err("skipped via --skip-runsc".to_owned())
    } else {
        resolve_runsc_bin(cfg.runsc_bin.as_deref()).ok_or_else(|| "runsc not found".to_owned())
    };
    let runsc_version = runsc
        .as_ref()
        .ok()
        .and_then(|p| probe_runsc_version(p))
        .unwrap_or_else(|| "unknown".into());

    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== rvisor end-to-end create scoreboard (M5 demo 2) ===\n\
         host: {}/{} ({} CPUs) | binary_version={} | guest: static freestanding probe `hello` (write + exit_group) | \
         creates={} warmup={} (+1 join create per plane) trials={} | rvisor RVISOR_PLATFORM={} | runsc {} --platform={} | pool_size={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        thread::available_parallelism().map_or(1, |n| n.get()),
        rvisor_protocol::BINARY_VERSION_TAG,
        cfg.creates,
        cfg.warmup,
        cfg.trials,
        cfg.platform,
        runsc_version,
        cfg.runsc_platform,
        cfg.pool_size,
    );

    let mut trials = Vec::new();
    for t in 0..cfg.trials {
        let runsc = runsc.as_deref().map_err(String::as_str);
        let trial = run_trial(cfg, &bins, &probe, runsc, tmp.path(), t)?;
        out.push_str(&format_trial(t + 1, cfg, &trial));
        trials.push(trial);
    }
    out.push_str(&format_spread(&trials));
    Ok(out)
}

fn run_trial(
    cfg: &CreateBenchConfig,
    bins: &BinDir,
    probe: &Path,
    runsc: Result<&Path, &str>,
    tmp: &Path,
    trial: usize,
) -> Result<Trial, String> {
    let (rt0, mono0) = (realtime_ns(), Instant::now());
    let n = cfg.creates;
    let mut columns = Vec::new();

    columns.push((
        "native".to_owned(),
        Column::Proc(run_proc_samples(
            n,
            cfg.warmup,
            &tmp.join("proc.stderr"),
            || {
                let mut c = Command::new(probe);
                c.arg("hello");
                c
            },
        )),
    ));

    let runsc_col = match runsc {
        Ok(bin) => {
            let root = tmp.join(format!("runsc-root-{trial}"));
            fs::create_dir_all(&root).map_err(|e| e.to_string())?;
            run_proc_samples(n, cfg.warmup, &tmp.join("proc.stderr"), || {
                let mut c = Command::new(bin);
                c.arg(format!("--root={}", root.display()))
                    .arg(format!("--platform={}", cfg.runsc_platform))
                    .args([
                        "--rootless",
                        "--ignore-cgroups",
                        "--network=none",
                        "do",
                        "-quiet",
                    ])
                    .arg(probe)
                    .arg("hello");
                c
            })
        }
        Err(reason) => Err(reason.to_owned()),
    };
    columns.push(("runsc".to_owned(), Column::Proc(runsc_col)));

    columns.push((
        "rvisor --run".to_owned(),
        Column::Proc(run_proc_samples(
            n,
            cfg.warmup,
            &tmp.join("proc.stderr"),
            || {
                let mut c = Command::new(&bins.warden);
                c.env("RVISOR_PLATFORM", &cfg.platform)
                    .arg("--run")
                    .arg(probe)
                    .args(["--", "hello"]);
                c
            },
        )),
    ));

    let mut pools = vec![0];
    if cfg.pool_size > 0 {
        pools.push(cfg.pool_size);
    }
    for pool in pools {
        let dir = tmp.join(format!("plane-{trial}-{pool}"));
        let label = if pool == 0 {
            "rvisor plane cold".to_owned()
        } else {
            format!("rvisor plane pool={pool}")
        };
        let res = run_plane_samples(cfg, bins, probe, &dir, pool);
        let _ = fs::remove_dir_all(&dir);
        columns.push((label, Column::Plane(res)));
    }

    let snapshot = if cfg.skip_snapshot {
        Snapshot::default()
    } else {
        let dir = tmp.join(format!("snap-{trial}"));
        let snap = run_snapshot_rows(cfg, bins, probe, runsc, &dir);
        let _ = fs::remove_dir_all(&dir);
        snap
    };

    let rt_elapsed = realtime_ns().saturating_sub(rt0) as f64;
    let mono_elapsed = mono0.elapsed().as_nanos() as f64;
    Ok(Trial {
        columns,
        snapshot,
        clock_drift_us: (rt_elapsed - mono_elapsed) / 1000.0,
    })
}

fn run_snapshot_rows(
    cfg: &CreateBenchConfig,
    bins: &BinDir,
    probe: &Path,
    runsc: Result<&Path, &str>,
    dir: &Path,
) -> Snapshot {
    let mut snap = Snapshot::default();
    match run_plane_snapshot(cfg, bins, probe, &dir.join("plane")) {
        Ok((clones, stop, resume)) => {
            snap.rows
                .push((ROW_CLONE, Ok(clones.iter().map(|c| c.create_ms).collect())));
            snap.rows.push((ROW_STOP, Ok(stop)));
            snap.rows.push((ROW_RESUME, Ok(resume)));
            snap.clones = clones;
        }
        Err(e) => {
            for row in [ROW_CLONE, ROW_STOP, ROW_RESUME] {
                snap.rows.push((row, Err(e.clone())));
            }
        }
    }
    let runsc = runsc.map_err(str::to_owned).and_then(|bin| {
        runsc_checkpoint_restore_samples(
            bin,
            &cfg.runsc_platform,
            probe,
            SNAP_PAGES,
            SNAP_NAPS,
            cfg.restores,
            &dir.join("runsc"),
        )
    });
    match runsc {
        Ok(s) => {
            snap.rows
                .push((ROW_CKPT, Ok(s.iter().map(|x| x.checkpoint_ms).collect())));
            snap.rows
                .push((ROW_RESTORE, Ok(s.iter().map(|x| x.restore_ms).collect())));
        }
        Err(e) => {
            snap.rows.push((ROW_CKPT, Err(e.clone())));
            snap.rows.push((ROW_RESTORE, Err(e)));
        }
    }
    snap
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn realtime_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}
