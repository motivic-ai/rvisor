#![forbid(unsafe_code)]

//! Integration and cross-SDK conformance tests for single-source HTTP + RVRP codegen (#2892, #3119).
//!
//! Verifies:
//! 1. Zero-drift across all generated Rust, Python, TypeScript, and OpenAPI artifacts.
//! 2. Generated Rust HTTP wire types (`rvisor_rpc::http_wire`) compile cleanly under
//!    `#![forbid(unsafe_code)]`, build exact paths, round-trip JSON bidirectionally,
//!    and strictly reject malformed/invalid payloads.
//! 3. Every case in `conformance/sdk_conformance.json` maps to a declared schema endpoint.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rvisor_rpc::{codegen, http_wire};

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
            "crates/rvisor-rpc/src/http_wire.rs",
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
fn conformance_spec_operations_match_generated_rust_wire() {
    let root = workspace_root();
    let spec_raw = fs::read_to_string(root.join("conformance/sdk_conformance.json"))
        .expect("read conformance/sdk_conformance.json");

    // Verify every `"operation": "..."` in the declarative conformance spec is present
    // in `http_wire::ENDPOINTS`.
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
        ops.len() >= 25,
        "expected >= 25 conformance cases, found {}",
        ops.len()
    );
    for op in &ops {
        assert!(
            http_wire::ENDPOINTS.iter().any(|ep| ep.name == *op),
            "conformance operation `{op}` missing from http_wire::ENDPOINTS"
        );
    }

    // Exercise generated Rust endpoint builders against conformance paths.
    assert_eq!(http_wire::endpoints::CREATE_SANDBOX_METHOD, "POST");
    assert_eq!(http_wire::endpoints::create_sandbox_path(), "/v1/sandboxes");
    assert_eq!(http_wire::endpoints::list_jobs_path(), "/v1/jobs");
    assert_eq!(
        http_wire::endpoints::rollback_job_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/rollback"
    );
    assert_eq!(
        http_wire::endpoints::export_job_image_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/image"
    );
    assert_eq!(
        http_wire::endpoints::diff_job_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/diff"
    );
    assert_eq!(
        http_wire::endpoints::put_tunnel_path("sbx-01JABC1234567890XYZ01", 8080),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/tunnels/8080"
    );
    assert_eq!(
        http_wire::endpoints::rotate_tunnel_path("sbx-01JABC1234567890XYZ01", 8080),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/tunnels/8080/rotate"
    );
    assert_eq!(
        http_wire::endpoints::clone_snapshot_path("snap-01JSNAP00000000000002"),
        "/v1/snapshots/snap-01JSNAP00000000000002/clone"
    );
    assert_eq!(
        http_wire::endpoints::get_cron_trigger_path("cron-01JCRON0000000000001"),
        "/v1/triggers/cron/cron-01JCRON0000000000001"
    );
    assert_eq!(
        http_wire::endpoints::create_job_group_path(),
        "/v1/job-groups"
    );
    assert_eq!(
        http_wire::endpoints::fs_stat_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/fs/stat"
    );
    assert_eq!(
        http_wire::endpoints::fs_read_file_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/fs/file"
    );
    assert_eq!(
        http_wire::endpoints::exec_start_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/exec/start"
    );
    assert_eq!(
        http_wire::endpoints::exec_get_path(
            "sbx-01JABC1234567890XYZ01",
            "exec-01JEXEC000000000001"
        ),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/exec/exec-01JEXEC000000000001"
    );
    assert_eq!(
        http_wire::endpoints::exec_stream_path(
            "sbx-01JABC1234567890XYZ01",
            "exec-01JEXEC000000000001"
        ),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/exec/exec-01JEXEC000000000001/stream"
    );
    assert_eq!(
        http_wire::endpoints::put_secret_path("openai-key"),
        "/v1/secrets/openai-key"
    );
    assert_eq!(
        http_wire::endpoints::get_billing_usage_path(),
        "/v1/billing/usage"
    );
    assert_eq!(
        http_wire::endpoints::put_named_image_path("python-ml"),
        "/v1/images/python-ml"
    );
    assert_eq!(
        http_wire::endpoints::put_function_variant_path("llm-srv", "canary"),
        "/v1/functions/llm-srv/variants/canary"
    );
    assert_eq!(
        http_wire::endpoints::set_function_init_snapshot_path("img-resize"),
        "/v1/functions/img-resize/init-snapshot"
    );
    assert_eq!(
        http_wire::endpoints::exec_stdin_path(
            "sbx-01JABC1234567890XYZ01",
            "exec-01JEXEC000000000001"
        ),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/exec/exec-01JEXEC000000000001/stdin"
    );
    assert_eq!(
        http_wire::endpoints::issue_data_grant_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/data-grants"
    );
    assert_eq!(http_wire::endpoints::create_mesh_path(), "/v1/meshes");
    assert_eq!(
        http_wire::endpoints::get_mesh_path("train-net"),
        "/v1/meshes/train-net"
    );
    assert_eq!(http_wire::endpoints::get_usage_path(), "/v1/usage");
    assert_eq!(
        http_wire::endpoints::get_history_job_path("sbx-01JABC1234567890XYZ01"),
        "/v1/history/jobs/sbx-01JABC1234567890XYZ01"
    );
    assert_eq!(
        http_wire::endpoints::list_data_objects_path(),
        "/v1/data/objects"
    );
    assert_eq!(
        http_wire::endpoints::get_data_object_path("tenant-1", "cfg"),
        "/v1/data/objects/tenant-1/cfg"
    );
    assert_eq!(
        http_wire::endpoints::scan_data_dict_path("tenant-1", "app-config"),
        "/v1/data/dicts/tenant-1/app-config"
    );
    assert_eq!(
        http_wire::endpoints::peek_data_queue_path("tenant-1", "jobs"),
        "/v1/data/queues/tenant-1/jobs/peek"
    );
    assert_eq!(
        http_wire::endpoints::get_job_metrics_path("sbx-01JABC1234567890XYZ01"),
        "/v1/jobs/sbx-01JABC1234567890XYZ01/metrics"
    );

    // Verify endpoint body format metadata.
    let fs_read = http_wire::ENDPOINTS
        .iter()
        .find(|e| e.name == "fs_read_file")
        .expect("fs_read_file");
    assert_eq!(fs_read.request_format, http_wire::BodyFormat::Json);
    assert_eq!(fs_read.response_format, http_wire::BodyFormat::Bytes);

    let fs_write = http_wire::ENDPOINTS
        .iter()
        .find(|e| e.name == "fs_write_file")
        .expect("fs_write_file");
    assert_eq!(fs_write.request_format, http_wire::BodyFormat::Bytes);
    assert_eq!(fs_write.response_format, http_wire::BodyFormat::Json);

    let exec_stream = http_wire::ENDPOINTS
        .iter()
        .find(|e| e.name == "exec_stream")
        .expect("exec_stream");
    assert_eq!(exec_stream.response_format, http_wire::BodyFormat::Ndjson);
}

#[test]
fn http_wire_bidirectional_roundtrip_and_strict_rejection() {
    let mut env = BTreeMap::new();
    env.insert("RUST_LOG".to_owned(), "info".to_owned());

    let create_req = http_wire::CreateSandboxRequest {
        image: "alpine:3.20".to_owned(),
        command: Some(vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "sleep 60".to_owned(),
        ]),
        vcpus: Some(1.5),
        ram_mib: Some(512),
        tier: Some(http_wire::JobTier::OnDemand),
        runtime: Some(http_wire::JobRuntime::Warden),
        preemption: None,
        wait: Some(true),
        wait_timeout_ms: None,
        name: None,
        env: Some(env),
        labels: None,
        batch_start_deadline_unix_ms: None,
        idle_timeout_ms: Some(300_000),
        auto_pause: Some(true),
        auto_resume: Some(true),
        regions: Some(vec!["us-east-1".to_owned()]),
        region_fallback: Some(true),
        egress_secrets: Some(vec![http_wire::SecretMount {
            name: "openai-key".to_owned(),
            mode: http_wire::SecretMountMode::Egress,
            allowed_hosts: Some(vec!["api.openai.com".to_owned()]),
            placeholder: None,
            scope: Some(http_wire::SecretSubstitutionScope::Headers),
            env_var: None,
        }]),
        env_secrets: Some(vec!["db-password".to_owned()]),
        bucket_mounts: Some(vec![http_wire::CloudBucketMount {
            provider: http_wire::BucketProvider::S3,
            bucket: "datasets".to_owned(),
            prefix: Some("v1/".to_owned()),
            mount_path: "/mnt/data".to_owned(),
            mode: Some(http_wire::BucketMountMode::Ro),
            endpoint: None,
            region: Some("us-west-2".to_owned()),
            credentials_secret: None,
        }]),
        meshes: Some(vec!["train-net".to_owned()]),
        mesh_ids: None,
        dns_names: Some(vec!["worker-0".to_owned()]),
    };

    let json = create_req.to_json();
    assert!(!json.contains("wait_ready"));
    let decoded = http_wire::CreateSandboxRequest::from_json_str(&json).expect("decode str");
    assert_eq!(decoded, create_req);
    let decoded_slice =
        http_wire::CreateSandboxRequest::from_json_slice(json.as_bytes()).expect("decode slice");
    assert_eq!(decoded_slice, create_req);

    // Round-trip ExecStreamEvent (exercises `r#type` keyword escaping).
    let ev = http_wire::ExecStreamEvent {
        r#type: http_wire::ExecStreamEventType::Chunk,
        exec_id: "exec-01JEXEC000000000001".to_owned(),
        stream: Some(http_wire::ExecStreamKind::Stdout),
        offset: Some(0),
        data: Some("hello\n".to_owned()),
        dropped_until: None,
        state: None,
        exit_code: None,
        signal: None,
        error_code: None,
        error_message: None,
    };
    let ev_json = ev.to_json();
    assert!(ev_json.contains("\"type\":\"chunk\""));
    assert_eq!(
        http_wire::ExecStreamEvent::from_json_str(&ev_json).expect("decode ExecStreamEvent"),
        ev
    );

    // Round-trip FunctionPool with nested VariantRule & VariantPool (#3182).
    let mut pool_env = BTreeMap::new();
    pool_env.insert("MODEL".to_owned(), "v2".to_owned());
    let fn_pool = http_wire::FunctionPool {
        name: "llm-srv".to_owned(),
        revision: 1,
        image: "rvisor/llm:v1".to_owned(),
        command: None,
        vcpus: 4.0,
        ram_mib: 8192,
        min_replicas: 1,
        max_replicas: 8,
        concurrency: 4,
        queue_name: None,
        active_replicas: 1,
        init_snapshot: Some(true),
        init_snapshot_id: None,
        base_snapshot_id: None,
        default_variant: Some("stable".to_owned()),
        variant_rules: Some(vec![http_wire::VariantRule {
            kind: http_wire::VariantRuleKind::HeaderExact,
            header_name: Some("x-variant".to_owned()),
            value: Some("canary".to_owned()),
            prefix: None,
            strip_prefix: None,
            variant: Some("canary".to_owned()),
        }]),
        variants: Some(vec![http_wire::VariantPool {
            variant: "canary".to_owned(),
            function_name: "llm-srv".to_owned(),
            service_id: "llm-srv--canary".to_owned(),
            init_snapshot: true,
            init_snapshot_id: Some("snap-01JSNAP00000000000001".to_owned()),
            env: pool_env,
            gpu_kind: Some("h100".to_owned()),
            gpu_count: 2,
            created_unix_ms: 1_733_340_000_000,
            updated_unix_ms: 1_733_340_001_000,
        }]),
        created_unix_ms: 1_733_340_000_000,
        updated_unix_ms: 1_733_340_001_000,
    };
    let fn_pool_json = fn_pool.to_json();
    assert_eq!(
        http_wire::FunctionPool::from_json_str(&fn_pool_json).expect("decode FunctionPool"),
        fn_pool
    );

    // Round-trip Wave 4 GPU Snapshot + Rollback + Diff models.
    let gpu_snap = http_wire::Snapshot {
        id: "snap-01JSNAPGPU00000000001".to_owned(),
        job_id: "sbx-01JABC1234567890XYZ01".to_owned(),
        mode: http_wire::SnapshotMode::Stop,
        gpu: true,
        gpu_meta: Some(http_wire::SnapshotGpuMeta {
            vendor: "nvidia".to_owned(),
            gpu_class: "h100".to_owned(),
            driver_version: "570.86.15".to_owned(),
            compute_capability: "sm_90".to_owned(),
            runtime_version: "12.8".to_owned(),
        }),
        size_bytes: 4_294_967_296,
        created_unix_ms: 1_733_340_140_000,
        name: Some("gpu-checkpoint-1".to_owned()),
    };
    let gpu_snap_json = gpu_snap.to_json();
    assert_eq!(
        http_wire::Snapshot::from_json_str(&gpu_snap_json).expect("decode gpu Snapshot"),
        gpu_snap
    );

    let rollback = http_wire::RollbackJobResponse {
        job_id: "sbx-01JABC1234567890XYZ01".to_owned(),
        snapshot_id: "snap-01JSNAP00000000000002".to_owned(),
        sandbox_epoch: 3,
        restored_gpu: false,
    };
    let rollback_json = rollback.to_json();
    assert_eq!(
        http_wire::RollbackJobResponse::from_json_str(&rollback_json)
            .expect("decode RollbackJobResponse"),
        rollback
    );

    let diff = http_wire::JobDiffResponse {
        job_id: "sbx-01JABC1234567890XYZ01".to_owned(),
        added: vec![http_wire::FsDiffEntry {
            path: "/workspace/out.txt".to_owned(),
            kind: http_wire::FsDiffFileKind::Regular,
            size: 12,
            old_size: None,
            mode: 420,
            delta_bytes: 12,
        }],
        modified: vec![],
        deleted: vec![],
        total_delta_bytes: 12,
        patch: None,
        patch_truncated: false,
    };
    let diff_json = diff.to_json();
    assert_eq!(
        http_wire::JobDiffResponse::from_json_str(&diff_json).expect("decode JobDiffResponse"),
        diff
    );

    // Wave 3B nullable optional fields decode cleanly from explicit JSON `null`.
    let dict_scan = http_wire::DataDictScanResponse::from_json_str(
        r#"{"namespace":"tenant-1","name":"app-config","object_id":101,"done":true,"dict_version":7,"live_len":1,"next_cursor_b64":null,"items":[{"key":null,"key_b64":"AA==","version":1,"value_len":2,"preview_b64":"//8=","preview_utf8":null}]}"#,
    )
    .expect("decode DataDictScanResponse with nulls");
    assert_eq!(dict_scan.next_cursor_b64, None);
    assert_eq!(dict_scan.items.len(), 1);
    assert_eq!(dict_scan.items[0].key, None);
    assert_eq!(dict_scan.items[0].preview_utf8, None);

    let queue_peek = http_wire::DataQueuePeekResponse::from_json_str(
        r#"{"namespace":"tenant-1","name":"jobs","object_id":202,"done":true,"queued":1,"in_flight":0,"next_after_seq":null,"items":[{"seq":1,"state":"waiting","attempts":0,"age_ms":null,"expire_at_unix_ms":100,"visible_at_unix_ms":50,"consumer_id":"","body_len":2,"preview_b64":"//8=","preview_utf8":null}]}"#,
    )
    .expect("decode DataQueuePeekResponse with nulls");
    assert_eq!(queue_peek.next_after_seq, None);
    assert_eq!(queue_peek.items[0].age_ms, None);
    assert_eq!(queue_peek.items[0].preview_utf8, None);

    let objects_list = http_wire::DataObjectsListResponse::from_json_str(
        r#"{"namespace":"tenant-1","done":true,"cursor":null,"items":[]}"#,
    )
    .expect("decode DataObjectsListResponse with null cursor");
    assert_eq!(objects_list.cursor, None);

    let metrics = http_wire::JobMetricsResponse::from_json_str(
        r#"{"job_id":"sbx-01","attempt":1,"status":"never_sampled","interval_ms":1000,"peaks_sampled":false,"allocated_cpu_millis":1000,"allocated_memory_mib":512,"points":[]}"#,
    )
    .expect("decode JobMetricsResponse");
    assert_eq!(metrics.status, http_wire::JobMetricsStatus::NeverSampled);

    // Strict rejection cases.
    // 1. Non-object root.
    assert!(http_wire::PutTunnelRequest::from_json_str("[]").is_err());
    assert!(http_wire::PutTunnelRequest::from_json_str("42").is_err());

    // 2. Missing required field or null for required field.
    assert!(http_wire::PutTunnelRequest::from_json_str("{}").is_err());
    assert!(http_wire::PutTunnelRequest::from_json_str(r#"{"auth":null}"#).is_err());

    // 3. Invalid enum variant string.
    assert!(http_wire::PutTunnelRequest::from_json_str(r#"{"auth":"magic"}"#).is_err());
    assert!(
        http_wire::CreateSandboxRequest::from_json_str(r#"{"image":"a","tier":"invalid"}"#)
            .is_err()
    );

    // 4. Wrong JSON types for numbers (string, bool, negative for unsigned, float for int).
    assert!(
        http_wire::CreateSandboxRequest::from_json_str(r#"{"image":"a","ram_mib":"512"}"#).is_err()
    );
    assert!(
        http_wire::CreateSandboxRequest::from_json_str(r#"{"image":"a","ram_mib":-1}"#).is_err()
    );
    assert!(
        http_wire::CreateSandboxRequest::from_json_str(r#"{"image":"a","ram_mib":1.5}"#).is_err()
    );
    assert!(
        http_wire::CreateSandboxRequest::from_json_str(r#"{"image":"a","vcpus":true}"#).is_err()
    );

    // 5. Out-of-range integers (`u16` and `u32` overflow).
    assert!(
        http_wire::CreateSandboxRequest::from_json_str(r#"{"image":"a","ram_mib":5000000000}"#)
            .is_err()
    );
    assert!(http_wire::UpsertVariantPoolRequest::from_json_str(r#"{"gpu_count":70000}"#).is_err());

    // 6. Malformed JSON / invalid UTF-8 slice.
    assert!(http_wire::PutTunnelRequest::from_json_str("{not json").is_err());
    assert!(http_wire::PutTunnelRequest::from_json_slice(&[0xff, 0xfe]).is_err());
}
