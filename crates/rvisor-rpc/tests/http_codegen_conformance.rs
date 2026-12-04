#![forbid(unsafe_code)]

//! Integration and cross-SDK conformance tests for single-source HTTP + RVRP codegen (#2892).
//!
//! Verifies:
//! 1. Zero-drift across all generated Rust, Python, TypeScript, and OpenAPI artifacts.
//! 2. Generated Rust HTTP types (`crates/rvisor-sdk/src/generated.rs`) compile cleanly under
//!    `#![forbid(unsafe_code)]`, build exact paths, and serialize conformance payloads.
//! 3. Every case in `conformance/sdk_conformance.json` maps to a declared schema endpoint.

#[path = "../../rvisor-sdk/src/generated.rs"]
mod generated_sdk;

use std::fs;
use std::path::PathBuf;

use rvisor_rpc::codegen;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("rvisor-rpc lives under <workspace>/crates/rvisor-rpc")
        .to_path_buf()
}

#[test]
fn all_generated_artifacts_match_single_source_schemas() {
    let root = workspace_root();
    let edge_raw = fs::read_to_string(root.join("crates/rvisor-rpc/schema/rvisor_edge.toml"))
        .expect("read rvisor_edge.toml");
    let http_raw = fs::read_to_string(root.join("crates/rvisor-rpc/schema/rvisor_http.toml"))
        .expect("read rvisor_http.toml");

    let edge_schema = codegen::parse_schema(&edge_raw).expect("parse rvisor_edge.toml");
    let http_schema = codegen::parse_http_schema(&http_raw).expect("parse rvisor_http.toml");

    let checks: &[(&str, String)] = &[
        (
            "crates/rvisor-rpc/src/edge.rs",
            codegen::emit_rust(&edge_schema),
        ),
        (
            "crates/rvisor-rpc/python/rvisor_edge_rvrpc.py",
            codegen::emit_python(&edge_schema),
        ),
        (
            "python/src/rvisor/rvisor_edge_rvrpc.py",
            codegen::emit_python(&edge_schema),
        ),
        (
            "crates/rvisor-sdk/src/generated.rs",
            codegen::emit_rust_http(&http_schema),
        ),
        (
            "python/src/rvisor/_generated.py",
            codegen::emit_python_http(&http_schema),
        ),
        (
            "sdk/ts/src/generated.ts",
            codegen::emit_typescript(&http_schema, Some(&edge_schema)),
        ),
        ("docs/openapi.json", codegen::emit_openapi(&http_schema)),
    ];

    for (rel_path, expected) in checks {
        let actual = fs::read_to_string(root.join(rel_path))
            .unwrap_or_else(|e| panic!("failed to read `{rel_path}`: {e}"));
        assert!(
            actual == *expected,
            "`{rel_path}` is out of sync with schema — re-run rvrpc-codegen"
        );
    }
}

#[test]
fn conformance_spec_operations_match_generated_rust_sdk() {
    let root = workspace_root();
    let spec_raw = fs::read_to_string(root.join("conformance/sdk_conformance.json"))
        .expect("read conformance/sdk_conformance.json");

    // Verify every `"operation": "..."` in the declarative conformance spec is present
    // in `generated_sdk::ENDPOINTS`.
    let mut ops = Vec::new();
    for line in spec_raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("\"operation\": \"")
            && let Some(op) = rest.strip_suffix("\",")
        {
            ops.push(op);
        }
    }
    assert!(
        ops.len() >= 20,
        "expected >= 20 conformance cases, found {}",
        ops.len()
    );
    for op in &ops {
        assert!(
            generated_sdk::ENDPOINTS.iter().any(|ep| ep.name == *op),
            "conformance operation `{op}` missing from generated_sdk::ENDPOINTS"
        );
    }

    // Exercise generated Rust endpoint builders against conformance paths.
    assert_eq!(generated_sdk::endpoints::CREATE_SANDBOX_METHOD, "POST");
    assert_eq!(
        generated_sdk::endpoints::create_sandbox_path(),
        "/v1/sandboxes"
    );
    assert_eq!(
        generated_sdk::endpoints::put_tunnel_path("sbx-01JABC1234567890XYZ01", 8080),
        "/v1/sandboxes/sbx-01JABC1234567890XYZ01/tunnels/8080"
    );
    assert_eq!(
        generated_sdk::endpoints::rotate_tunnel_path("sbx-01JABC1234567890XYZ01", 8080),
        "/v1/sandboxes/sbx-01JABC1234567890XYZ01/tunnels/8080/rotate"
    );
    assert_eq!(
        generated_sdk::endpoints::clone_snapshot_path("snap-01JSNAP00000000000002"),
        "/v1/snapshots/snap-01JSNAP00000000000002/clone"
    );
    assert_eq!(
        generated_sdk::endpoints::get_cron_trigger_path("cron-01JCRON0000000000001"),
        "/v1/triggers/cron/cron-01JCRON0000000000001"
    );
    assert_eq!(
        generated_sdk::endpoints::create_job_group_path(),
        "/v1/job-groups"
    );
    assert_eq!(
        generated_sdk::endpoints::fs_stat_path("sbx-01JABC1234567890XYZ01"),
        "/v1/sandboxes/sbx-01JABC1234567890XYZ01/fs/stat"
    );
    assert_eq!(
        generated_sdk::endpoints::exec_start_path("sbx-01JABC1234567890XYZ01"),
        "/v1/sandboxes/sbx-01JABC1234567890XYZ01/exec/start"
    );
    assert_eq!(
        generated_sdk::endpoints::put_secret_path("openai-key"),
        "/v1/secrets/openai-key"
    );
    assert_eq!(
        generated_sdk::endpoints::get_billing_usage_path(),
        "/v1/billing/usage"
    );

    // Exercise generated Rust request models and JSON serialization (#2906 Part 2 fields).
    let create_req = generated_sdk::CreateSandboxRequest {
        image: "alpine:3.20".to_owned(),
        command: Some(vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "sleep 60".to_owned(),
        ]),
        vcpus: Some(1.5),
        ram_mib: Some(512),
        tier: Some(generated_sdk::JobTier::OnDemand),
        runtime: Some(generated_sdk::JobRuntime::Rvisor),
        preemption: None,
        wait: Some(true),
        wait_timeout_ms: None,
        name: None,
        env: None,
        labels: None,
        batch_start_deadline_unix_ms: None,
        idle_timeout_ms: None,
        auto_pause: None,
        auto_resume: None,
        regions: None,
        region_fallback: None,
        egress_secrets: None,
        env_secrets: None,
        bucket_mounts: None,
    };
    let json = create_req.to_json();
    assert!(json.contains("\"image\":\"alpine:3.20\""));
    assert!(json.contains("\"vcpus\":1.5"));
    assert!(json.contains("\"ram_mib\":512"));
    assert!(json.contains("\"wait\":true"));
    assert!(json.contains("\"command\":[\"/bin/sh\",\"-c\",\"sleep 60\"]"));
    assert!(!json.contains("wait_ready"));

    let tunnel_req = generated_sdk::PutTunnelRequest {
        auth: generated_sdk::TunnelAuth::Token,
        protocol: Some("http".to_owned()),
    };
    assert_eq!(
        tunnel_req.to_json(),
        "{\"auth\":\"token\",\"protocol\":\"http\"}"
    );

    let fn_req = generated_sdk::FunctionAdmissionRequest {
        queue_name: "resize-jobs-v2".to_owned(),
        pending_messages: 42,
        oldest_message_age_ms: Some(1500),
    };
    let fn_json = fn_req.to_json();
    assert!(fn_json.contains("\"queue_name\":\"resize-jobs-v2\""));
    assert!(!fn_json.contains("queue_object_id"));
}
