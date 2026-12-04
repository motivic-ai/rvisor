#![forbid(unsafe_code)]

//! Black-box CLI integration tests for `region_blackout` and `missing` job states
//! against the in-process `SimServer` (Issue #689).

use rvisor::json::parse_json;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

use rvisor::sim::{SimConfig, SimServer};
use rvisor_sdk::{Client, CreateSandboxRequest};

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn run_cli(url: &str, args: &[&str]) -> Output {
    Command::new(rvisor_bin())
        .arg("--url")
        .arg(url)
        .args(args)
        .env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_GATEWAY_URL")
        .env_remove("RVISOR_PLATFORM_GATEWAY_URL")
        .env_remove("RVISOR_RPC_URL")
        .env_remove("RVISOR_API_KEY")
        .output()
        .expect("run rvisor CLI")
}

#[test]
fn cli_surfaces_region_blackout_and_missing_across_ls_inspect_wait_and_frontend() {
    let sim = SimServer::start(SimConfig::default()).expect("start sim");
    let url = sim.api_url();
    let client = Client::connect(&url).expect("connect client");

    let sb_run = client
        .create_sandbox(&CreateSandboxRequest::new())
        .expect("create running sandbox");
    let sb_blackout = client
        .create_sandbox(&CreateSandboxRequest::new())
        .expect("create blackout sandbox");
    let sb_missing = client
        .create_sandbox(&CreateSandboxRequest::new())
        .expect("create missing sandbox");

    assert!(sim.mark_region_blackout(sb_blackout.job_id));
    assert!(sim.set_sandbox_region(sb_blackout.job_id, Some("us-east-1".to_owned())));
    assert!(sim.mark_missing(sb_missing.job_id));
    assert!(sim.set_sandbox_region(sb_missing.job_id, Some("eu-west-1".to_owned())));

    // 1. `rvisor sandbox ls` (human & --json)
    let ls_human = run_cli(&url, &["sandbox", "ls"]);
    assert_eq!(ls_human.status.code(), Some(0));
    let ls_out = String::from_utf8_lossy(&ls_human.stdout);
    assert!(ls_out.contains("region_blackout"), "ls stdout:\n{ls_out}");
    assert!(ls_out.contains("missing"), "ls stdout:\n{ls_out}");

    let ls_json = run_cli(&url, &["--json", "sandbox", "ls"]);
    assert_eq!(ls_json.status.code(), Some(0));
    let ls_val = parse_json(&String::from_utf8_lossy(&ls_json.stdout)).expect("parse ls json");
    let sbs = ls_val
        .get("sandboxes")
        .and_then(|v| v.as_array())
        .expect("sandboxes array");
    assert_eq!(sbs.len(), 3);

    // 2. `rvisor sandbox get` on both states
    let inspect_blackout = run_cli(&url, &["sandbox", "get", &sb_blackout.id_string()]);
    assert_eq!(inspect_blackout.status.code(), Some(0));
    let inspect_out = String::from_utf8_lossy(&inspect_blackout.stdout);
    assert!(
        inspect_out.contains("state: region_blackout"),
        "{inspect_out}"
    );
    assert!(inspect_out.contains("region: us-east-1"), "{inspect_out}");

    let inspect_missing = run_cli(&url, &["--json", "sandbox", "get", &sb_missing.id_string()]);
    assert_eq!(inspect_missing.status.code(), Some(0));
    let inspect_val =
        parse_json(&String::from_utf8_lossy(&inspect_missing.stdout)).expect("parse inspect json");
    assert_eq!(
        inspect_val.get("state").and_then(|v| v.as_str()),
        Some("missing")
    );
    assert_eq!(
        inspect_val.get("region").and_then(|v| v.as_str()),
        Some("eu-west-1")
    );

    // 3. SDK `client.admin().frontend_sandboxes()` and `frontend_sandbox()`
    let fe_resp = client
        .admin()
        .frontend_sandboxes()
        .expect("frontend_sandboxes");
    assert_eq!(fe_resp.summary.total, 3);
    assert_eq!(fe_resp.summary.running, 1);
    assert_eq!(fe_resp.summary.region_blackout, 1);
    assert_eq!(fe_resp.summary.missing, 1);

    let fe_one = client
        .admin()
        .frontend_sandbox(sb_blackout.job_id)
        .expect("frontend_sandbox");
    assert_eq!(fe_one.sandbox.info.state, "region_blackout");
    assert_eq!(fe_one.sandbox.info.region.as_deref(), Some("us-east-1"));

    // 4. `rvisor sandbox wait` default returns immediately with exit code 1 + stderr warning + valid stdout
    let wait_blackout = run_cli(
        &url,
        &[
            "sandbox",
            "wait",
            &sb_blackout.id_string(),
            "--poll",
            "10ms",
            "--timeout",
            "2s",
        ],
    );
    assert_eq!(wait_blackout.status.code(), Some(1));
    let wb_stdout = String::from_utf8_lossy(&wait_blackout.stdout);
    let wb_stderr = String::from_utf8_lossy(&wait_blackout.stderr);
    assert!(wb_stdout.contains("state: region_blackout"), "{wb_stdout}");
    assert!(wb_stderr.contains("region_blackout"), "{wb_stderr}");
    assert!(wb_stderr.contains("--wait-through-blackout"), "{wb_stderr}");

    // `rvisor sandbox wait --json` on `missing` emits valid JSON on stdout, warning on stderr, exit 1
    let wait_missing_json = run_cli(
        &url,
        &[
            "--json",
            "sandbox",
            "wait",
            &sb_missing.id_string(),
            "--poll",
            "10ms",
            "--timeout",
            "2s",
        ],
    );
    assert_eq!(wait_missing_json.status.code(), Some(1));
    let wm_val = parse_json(&String::from_utf8_lossy(&wait_missing_json.stdout))
        .expect("valid JSON on stdout even when wait exits 1 for missing");
    assert_eq!(
        wm_val.get("state").and_then(|v| v.as_str()),
        Some("missing")
    );
    assert!(
        String::from_utf8_lossy(&wait_missing_json.stderr).contains("missing"),
        "stderr should mention missing"
    );

    // 5. `rvisor sandbox wait --wait-through-blackout` keeps waiting until the sandbox recovers & exits
    let url_clone = url.clone();
    let blackout_id = sb_blackout.job_id;
    let terminator = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        let c = Client::connect(&url_clone).expect("connect terminator");
        c.terminate_sandbox(blackout_id, None)
            .expect("terminate sandbox after blackout");
    });

    let wait_through = run_cli(
        &url,
        &[
            "--json",
            "sandbox",
            "wait",
            &sb_blackout.id_string(),
            "--wait-through-blackout",
            "--poll",
            "10ms",
            "--timeout",
            "3s",
        ],
    );
    terminator.join().expect("join terminator");
    assert_eq!(
        wait_through.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&wait_through.stderr)
    );
    let wt_val = parse_json(&String::from_utf8_lossy(&wait_through.stdout))
        .expect("parse wait-through json");
    assert_eq!(wt_val.get("state").and_then(|v| v.as_str()), Some("exited"));

    // Cleanly keep sb_run referenced so it isn't flagged unused.
    assert_eq!(sb_run.state, "running");
}
