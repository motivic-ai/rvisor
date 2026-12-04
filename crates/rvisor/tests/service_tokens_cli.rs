#![forbid(unsafe_code)]

//! Hermetic CLI integration tests for `rvisor token` (`issue`, `list`, `revoke`)
//! against the in-process simulator (`SimServer`), plus `--auth` validation on
//! `rvisor ingress route-set`.

use rvisor::json::{JsonValue, parse_json};
use std::process::Command;

use rvisor::sim::{SimConfig, SimServer};

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

#[test]
fn cli_token_service_and_workspace_lifecycle_against_sim() {
    let srv = SimServer::start(SimConfig::default()).expect("start sim");
    let url = srv.api_url();

    // 1. Issue a service-scoped token with --service, --label, --tenant-id, --json
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "token",
            "issue",
            "--service",
            "svc-web",
            "--label",
            "ci-deploy",
            "--tenant-id",
            "7",
            "--json",
        ])
        .output()
        .expect("run token issue");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    let svc_token_id = obj
        .get("token_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert_eq!(obj.get("tenant_id").and_then(JsonValue::as_u64), Some(7));
    assert_eq!(
        obj.get("scope").and_then(JsonValue::as_str),
        Some("service")
    );
    assert_eq!(
        obj.get("service_id").and_then(JsonValue::as_str),
        Some("svc-web")
    );
    assert_eq!(
        obj.get("label").and_then(JsonValue::as_str),
        Some("ci-deploy")
    );
    assert!(
        obj.get("token")
            .and_then(JsonValue::as_str)
            .is_some_and(|t| t.starts_with("rvst_"))
    );

    // 2. List service-scoped tokens (--json and human-readable)
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "token",
            "list",
            "--service",
            "svc-web",
            "--tenant-id",
            "7",
            "--json",
        ])
        .output()
        .expect("run token list");
    assert!(out.status.success());
    let list_val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let tokens = list_val
        .as_object()
        .unwrap()
        .get("tokens")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(
        tokens[0]
            .as_object()
            .unwrap()
            .get("token_id")
            .and_then(JsonValue::as_str),
        Some(svc_token_id.as_str())
    );

    // Human-readable output
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "token",
            "list",
            "--service",
            "svc-web",
            "--tenant-id",
            "7",
        ])
        .output()
        .expect("run token list human");
    assert!(out.status.success());
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains(&svc_token_id));
    assert!(human.contains("svc-web"));

    // 3. Issue, list, and revoke a workspace-scoped token
    let out = Command::new(rvisor_bin())
        .args([
            "--url", &url, "token", "issue", "--label", "ws-ops", "--json",
        ])
        .output()
        .expect("run workspace token issue");
    assert!(out.status.success());
    let ws_val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let ws_obj = ws_val.as_object().unwrap();
    let ws_token_id = ws_obj
        .get("token_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert_eq!(
        ws_obj.get("scope").and_then(JsonValue::as_str),
        Some("workspace")
    );

    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "token", "list", "--json"])
        .output()
        .expect("run workspace token list");
    assert!(out.status.success());
    let ws_list = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        ws_list
            .as_object()
            .unwrap()
            .get("tokens")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        1
    );

    // 4. Revoke both tokens and verify double-revoke exits with code 3 (Not Found)
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "token",
            "revoke",
            &svc_token_id,
            "--service",
            "svc-web",
            "--tenant-id",
            "7",
            "--json",
        ])
        .output()
        .expect("run service token revoke");
    assert!(out.status.success());
    let rev = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        rev.as_object()
            .unwrap()
            .get("deleted")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        rev.as_object()
            .unwrap()
            .get("id")
            .and_then(JsonValue::as_str),
        Some(svc_token_id.as_str())
    );

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "token",
            "revoke",
            &svc_token_id,
            "--service",
            "svc-web",
            "--tenant-id",
            "7",
        ])
        .output()
        .expect("run service token double revoke");
    assert_eq!(out.status.code(), Some(3));

    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "token", "revoke", &ws_token_id])
        .output()
        .expect("run workspace token revoke");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains(&ws_token_id));
}

#[test]
fn cli_ingress_route_set_rejects_invalid_auth_and_token_rejects_zero_tenant() {
    let srv = SimServer::start(SimConfig::default()).expect("start sim");
    let url = srv.api_url();

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "admin",
            "ingress",
            "route-set",
            "app.apps.rvisor.local",
            "--job-id",
            "job-0000000000000001",
            "--auth",
            "bogus",
        ])
        .output()
        .expect("run ingress route-set with invalid auth");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid auth"));

    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "token", "list", "--tenant-id", "0"])
        .output()
        .expect("run token list with tenant-id 0");
    assert_eq!(out.status.code(), Some(2));
}
