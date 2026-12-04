#![forbid(unsafe_code)]

//! Multi-worker `rvisor local up --workers N` and `rvisor local smoke --workers N` integration tests.

use rvisor::json::parse_json;
use std::collections::BTreeSet;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rvisor::local::{LocalMode, LocalStack, LocalUpOptions, TempDirGuard, WorkerKind};
use rvisor_sdk::{
    AdminClient, Client, ClientConfig, CreateSandboxRequest, JobTier, PreemptionOutcome,
    WaitOptions, generate_request_id,
};

fn rvisor_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_rvisor"))
}

/// `<target>/<profile>` holding the real binaries needed for `--worker null`, or `None` (skip)
/// when anything is missing (unless `RVISOR_REQUIRE_REAL_WORKER=1`).
fn null_worker_bin_dir() -> Option<PathBuf> {
    let bin_dir = rvisor_bin().parent()?.to_path_buf();
    let missing: Vec<String> = ["rvisor-infra-scheduler", "rvisor-infra-api", "rvisor-bench"]
        .iter()
        .map(|b| bin_dir.join(b))
        .filter(|p| !p.is_file())
        .map(|p| p.display().to_string())
        .collect();
    if missing.is_empty() {
        return Some(bin_dir);
    }
    let msg = format!(
        "multi-worker local stack prerequisites missing ({}); build them with \
         `cargo build --bin rvisor-infra-scheduler --bin rvisor-infra-api --bin rvisor-bench`",
        missing.join(", ")
    );
    assert!(
        std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
        "{msg}"
    );
    eprintln!("skipping: {msg}");
    None
}

#[test]
fn cli_rejects_invalid_workers_values() {
    for bad in ["0", "abc", "99", "17"] {
        let out = Command::new(rvisor_bin())
            .args(["local", "up", "--workers", bad])
            .output()
            .expect("run rvisor local up");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage exit 2 for --workers {bad}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--workers"),
            "expected --workers in stderr for `{bad}`: {stderr}"
        );
    }
}

#[test]
fn local_up_multi_null_workers_registers_two_workers_and_reaps_on_drop() {
    let Some(bin_dir) = null_worker_bin_dir() else {
        return;
    };
    let tmp = TempDirGuard::new("rvisor-multi-worker").expect("temp dir");
    let opts = LocalUpOptions {
        mode: LocalMode::Real,
        worker: WorkerKind::Null,
        workers: 2,
        port: 0,
        state_dir: Some(tmp.path().join("state")),
        bin_dir: Some(bin_dir),
        startup_timeout: Duration::from_secs(15),
        ..LocalUpOptions::default()
    };

    let stack = LocalStack::start(&opts).expect("start multi-worker local stack");
    let api_addr = stack.api_addr();
    let client = Client::new(ClientConfig::new(stack.api_url())).expect("build client");
    let admin = AdminClient::new(ClientConfig::new(
        stack
            .internal_api_url()
            .expect("real stack exposes internal_api_url"),
    ))
    .expect("build admin client");

    let workers = admin.list_workers().expect("list workers");
    assert_eq!(
        workers.len(),
        2,
        "expected 2 distinct active workers, got {workers:?}"
    );
    let worker_ids: BTreeSet<u64> = workers.iter().map(|w| w.worker_id).collect();
    assert_eq!(worker_ids.len(), 2, "worker IDs must be distinct");
    let endpoints: BTreeSet<Option<&str>> = workers.iter().map(|w| w.endpoint.as_deref()).collect();
    assert_eq!(endpoints.len(), 2, "worker endpoints must be distinct");

    // Create, list, and terminate two sandboxes cleanly across the multi-worker stack.
    let mut created_ids = Vec::new();
    for _ in 0..2 {
        let req = CreateSandboxRequest::new()
            .with_request_id(generate_request_id())
            .with_image("rvisor/multi-worker-test")
            .with_tier(JobTier::OnDemand)
            .with_preemption_outcome(PreemptionOutcome::Move);
        let sb = client.create_sandbox(&req).expect("create sandbox");
        created_ids.push(sb.job_id);
    }

    let listed = client.list_sandboxes().expect("list sandboxes");
    for id in &created_ids {
        assert!(
            listed.iter().any(|s| s.job_id == *id),
            "expected sandbox {id:?} in list"
        );
    }

    for id in created_ids {
        client
            .terminate_sandbox(id, Some(5000))
            .expect("terminate sandbox");
        let exited = client
            .wait_for_exit(
                id,
                WaitOptions::new()
                    .with_poll_interval(Duration::from_millis(10))
                    .with_timeout(Duration::from_secs(10)),
            )
            .expect("wait for exit");
        let exit = exited.exit.expect("exit record");
        assert_eq!(exit.exit_code, 0);
        assert_eq!(exit.exit_count, 1);
    }

    // Dropping LocalStack must cleanly reap all control-plane and worker processes.
    drop(stack);
    assert!(
        TcpStream::connect_timeout(&api_addr, Duration::from_millis(200)).is_err(),
        "expected API at {api_addr} to stop after LocalStack drop"
    );
}

#[test]
fn local_smoke_multi_null_workers_reports_two_workers() {
    let Some(bin_dir) = null_worker_bin_dir() else {
        return;
    };
    let out = Command::new(rvisor_bin())
        .args([
            "--json",
            "local",
            "smoke",
            "--mode",
            "real",
            "--worker",
            "null",
            "--workers",
            "2",
            "--startup-timeout",
            "15000ms",
        ])
        .arg("--bin-dir")
        .arg(&bin_dir)
        .output()
        .expect("run rvisor local smoke --workers 2");
    assert!(
        out.status.success(),
        "smoke failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json(std::str::from_utf8(&out.stdout).expect("utf8 stdout"))
        .expect("parse smoke json");
    assert_eq!(json.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        json.get("workers_count").and_then(|v| v.as_u64()),
        Some(2),
        "unexpected smoke json: {json:?}"
    );
}
