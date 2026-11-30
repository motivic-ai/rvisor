#![forbid(unsafe_code)]

//! Live `rvisor-sdk` tests for `JobTier::Batch` (`within_ms` -> `batch_start_deadline_unix_ms`)
//! against a real `rvisor-infra-api` subprocess.
//!
//! Skips (with a note) when `rvisor-infra-api` has not been built in this target profile.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_sdk::{Client, ClientConfig, CreateSandboxRequest, Error, JobTier, generate_request_id};

const ADMIN_KEY: &str = "rvk_sdk_batch_test_admin";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-batch-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Api {
    child: Child,
    http: String,
    rpc: Option<String>,
    _dir: TempDir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn api_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-api");
    bin.is_file().then_some(bin)
}

fn start_api(enable_batch_tier: bool, with_rpc: bool) -> Option<Api> {
    let Some(bin) = api_bin() else {
        eprintln!("skipping: build `rvisor-infra-api` first (cargo build --bin rvisor-infra-api)");
        return None;
    };
    let dir = TempDir::new(if enable_batch_tier {
        "enabled"
    } else {
        "disabled"
    });
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if enable_batch_tier {
        cmd.arg("--enable-batch-tier");
    }
    if with_rpc {
        cmd.args(["--rpc-listen", "127.0.0.1:0"]);
    }
    let mut api = Api {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http: String::new(),
        rpc: None,
        _dir: dir,
    };
    let stdout = api.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut http = None;
    let mut rpc = None;
    while http.is_none() || (with_rpc && rpc.is_none()) {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report its addresses");
        if let Some(a) = line.strip_prefix("listening=") {
            http = Some(a.to_owned());
        } else if let Some(a) = line.strip_prefix("rpc_listen=") {
            rpc = Some(a.to_owned());
        }
    }
    api.http = format!("http://{}", http.unwrap());
    api.rpc = rpc.map(|a| format!("rvrp://{a}"));
    Some(api)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn sdk_batch_tier_roundtrip_and_idempotent_retry_against_live_api() {
    let Some(api) = start_api(true, true) else {
        return;
    };
    let rpc_url = api.rpc.as_deref().expect("rpc_listen");
    // Hybrid HTTP + RVRP client: batch creates must bypass RVRP and succeed over HTTP.
    let client = Client::new(
        ClientConfig::new(&api.http)
            .with_api_key(ADMIN_KEY)
            .with_rpc_url(rpc_url),
    )
    .unwrap();

    let req_id = generate_request_id();
    let req = CreateSandboxRequest::new()
        .with_request_id(req_id)
        .with_tier(JobTier::Batch)
        .with_within_ms(60_000)
        .with_wait_ready(false);

    let before = now_unix_ms();
    let created = client.create_sandbox(&req).expect("create batch sandbox");
    let after = now_unix_ms();

    assert_eq!(created.tier, Some(JobTier::Batch));
    let deadline = created
        .batch_start_deadline_unix_ms
        .expect("batch_start_deadline_unix_ms");
    assert!(
        (before + 60_000..=after + 60_000).contains(&deadline),
        "{deadline} not within [{before}, {after}] + 60000"
    );

    // Idempotent retry keeps the original job_id and deadline.
    std::thread::sleep(Duration::from_millis(20));
    let retry_req = CreateSandboxRequest::new()
        .with_request_id(req_id)
        .with_tier(JobTier::Batch)
        .with_within_ms(120_000)
        .with_wait_ready(false);
    let retried = client.create_sandbox(&retry_req).expect("retry batch");
    assert_eq!(retried.job_id, created.job_id);
    assert_eq!(retried.batch_start_deadline_unix_ms, Some(deadline));

    // HTTP GET returns the same tier and deadline.
    let http_only = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();
    let fetched = http_only.get_sandbox(created.job_id).expect("get sandbox");
    assert_eq!(fetched.tier, Some(JobTier::Batch));
    assert_eq!(fetched.batch_start_deadline_unix_ms, Some(deadline));
}

#[test]
fn sdk_batch_tier_refused_with_501_when_flag_disabled() {
    let Some(api) = start_api(false, false) else {
        return;
    };
    let client = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();
    let req = CreateSandboxRequest::new()
        .with_tier(JobTier::Batch)
        .with_within_ms(60_000)
        .with_wait_ready(false);
    let err = client.create_sandbox(&req).unwrap_err();
    assert!(
        matches!(err, Error::NotImplemented { .. }),
        "expected NotImplemented (501), got {err:?}"
    );
}
