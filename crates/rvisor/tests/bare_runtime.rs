#![forbid(unsafe_code)]

//! Hermetic CLI integration tests for `--runtime <rvisor|bare>` on `rvisor create`,
//! `rvisor inspect`, and `rvisor ls` against the in-process simulator (`SimServer`).

use rvisor::json::{JsonValue, parse_json};
use std::process::Command;

use rvisor::sim::{SimConfig, SimServer};

const ADMIN_KEY: &str = "rvk_cli_bare_admin";
const SPEC_HEX: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

#[test]
fn cli_create_inspect_and_ls_expose_runtime() {
    let srv = SimServer::start(SimConfig {
        api_key: Some(ADMIN_KEY.to_owned()),
        ..SimConfig::default()
    })
    .expect("start sim");
    let url = srv.api_url();

    // 1. Create a bare job with --runtime bare --spec-digest (JSON).
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "create",
            "--runtime",
            "bare",
            "--spec-digest",
            SPEC_HEX,
            "--json",
        ])
        .output()
        .expect("run create --runtime bare");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    let bare_id = obj
        .get("job_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert_eq!(obj.get("runtime").and_then(JsonValue::as_str), Some("bare"));
    assert_eq!(
        obj.get("preemption_outcome").and_then(JsonValue::as_str),
        Some("terminate")
    );

    // 2. Create an rvisor sandbox with --runtime rvisor (human output).
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "create",
            "--runtime",
            "rvisor",
        ])
        .output()
        .expect("run create --runtime rvisor");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("runtime: rvisor"), "stdout={stdout}");

    // 3. `rvisor sandbox get <bare_id>` human + JSON.
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "get",
            &bare_id,
        ])
        .output()
        .expect("run sandbox get");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("runtime: bare"), "stdout={stdout}");

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "get",
            &bare_id,
            "--json",
        ])
        .output()
        .expect("run sandbox get --json");
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("runtime")
            .and_then(JsonValue::as_str),
        Some("bare")
    );

    // 4. `rvisor ps --wide` human table + `rvisor sandbox ls --json`.
    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "--api-key", ADMIN_KEY, "ps", "--wide"])
        .output()
        .expect("run ps --wide");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("RUNTIME"), "stdout={stdout}");
    assert!(stdout.contains("bare"), "stdout={stdout}");
    assert!(stdout.contains("rvisor"), "stdout={stdout}");

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "ls",
            "--json",
        ])
        .output()
        .expect("run sandbox ls --json");
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let arr = val
        .as_object()
        .unwrap()
        .get("sandboxes")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(arr.len(), 2);
    let runtimes: Vec<&str> = arr
        .iter()
        .map(|item| {
            item.as_object()
                .unwrap()
                .get("runtime")
                .and_then(JsonValue::as_str)
                .unwrap()
        })
        .collect();
    assert!(runtimes.contains(&"bare"), "runtimes={runtimes:?}");
    assert!(runtimes.contains(&"rvisor"), "runtimes={runtimes:?}");
}

#[test]
fn cli_rejects_invalid_runtime_and_bare_without_admin_key() {
    let srv = SimServer::start(SimConfig::default()).expect("start open-mode sim");
    let url = srv.api_url();

    // 1. Invalid runtime value fails client-side before hitting the server.
    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "sandbox", "create", "--runtime", "vm"])
        .output()
        .expect("run create --runtime vm");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("invalid runtime"), "stderr={stderr}");

    // 2. Open-mode sim refuses --runtime bare with 403 forbidden_runtime.
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "sandbox",
            "create",
            "--runtime",
            "bare",
            "--spec-digest",
            SPEC_HEX,
        ])
        .output()
        .expect("run create --runtime bare in open mode");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("403") || stderr.contains("forbidden_runtime"),
        "stderr={stderr}"
    );
}

#[test]
fn cli_bare_runtime_rejects_zero_spec_digest_and_move_preemption() {
    let srv = SimServer::start(SimConfig {
        api_key: Some(ADMIN_KEY.to_owned()),
        ..SimConfig::default()
    })
    .expect("start sim");
    let url = srv.api_url();
    let zero_spec = "00".repeat(32);

    // All-zero spec_digest is rejected with 400 (matching rvisor-infra-api).
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "create",
            "--runtime",
            "bare",
            "--spec-digest",
            &zero_spec,
        ])
        .output()
        .expect("run create --runtime bare --spec-digest <zeros>");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("400") || stderr.contains("spec_digest"),
        "stderr={stderr}"
    );

    // Explicit --preemption-outcome move with --runtime bare is rejected with 400.
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "create",
            "--runtime",
            "bare",
            "--spec-digest",
            SPEC_HEX,
            "--preemption-outcome",
            "move",
        ])
        .output()
        .expect("run create --runtime bare --preemption-outcome move");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("400") || stderr.contains("terminate"),
        "stderr={stderr}"
    );
}

#[test]
fn cli_vivid_runtime_hits_sim_501_and_is_rejected_for_functions_and_workflows() {
    let srv = SimServer::start(SimConfig {
        api_key: Some(ADMIN_KEY.to_owned()),
        ..SimConfig::default()
    })
    .expect("start sim");
    let url = srv.api_url();

    // 1. `rvisor create --runtime vivid` parses client-side and receives 501 from sim.
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "sandbox",
            "create",
            "--runtime",
            "vivid",
        ])
        .output()
        .expect("run create --runtime vivid");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("501") && stderr.contains("runtime `vivid` is not yet supported"),
        "expected 501 unsupported runtime vivid, stderr={stderr}"
    );

    // 2. `rvisor function create --runtime vivid` is rejected client-side.
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            ADMIN_KEY,
            "function",
            "create",
            "fn-vivid",
            "--queue-object-id",
            "1",
            "--image",
            "alpine:latest",
            "--runtime",
            "vivid",
        ])
        .output()
        .expect("run function create --runtime vivid");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("vivid") && stderr.contains("not supported for functions"),
        "expected client-side refusal for function --runtime vivid, stderr={stderr}"
    );

    // 3. `rvisor workflow create` and `workflow update` reject `--runtime vivid` client-side.
    for subcmd in ["create", "update"] {
        let out = Command::new(rvisor_bin())
            .args([
                "--url",
                &url,
                "--api-key",
                ADMIN_KEY,
                "workflow",
                subcmd,
                "wf-vivid",
                "--runtime",
                "vivid",
            ])
            .output()
            .expect("run workflow --runtime vivid");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("vivid") && stderr.contains("not supported for workflows"),
            "expected client-side refusal for workflow {subcmd} --runtime vivid, stderr={stderr}"
        );
    }
}
