//! Control-plane harness for create and snapshot/clone/resume trials.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};

use super::process::{BinDir, ChildGuard, spawn_logged};
use super::{
    CREATE_STAGES, CreateBenchConfig, CreateSample, SNAP_NAPS, SNAP_PAGES, STAGES, STEP_TIMEOUT,
    ms, realtime_ns,
};

const TRACE_ENV: &str = "RVISOR_STAGE_TRACE";

/// Clone creates, stop round trips (ms), resume round trips (ms).
pub(super) type PlaneSnapshot = (Vec<CreateSample>, Vec<f64>, Vec<f64>);

/// Fork-snapshot a parked template once and clone it `creates` times (each clone terminated
/// once ready); then stop-snapshot and resume one job `creates` times. Returns the clone
/// creates, the stop round trips and the resume round trips.
pub(super) fn run_plane_snapshot(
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

pub(super) fn run_plane_samples(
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

pub(super) fn next_request_id() -> String {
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
