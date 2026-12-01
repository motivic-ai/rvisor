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

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};

use crate::runtime::{
    ProbeArtifact, RuntimeBenchConfig, prepare_probe_binary, probe_runsc_version,
    resolve_runsc_bin, runsc_checkpoint_restore_samples,
};

const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const TARGET_MS: f64 = 200.0;
const TRACE_ENV: &str = "RVISOR_STAGE_TRACE";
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
    let tmp = TempDir::new("rvisor-create-bench")?;
    let probe = match prepare_probe_binary(&RuntimeBenchConfig::default(), &tmp.0)? {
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
        let trial = run_trial(cfg, &bins, &probe, runsc, &tmp.0, t)?;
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

const ROW_CLONE: &str = "rvisor plane: clone from manifest (create returned, ready)";
const ROW_STOP: &str = "rvisor plane: stop snapshot (returned, sandbox exited)";
const ROW_RESUME: &str = "rvisor plane: resume from manifest (create returned, ready)";
const ROW_CKPT: &str = "runsc checkpoint (container stopped)";
const ROW_RESTORE: &str = "runsc restore --detach (running)";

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

/// Clone creates, stop round trips (ms), resume round trips (ms).
type PlaneSnapshot = (Vec<CreateSample>, Vec<f64>, Vec<f64>);

/// Fork-snapshot a parked template once and clone it `creates` times (each clone terminated
/// once ready); then stop-snapshot and resume one job `creates` times. Returns the clone
/// creates, the stop round trips and the resume round trips.
fn run_plane_snapshot(
    cfg: &CreateBenchConfig,
    bins: &BinDir,
    probe: &Path,
    dir: &Path,
) -> Result<PlaneSnapshot, String> {
    let mut plane = Plane::start(bins, dir, 0, &cfg.platform)?;
    let store = LocalDirStore::open(dir.join("blobs")).map_err(|e| e.to_string())?;
    let elf = fs::read(probe).map_err(|e| e.to_string())?;
    let (image, _) = store.put_data(&elf).map_err(|e| e.to_string())?;
    let spec = ColdBootSpec {
        image,
        argv: vec![
            "probe".into(),
            "snapshot".into(),
            SNAP_PAGES.to_string(),
            SNAP_NAPS.to_string(),
        ],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (spec_blob, _) = store.put_cold_boot_spec(&spec).map_err(|e| e.to_string())?;
    let cold = format!(
        "spec_digest={}\nimage_digest={}\nwait_ready=true\n",
        hex_encode(&spec_blob.digest),
        hex_encode(&image.digest)
    );
    let run = |plane: &mut Plane| -> Result<_, String> {
        let template = plane.start_parked(&cold)?;
        let (manifest, _) = plane.snapshot(&template, "fork")?;
        let mut clones = Vec::with_capacity(cfg.creates);
        for i in 0..cfg.warmup + cfg.creates {
            let body = format!(
                "request_id={}\nmode=clone\nmanifest_digest={manifest}\nwait_ready=true\n",
                next_request_id()
            );
            let sample = plane.post_ready(&body, false, false)?;
            plane.terminate(&sample.job)?;
            if i >= cfg.warmup {
                clones.push(sample);
            }
        }
        plane.terminate(&template)?;

        let job = plane.start_parked(&cold)?;
        let (mut stop, mut resume) = (Vec::new(), Vec::new());
        for i in 0..cfg.warmup + cfg.creates {
            let (manifest, stop_ms) = plane.snapshot(&job, "stop")?;
            let body = format!(
                "request_id={}\nmode=resume\njob_id={job}\nmanifest_digest={manifest}\nwait_ready=true\n",
                next_request_id()
            );
            let sample = plane.post_ready(&body, false, false)?;
            if i >= cfg.warmup {
                stop.push(stop_ms);
                resume.push(sample.create_ms);
            }
        }
        plane.terminate(&job)?;
        Ok((clones, stop, resume))
    };
    let (mut clones, stop, resume) =
        run(&mut plane).map_err(|e| format!("{e}{}", plane.diagnostics()))?;
    let traces = plane.traces();
    for s in &mut clones {
        for (stage, _) in &STAGES[..CREATE_STAGES] {
            if let Some(&ns) = traces.get(&((*stage).to_owned(), s.job.clone())) {
                s.stages_ns.insert(stage, ns);
            } else if !s.stages_ns.contains_key(stage) {
                return Err(format!("stage trace `{stage}` missing for clone {}", s.job));
            }
        }
    }
    Ok((clones, stop, resume))
}

fn run_proc_samples<F: Fn() -> Command>(
    n: usize,
    warmup: usize,
    stderr_path: &Path,
    make: F,
) -> Result<Vec<ProcSample>, String> {
    let mut samples = Vec::with_capacity(n);
    for i in 0..warmup + n {
        let s = time_proc(make(), stderr_path)?;
        if i >= warmup {
            samples.push(s);
        }
    }
    Ok(samples)
}

fn time_proc(mut cmd: Command, stderr_path: &Path) -> Result<ProcSample, String> {
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(reader).read_line(&mut line);
        let _ = tx.send((line, Instant::now()));
    });
    let stderr = File::create(stderr_path).map_err(|e| e.to_string())?;
    cmd.stdin(Stdio::null()).stdout(writer).stderr(stderr);
    let start = Instant::now();
    let mut child = ChildGuard(Some(cmd.spawn().map_err(|e| format!("spawn: {e}"))?));
    drop(cmd);
    let deadline = start + STEP_TIMEOUT;
    let status = loop {
        if let Some(st) = child.inner().try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if Instant::now() >= deadline {
            return Err("process timed out".into());
        }
        thread::sleep(Duration::from_micros(50));
    };
    let exit_ms = ms(start.elapsed());
    child.0 = None;
    if !status.success() {
        let err = fs::read_to_string(stderr_path).unwrap_or_default();
        return Err(format!("exited with {status}: {}", err.trim()));
    }
    let (line, at) = rx
        .recv_timeout(STEP_TIMEOUT)
        .map_err(|_| "no stdout line".to_owned())?;
    if line.trim() != "hello" {
        return Err(format!("unexpected stdout {line:?}"));
    }
    Ok(ProcSample {
        first_output_ms: ms(at.duration_since(start)),
        exit_ms,
    })
}

struct Plane {
    _sched: ChildGuard,
    api: ChildGuard,
    worker: ChildGuard,
    api_addr: SocketAddr,
    output: Receiver<(String, u64)>,
    dir: PathBuf,
}

impl Plane {
    fn start(bins: &BinDir, dir: &Path, pool: usize, platform: &str) -> Result<Self, String> {
        for d in ["sched", "api", "blobs", "journal"] {
            fs::create_dir_all(dir.join(d)).map_err(|e| e.to_string())?;
        }
        let sched_addr_file = dir.join("sched.addr");
        let mut sched = Command::new(&bins.scheduler);
        sched
            .env(TRACE_ENV, dir.join("sched.trace"))
            .args(["--listen", "127.0.0.1:0", "--state-dir"])
            .arg(dir.join("sched"))
            .arg("--addr-file")
            .arg(&sched_addr_file);
        let sched = spawn_logged(&mut sched, &dir.join("sched.stderr"), Stdio::null())?;
        let sched_addr = wait_addr_file(&sched_addr_file)?;

        let api_addr_file = dir.join("api.addr");
        let mut api = Command::new(&bins.api);
        api.env(TRACE_ENV, dir.join("api.trace"))
            .args(["--listen", "127.0.0.1:0", "--scheduler"])
            .arg(sched_addr.to_string())
            .arg("--state-dir")
            .arg(dir.join("api"))
            .arg("--addr-file")
            .arg(&api_addr_file);
        let api = spawn_logged(&mut api, &dir.join("api.stderr"), Stdio::null())?;
        let api_addr = wait_addr_file(&api_addr_file)?;

        let mut worker = Command::new(&bins.worker);
        worker
            .env(TRACE_ENV, dir.join("worker.trace"))
            .env("RVISOR_PLATFORM", platform)
            .arg("--control-plane")
            .arg(sched_addr.to_string())
            .args(["--listen", "127.0.0.1:0", "--blob-dir"])
            .arg(dir.join("blobs"))
            .arg("--journal-dir")
            .arg(dir.join("journal"))
            .arg("--warden-bin")
            .arg(&bins.warden)
            .arg("--warden-pool-size")
            .arg(pool.to_string())
            .arg("--inherit-warden-stdout");
        let mut worker = spawn_logged(&mut worker, &dir.join("worker.stderr"), Stdio::piped())?;
        let stdout = worker.inner().stdout.take().expect("piped stdout");
        let (tx, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send((line, realtime_ns())).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            _sched: sched,
            api,
            worker,
            api_addr,
            output,
            dir: dir.to_path_buf(),
        })
    }

    fn diagnostics(&self) -> String {
        let mut out = String::new();
        for name in ["sched", "api", "worker"] {
            let text =
                fs::read_to_string(self.dir.join(format!("{name}.stderr"))).unwrap_or_default();
            let tail: Vec<&str> = text.lines().rev().take(5).collect();
            if !tail.is_empty() {
                let _ = write!(
                    out,
                    " [{name} stderr: {}]",
                    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
                );
            }
        }
        out
    }

    /// `POST /v1/sandboxes` with `wait_ready=true`; the sandbox must come back running, or,
    /// for a guest that exits on its own (`exited_ok`), already exited.
    fn post_ready(
        &mut self,
        body: &str,
        join_grace: bool,
        exited_ok: bool,
    ) -> Result<CreateSample, String> {
        let deadline = Instant::now() + STEP_TIMEOUT;
        let (t0, rt0, resp) = loop {
            self.api.check_alive("rvisor-infra-api")?;
            self.worker.check_alive("rvisor-worker")?;
            let (t0, rt0) = (Instant::now(), realtime_ns());
            let (status, resp) = http(self.api_addr, "POST", "/v1/sandboxes", body)?;
            if status == 200 || status == 201 {
                break (t0, rt0, resp);
            }
            if !(join_grace && status == 503 && Instant::now() < deadline) {
                return Err(format!("create failed ({status}): {}", resp.trim()));
            }
            thread::sleep(Duration::from_millis(20));
        };
        let create_ms = ms(t0.elapsed());
        let returned_ns = realtime_ns();
        let kv = |key: &str| {
            resp.lines()
                .find_map(|l| l.strip_prefix(key))
                .map(|v| v.trim().to_owned())
        };
        let job = kv("job_id=").ok_or_else(|| format!("no job_id in {resp:?}"))?;
        let state = kv("state=");
        if !(state.as_deref() == Some("running") || exited_ok && state.as_deref() == Some("exited"))
        {
            return Err(format!("create did not return running: {}", resp.trim()));
        }
        let mut stages_ns = HashMap::new();
        stages_ns.insert("post", rt0);
        stages_ns.insert("create_returned", returned_ns);
        Ok(CreateSample {
            create_ms,
            stages_ns,
            job,
            pool_hit: false,
        })
    }

    fn create(&mut self, body: &str, join_grace: bool) -> Result<CreateSample, String> {
        while self.output.try_recv().is_ok() {}
        let mut sample = self.post_ready(body, join_grace, true)?;
        let job = sample.job.clone();
        let deadline = Instant::now() + STEP_TIMEOUT;
        let output_ns = loop {
            let (line, at) = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| format!("no guest output for job {job}"))?;
            if line.trim() == "hello" {
                break at;
            }
        };

        let path = format!("/v1/sandboxes/{job}");
        let deadline = Instant::now() + STEP_TIMEOUT;
        let exit_ns = loop {
            let (status, resp) = http(self.api_addr, "GET", &path, "")?;
            if status == 200
                && let Some(code) = resp.lines().find_map(|l| l.strip_prefix("exit_code="))
            {
                if code.trim() != "0" {
                    return Err(format!("job {job} exited with {}", code.trim()));
                }
                break realtime_ns();
            }
            if Instant::now() >= deadline {
                return Err(format!("job {job} exit not observed"));
            }
            thread::sleep(Duration::from_millis(1));
        };

        sample.stages_ns.insert("first_output", output_ns);
        sample.stages_ns.insert("exit_observed", exit_ns);
        Ok(sample)
    }

    /// Cold-boot the parked snapshot guest and wait for its `ready` line.
    fn start_parked(&mut self, body: &str) -> Result<String, String> {
        let job = self
            .post_ready(
                &format!("request_id={}\n{body}", next_request_id()),
                true,
                false,
            )?
            .job;
        loop {
            let (line, _) = self
                .output
                .recv_timeout(STEP_TIMEOUT)
                .map_err(|_| format!("no ready line from job {job}"))?;
            if line.starts_with("ready pages=") {
                return Ok(job);
            }
        }
    }

    /// `POST /v1/sandboxes/<job>/snapshot`; returns the manifest digest and the round trip.
    fn snapshot(&mut self, job: &str, mode: &str) -> Result<(String, f64), String> {
        self.worker.check_alive("rvisor-worker")?;
        let t0 = Instant::now();
        let (status, resp) = http(
            self.api_addr,
            "POST",
            &format!("/v1/sandboxes/{job}/snapshot"),
            &format!("mode={mode}\n"),
        )?;
        let elapsed = ms(t0.elapsed());
        if status != 200 {
            return Err(format!(
                "{mode} snapshot of {job} failed ({status}): {}",
                resp.trim()
            ));
        }
        let digest = resp
            .lines()
            .find_map(|l| l.strip_prefix("manifest_digest="))
            .ok_or_else(|| format!("no manifest_digest in {resp:?}"))?;
        Ok((digest.trim().to_owned(), elapsed))
    }

    /// Terminate a sandbox that must still be running (the worker delivered the kill).
    fn terminate(&mut self, job: &str) -> Result<(), String> {
        let (status, resp) = http(
            self.api_addr,
            "POST",
            &format!("/v1/sandboxes/{job}/terminate"),
            "grace_ms=0\n",
        )?;
        if status != 200 || !resp.lines().any(|l| l.trim() == "status=delivered") {
            return Err(format!(
                "terminate {job} failed ({status}): {}",
                resp.trim()
            ));
        }
        Ok(())
    }

    fn traces(&self) -> HashMap<(String, String), u64> {
        let mut out = HashMap::new();
        for name in ["sched", "api", "worker"] {
            let text =
                fs::read_to_string(self.dir.join(format!("{name}.trace"))).unwrap_or_default();
            for line in text.lines() {
                let mut it = line.split_whitespace();
                if let (Some(stage), Some(job), Some(ns)) = (it.next(), it.next(), it.next())
                    && let Ok(ns) = ns.parse::<u64>()
                {
                    out.entry((stage.to_owned(), job.to_owned())).or_insert(ns);
                }
            }
        }
        out
    }
}

fn run_plane_samples(
    cfg: &CreateBenchConfig,
    bins: &BinDir,
    probe: &Path,
    dir: &Path,
    pool: usize,
) -> Result<Vec<CreateSample>, String> {
    let mut plane = Plane::start(bins, dir, pool, &cfg.platform)?;
    let store = LocalDirStore::open(dir.join("blobs")).map_err(|e| e.to_string())?;
    let elf = fs::read(probe).map_err(|e| e.to_string())?;
    let (image, _) = store.put_data(&elf).map_err(|e| e.to_string())?;
    let spec = ColdBootSpec {
        image,
        argv: vec!["probe".into(), "hello".into()],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (spec_blob, _) = store.put_cold_boot_spec(&spec).map_err(|e| e.to_string())?;
    let digests = format!(
        "spec_digest={}\nimage_digest={}\nwait_ready=true\n",
        hex_encode(&spec_blob.digest),
        hex_encode(&image.digest)
    );

    // Create 0 also waits out the worker's join (503s), so it is always discarded.
    let mut samples = Vec::with_capacity(cfg.creates);
    for i in 0..1 + cfg.warmup + cfg.creates {
        let body = format!("request_id={}\n{digests}", next_request_id());
        let sample = plane
            .create(&body, i == 0)
            .map_err(|e| format!("{e}{}", plane.diagnostics()))?;
        if i > cfg.warmup {
            samples.push(sample);
        }
    }
    let traces = plane.traces();
    let mut missing = BTreeSet::new();
    for s in &mut samples {
        s.pool_hit = traces.contains_key(&("pool_hit".to_owned(), s.job.clone()));
        for (stage, _) in STAGES {
            if let Some(&ns) = traces.get(&((*stage).to_owned(), s.job.clone())) {
                s.stages_ns.insert(stage, ns);
            } else if !s.stages_ns.contains_key(stage) {
                missing.insert(*stage);
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "stage trace missing {missing:?} (binaries without {TRACE_ENV} support?)"
        ));
    }
    Ok(samples)
}

fn format_trial(n: usize, cfg: &CreateBenchConfig, trial: &Trial) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n--- trial {n} (realtime-vs-monotonic drift over trial: {:+.1} us) ---",
        trial.clock_drift_us
    );
    let _ = writeln!(
        out,
        "| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |"
    );
    let _ = writeln!(out, "|---|---|---|---|");
    for (label, col) in &trial.columns {
        match col {
            Column::Proc(Ok(s)) => {
                let first: Vec<f64> = s.iter().map(|x| x.first_output_ms).collect();
                let exit: Vec<f64> = s.iter().map(|x| x.exit_ms).collect();
                let _ = writeln!(
                    out,
                    "| {label} | (no create step) | {} | {} (process exit) |",
                    p50_p99(&first),
                    p50_p99(&exit)
                );
            }
            Column::Plane(Ok(s)) => {
                let create: Vec<f64> = s.iter().map(|x| x.create_ms).collect();
                let first = offsets_ms(s, "first_output");
                let exit = offsets_ms(s, "exit_committed");
                let _ = writeln!(
                    out,
                    "| {label} | {} | {} | {} (exit committed) |",
                    p50_p99(&create),
                    p50_p99(&first),
                    p50_p99(&exit)
                );
            }
            Column::Proc(Err(e)) | Column::Plane(Err(e)) => {
                let _ = writeln!(out, "| {label} | (not measured: {e}) | | |");
            }
        }
    }
    for (label, col) in &trial.columns {
        let Column::Plane(Ok(s)) = col else { continue };
        let create: Vec<f64> = s.iter().map(|x| x.create_ms).collect();
        let p99 = percentile(&create, 99);
        let _ = writeln!(
            out,
            "\n{label}: create p99 {p99:.2} ms vs {TARGET_MS:.0} ms target -> {} (n={}, pool hits {}/{})",
            if p99 <= TARGET_MS { "within" } else { "over" },
            cfg.creates,
            s.iter().filter(|x| x.pool_hit).count(),
            s.len()
        );
        let _ = writeln!(
            out,
            "| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |"
        );
        let _ = writeln!(out, "|---|---|---|---|");
        for (stage, from) in STAGES {
            let deltas: Vec<f64> = s
                .iter()
                .filter_map(|x| {
                    let a = *x.stages_ns.get(stage)?;
                    let b = *x.stages_ns.get(from)?;
                    Some((a as f64 - b as f64) / 1e6)
                })
                .collect();
            let _ = writeln!(
                out,
                "| {stage} | {from} | {} | {} |",
                p50_p99(&deltas),
                p50_p99(&offsets_ms(s, stage))
            );
        }
    }
    out.push_str(&format_snapshot(cfg, &trial.snapshot));
    out
}

fn format_snapshot(cfg: &CreateBenchConfig, snap: &Snapshot) -> String {
    let mut out = String::new();
    if snap.rows.is_empty() {
        return out;
    }
    let _ = writeln!(
        out,
        "\nsnapshot rows: guest `probe snapshot {SNAP_PAGES} {SNAP_NAPS}` ({} KiB touched, then parked); \
         rvisor: one fork snapshot of a template, {n} clones (each terminated once ready), then {n} \
         stop+resume cycles of one job, cold wardens; runsc: {} checkpoint+restore cycles, rootless under unshare -Urm",
        SNAP_PAGES * 4,
        cfg.restores,
        n = cfg.creates,
    );
    let _ = writeln!(out, "| row | p50 / p99 ms | n |");
    let _ = writeln!(out, "|---|---|---|");
    for (label, row) in &snap.rows {
        match row {
            Ok(xs) => {
                let _ = writeln!(out, "| {label} | {} | {} |", p50_p99(xs), xs.len());
            }
            Err(e) => {
                let _ = writeln!(out, "| {label} | (not measured: {e}) | |");
            }
        }
    }
    if !snap.clones.is_empty() {
        let _ = writeln!(
            out,
            "\nclone stages\n| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |"
        );
        let _ = writeln!(out, "|---|---|---|---|");
        for (stage, from) in &STAGES[..CREATE_STAGES] {
            let deltas: Vec<f64> = snap
                .clones
                .iter()
                .filter_map(|x| {
                    let a = *x.stages_ns.get(stage)?;
                    let b = *x.stages_ns.get(from)?;
                    Some((a as f64 - b as f64) / 1e6)
                })
                .collect();
            let _ = writeln!(
                out,
                "| {stage} | {from} | {} | {} |",
                p50_p99(&deltas),
                p50_p99(&offsets_ms(&snap.clones, stage))
            );
        }
    }
    out
}

fn format_spread(trials: &[Trial]) -> String {
    let mut out = String::from("\n--- spread of p50 across trials (min .. max ms) ---\n");
    let Some(first) = trials.first() else {
        return out;
    };
    for (idx, (label, _)) in first.columns.iter().enumerate() {
        let mut vals: Vec<(f64, f64)> = Vec::new();
        for t in trials {
            match &t.columns[idx].1 {
                Column::Proc(Ok(s)) => {
                    let f: Vec<f64> = s.iter().map(|x| x.first_output_ms).collect();
                    let e: Vec<f64> = s.iter().map(|x| x.exit_ms).collect();
                    vals.push((percentile(&f, 50), percentile(&e, 50)));
                }
                Column::Plane(Ok(s)) => {
                    let c: Vec<f64> = s.iter().map(|x| x.create_ms).collect();
                    vals.push((
                        percentile(&c, 50),
                        percentile(&offsets_ms(s, "exit_committed"), 50),
                    ));
                }
                _ => {}
            }
        }
        if vals.is_empty() {
            let _ = writeln!(out, "{label}: not measured");
            continue;
        }
        let range = |f: fn(&(f64, f64)) -> f64| {
            let xs: Vec<f64> = vals.iter().map(f).filter(|x| x.is_finite()).collect();
            if xs.len() < vals.len() {
                return "not measured".to_owned();
            }
            let lo = xs.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            format!("{lo:.2} .. {hi:.2}")
        };
        let first_name = if matches!(first.columns[idx].1, Column::Plane(_)) {
            "create returned"
        } else {
            "first output"
        };
        let _ = writeln!(
            out,
            "{label}: {first_name} {} | exit {}",
            range(|v| v.0),
            range(|v| v.1)
        );
    }
    for (idx, (label, _)) in first.snapshot.rows.iter().enumerate() {
        let p50s: Vec<f64> = trials
            .iter()
            .filter_map(|t| t.snapshot.rows.get(idx)?.1.as_ref().ok())
            .map(|xs| percentile(xs, 50))
            .collect();
        if p50s.is_empty() {
            let _ = writeln!(out, "{label}: not measured");
            continue;
        }
        let lo = p50s.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = p50s.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let _ = writeln!(out, "{label}: {lo:.2} .. {hi:.2}");
    }
    out
}

fn offsets_ms(samples: &[CreateSample], stage: &str) -> Vec<f64> {
    samples
        .iter()
        .filter_map(|x| {
            let a = *x.stages_ns.get(stage)?;
            let b = *x.stages_ns.get("post")?;
            Some((a as f64 - b as f64) / 1e6)
        })
        .collect()
}

/// Nearest-rank percentile for an integer percent `p`.
fn percentile(xs: &[f64], p: usize) -> f64 {
    if xs.is_empty() {
        return f64::NAN;
    }
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    let rank = (p * v.len()).div_ceil(100);
    v[rank.clamp(1, v.len()) - 1]
}

fn p50_p99(xs: &[f64]) -> String {
    if xs.is_empty() {
        return "(no samples)".into();
    }
    format!("{:.2} / {:.2}", percentile(xs, 50), percentile(xs, 99))
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn realtime_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn next_request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = realtime_ns() ^ (u64::from(std::process::id()) << 32);
    format!("{:016x}{:016x}", splitmix64(seed), splitmix64(seed ^ n))
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> Result<(u16, String), String> {
    let mut s = TcpStream::connect_timeout(&addr, STEP_TIMEOUT).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(STEP_TIMEOUT));
    let _ = s.set_nodelay(true);
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("bad HTTP response {raw:?}"))?;
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    Ok((status, body))
}

fn wait_addr_file(path: &Path) -> Result<SocketAddr, String> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(addr) = text.trim().parse()
        {
            return Ok(addr);
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(format!("{} not written", path.display()))
}

fn spawn_logged(cmd: &mut Command, stderr: &Path, stdout: Stdio) -> Result<ChildGuard, String> {
    let err = File::create(stderr).map_err(|e| e.to_string())?;
    let child = cmd
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("spawn {:?}: {e}", cmd.get_program()))?;
    Ok(ChildGuard(Some(child)))
}

struct BinDir {
    scheduler: PathBuf,
    api: PathBuf,
    worker: PathBuf,
    warden: PathBuf,
}

impl BinDir {
    fn resolve(explicit: Option<&Path>) -> Result<Self, String> {
        let dir = match explicit {
            Some(d) => d.to_path_buf(),
            None => std::env::current_exe()
                .map_err(|e| e.to_string())?
                .parent()
                .ok_or("current_exe has no parent")?
                .to_path_buf(),
        };
        let get = |name: &str| {
            let p = dir.join(name);
            if p.is_file() {
                Ok(p)
            } else {
                Err(format!(
                    "{} missing (run via `cargo xtask bench create`, which builds it)",
                    p.display()
                ))
            }
        };
        Ok(Self {
            scheduler: get("rvisor-infra-scheduler")?,
            api: get("rvisor-infra-api")?,
            worker: get("rvisor-worker")?,
            warden: get("rvisor-warden")?,
        })
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Owns one spawned child; on drop SIGSTOPs it and every descendant found through
/// `/proc/<pid>/task/*/children` (never by name, each stopped before its children are
/// read, so nothing forks past the walk), then SIGKILLs them, checking start times
/// against pid reuse. A bench killed without unwinding (SIGTERM, SIGKILL) leaves the tree.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn inner(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already reaped")
    }

    fn check_alive(&mut self, label: &str) -> Result<(), String> {
        match self.0.as_mut().map(Child::try_wait) {
            Some(Ok(Some(status))) => Err(format!("{label} exited with {status}")),
            _ => Ok(()),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        signal(child.id(), "-STOP");
        let descendants = frozen_descendants(child.id());
        let _ = child.kill();
        for (pid, start) in descendants.into_iter().rev() {
            if proc_starttime(pid) == Some(start) {
                signal(pid, "-KILL");
            }
        }
        let _ = child.wait();
    }
}

fn proc_starttime(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = text.get(text.rfind(')')? + 2..)?;
    after.split_whitespace().nth(19)?.parse().ok()
}

fn signal(pid: u32, sig: &str) {
    let _ = Command::new("kill")
        .args([sig, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn frozen_descendants(root: u32) -> Vec<(u32, u64)> {
    let me = std::process::id();
    let mut seen = BTreeSet::new();
    let mut queue = vec![root];
    let mut out = Vec::new();
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(text) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in text
                .split_whitespace()
                .filter_map(|t| t.parse::<u32>().ok())
            {
                if child > 1
                    && child != root
                    && child != me
                    && seen.insert(child)
                    && let Some(start) = proc_starttime(child)
                {
                    signal(child, "-STOP");
                    out.push((child, start));
                    queue.push(child);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_is_nearest_rank() {
        let xs: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&xs, 50), 50.0);
        assert_eq!(percentile(&xs, 99), 99.0);
        assert_eq!(percentile(&xs, 7), 7.0);
        assert_eq!(percentile(&[3.0], 99), 3.0);
        assert!(percentile(&[], 50).is_nan());
    }

    #[test]
    fn request_ids_are_unique_32_hex() {
        let a = next_request_id();
        let b = next_request_id();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
