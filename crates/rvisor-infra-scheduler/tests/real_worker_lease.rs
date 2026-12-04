#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! The real `rvisor-infra-scheduler`, `rvisor-worker` and `rvisor-warden` binaries on a short
//! lease (issue 393): the worker keeps its lease while the scheduler answers renewals, and fences
//! itself on time once it stops answering.
//!
//! Skips when the sibling binaries or the `spinloop` fixture are missing, unless
//! `RVISOR_REQUIRE_REAL_WORKER=1` (set in CI) turns the skip into a failure.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_infra_log::{JobState, LogClient};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, Digest, HashAlgorithm,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION,
};

const LEASE_MS: u64 = 6_000;
const MARGIN_MS: u64 = 1_500;

/// The two stacks run one at a time so their spinning guests do not slow each other's renewals.
static SERIAL: Mutex<()> = Mutex::new(());

const FIXTURE_SUBDIR: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-linux-musl"
} else {
    "x86_64-linux-musl"
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-sched-lease-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Kills the child and every process it started (wardens outlive a killed worker).
struct ProcGuard(Child);

impl ProcGuard {
    fn spawn(cmd: &mut Command, log: &Path) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(log).expect("create log file"))
            .spawn()
            .expect("spawn child");
        Self(child)
    }

    fn signal(&self, sig: &str) {
        signal(self.0.id(), sig);
    }

    fn alive(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        let descendants = descendants(self.0.id());
        let _ = self.0.kill();
        let _ = self.0.wait();
        for pid in descendants {
            signal(pid, "-KILL");
        }
    }
}

fn signal(pid: u32, sig: &str) {
    let _ = Command::new("kill")
        .args([sig, &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

fn descendants(root: u32) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let text = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            for child in text.split_whitespace().filter_map(|t| t.parse().ok()) {
                if out.insert(child) {
                    queue.push(child);
                }
            }
        }
    }
    out
}

fn is_alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'))
    })
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `(rvisor-worker, rvisor-warden, spinloop)`, or `None` (skip) when any is missing.
fn prerequisites() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let bin_dir = Path::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler")).parent()?;
    let worker = bin_dir.join("rvisor-worker");
    let warden = bin_dir.join("rvisor-warden");
    let fixture = bin_dir
        .parent()?
        .join("fixtures")
        .join(FIXTURE_SUBDIR)
        .join("spinloop");
    let missing: Vec<String> = [&worker, &warden, &fixture]
        .iter()
        .filter(|p| !p.is_file())
        .map(|p| p.display().to_string())
        .collect();
    if missing.is_empty() {
        return Some((worker, warden, fixture));
    }
    let msg = format!(
        "real-worker lease test prerequisites missing ({}); build them with \
         `cargo build --bin rvisor-worker --bin rvisor-warden && cargo xtask fixtures`",
        missing.join(", ")
    );
    assert!(
        std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
        "{msg}"
    );
    eprintln!("skipping: {msg}");
    None
}

struct Stack {
    worker: ProcGuard,
    sched: ProcGuard,
    log: LogClient,
    spec: Digest,
    worker_log: PathBuf,
    _tmp: TempDir,
}

impl Stack {
    fn start(label: &str) -> Option<Self> {
        let (worker_bin, warden_bin, fixture) = prerequisites()?;
        let tmp = TempDir::new(label);
        let blob_dir = tmp.0.join("blobs");
        let journal_dir = tmp.0.join("journal");
        let state_dir = tmp.0.join("state");
        for d in [&blob_dir, &journal_dir, &state_dir] {
            fs::create_dir_all(d).expect("create stack dir");
        }

        let store = LocalDirStore::open(&blob_dir).expect("open blob dir");
        let (image, _) = store
            .put_data(&fs::read(&fixture).expect("read spinloop"))
            .expect("store spinloop");
        let spec = ColdBootSpec {
            image,
            argv: vec!["spinloop".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        };
        let (spec_id, _) = store.put_cold_boot_spec(&spec).expect("store spec");

        let addr_file = tmp.0.join("sched.addr");
        let sched = ProcGuard::spawn(
            Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
                .args(["--listen", "127.0.0.1:0", "--state-dir"])
                .arg(&state_dir)
                .arg("--addr-file")
                .arg(&addr_file)
                .args(["--lease-duration-ms", &LEASE_MS.to_string()])
                .args(["--fence-margin-ms", &MARGIN_MS.to_string()]),
            &tmp.0.join("sched.log"),
        );
        let addr = wait_for_addr_file(&addr_file);

        let worker_log = tmp.0.join("worker.log");
        let worker = ProcGuard::spawn(
            Command::new(worker_bin)
                .args(["--control-plane", &addr.to_string()])
                .args(["--listen", "127.0.0.1:0", "--blob-dir"])
                .arg(&blob_dir)
                .arg("--journal-dir")
                .arg(&journal_dir)
                .arg("--warden-bin")
                .arg(warden_bin),
            &worker_log,
        );

        let mut log = LogClient::connect(addr, Duration::from_secs(5)).expect("connect log");
        let deadline = Instant::now() + Duration::from_secs(20);
        while log.list_workers().expect("list_workers").is_empty() {
            assert!(Instant::now() < deadline, "worker never joined");
            thread::sleep(Duration::from_millis(20));
        }
        Some(Self {
            worker,
            sched,
            log,
            spec: spec_id.digest,
            worker_log,
            _tmp: tmp,
        })
    }

    fn worker_stderr(&self) -> String {
        fs::read_to_string(&self.worker_log).unwrap_or_default()
    }

    fn create_running(&mut self, tag: u8) -> JobId {
        let now = now_unix_ms();
        let req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 1,
            request_id: [tag; 16],
            manifest_digest: [0; 32],
            spec_digest: self.spec,
            cpu_millis: 100,
            memory_mib: 64,
            deadline_unix_ms: now + 120_000,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 1,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        let job = self
            .log
            .append_create(None, req, now)
            .expect("append_create rpc")
            .expect("append_create")
            .job_id;
        let status = self.log.wait_ready(job, 20_000).expect("wait_ready");
        assert!(
            status.ready && status.state == JobState::Running,
            "job {tag} never became ready: {status:?}\nworker:\n{}",
            self.worker_stderr()
        );
        job
    }

    fn assert_running(&mut self, job: JobId, what: &str) {
        let status = self.log.query_job(job).expect("query_job");
        assert!(
            status.state == JobState::Running && status.exit.is_none(),
            "{what}: {status:?}\nworker:\n{}",
            self.worker_stderr()
        );
    }

    fn live_wardens(&self) -> Vec<u32> {
        descendants(self.worker.0.id())
            .into_iter()
            .filter(|&pid| is_alive(pid))
            .collect()
    }
}

fn wait_for_addr_file(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(addr) = text.trim().parse()
        {
            return addr;
        }
        assert!(Instant::now() < deadline, "scheduler wrote no address");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn real_worker_keeps_its_lease_across_several_periods() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut stack) = Stack::start("renew") else {
        return;
    };
    let first = stack.create_running(1);
    thread::sleep(Duration::from_millis(4 * LEASE_MS));

    assert!(stack.worker.alive(), "worker exited");
    assert!(
        !stack.worker_stderr().contains("self-fencing"),
        "worker fenced itself:\n{}",
        stack.worker_stderr()
    );
    stack.assert_running(first, "sandbox started before the first renewal");
    assert!(!stack.live_wardens().is_empty(), "warden gone");

    let second = stack.create_running(2);
    stack.assert_running(second, "sandbox created after four lease periods");
    stack.assert_running(first, "first sandbox");
}

#[test]
fn real_worker_fences_on_time_when_the_scheduler_stops_answering() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut stack) = Stack::start("fence") else {
        return;
    };
    let job = stack.create_running(1);
    thread::sleep(Duration::from_millis(LEASE_MS));
    stack.assert_running(job, "sandbox before the partition");
    let wardens = stack.live_wardens();
    assert!(!wardens.is_empty(), "no warden to watch");

    stack.sched.signal("-STOP");
    let stopped = Instant::now();
    // The worker's last grant was sent before `stopped`, so it fences by `stopped + LEASE - MARGIN`.
    let deadline = stopped + Duration::from_millis(LEASE_MS - MARGIN_MS + 1_000);
    while wardens.iter().any(|&pid| is_alive(pid)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let fenced_after = stopped.elapsed();
    stack.sched.signal("-CONT");

    assert!(
        wardens.iter().all(|&pid| !is_alive(pid)),
        "wardens still alive {fenced_after:?} after the scheduler stopped answering\nworker:\n{}",
        stack.worker_stderr()
    );
    assert!(
        stack
            .worker_stderr()
            .contains("self-fencing (monotonic lease fence expired)"),
        "worker did not fence on its own lease:\n{}",
        stack.worker_stderr()
    );
    eprintln!(
        "[real-worker lease] wardens gone {:.0} ms after the scheduler stopped (fence window {} ms)",
        fenced_after.as_secs_f64() * 1e3,
        LEASE_MS - MARGIN_MS
    );
}
