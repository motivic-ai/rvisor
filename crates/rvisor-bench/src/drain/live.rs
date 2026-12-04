use std::fs::{self, File};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm};

use crate::runtime::{ProbeArtifact, RuntimeBenchConfig, prepare_probe_binary};

use super::mock_cp::run_mock_drain_cp;
use super::{ChildGuard, DrainConfig, DrainReport, DrainWorkerKind, percentile};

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

pub(super) struct LiveDrainStats {
    pub(super) graceful_moves: usize,
    pub(super) graceful_stops: usize,
    pub(super) graceful_terminates: usize,
    pub(super) hard_kills: usize,
    pub(super) unaccounted_jobs: usize,
    pub(super) per_job_ms: Vec<f64>,
    pub(super) total_drain_ms: f64,
}

pub(super) fn run_live_drain(cfg: &DrainConfig) -> Result<DrainReport, String> {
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
