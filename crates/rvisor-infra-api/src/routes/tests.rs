use super::attach_query::{ResumeTarget, not_resumable_response, runtime_resumable};
use super::auth::is_authorized;
use super::create_parse::{
    CreateParseError, ParsedCreate, parse_create_json, parse_create_request,
};
use super::snapshot::{
    GPU_SNAPSHOT_RPC_TIMEOUT, SNAPSHOT_RPC_TIMEOUT, default_wait_ready_timeout_ms,
    map_log_create_error, snapshot_rpc_timeout,
};
use super::*;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobCreateRequest,
    JobId, JobKind, JobTier,
};

#[test]
fn vivid_is_resumable_and_bare_jobs_have_no_checkpoint_to_resume() {
    assert_eq!(runtime_resumable(JobRuntime::Warden), Ok(()));
    assert_eq!(runtime_resumable(JobRuntime::Vivid), Ok(()));

    let bare = runtime_resumable(JobRuntime::Bare).unwrap_err();
    assert!(bare.contains("`bare`"));
    let resp = not_resumable_response(bare, true);
    assert_eq!(resp.status, 400);
    assert!(String::from_utf8_lossy(&resp.body).contains(r#""error":"invalid_request""#));
}

#[test]
fn map_log_create_error_classifies_storage_failures_as_5xx_not_4xx() {
    let io_not_found =
        map_log_create_error("io error: No such file or directory (not found)", true);
    assert_eq!(io_not_found.status, 503);
    assert!(
        String::from_utf8_lossy(&io_not_found.body).contains(r#""error":"service_unavailable""#)
    );

    let corruption =
        map_log_create_error("log corruption: snapshot file not found or bad CRC", true);
    assert_eq!(corruption.status, 500);
    assert!(String::from_utf8_lossy(&corruption.body).contains(r#""error":"internal_error""#));

    let overflow = map_log_create_error("counter overflow: job_sequence", true);
    assert_eq!(overflow.status, 500);

    let stale_leader = map_log_create_error("stale leader term: current=2, got=1", true);
    assert_eq!(stale_leader.status, 503);

    let future_leader = map_log_create_error("future leader term: current=1, got=3", true);
    assert_eq!(future_leader.status, 503);

    let not_leader = map_log_create_error("not leader: leader=127.0.0.1:9001", true);
    assert_eq!(not_leader.status, 503);
    let not_leader_body = String::from_utf8_lossy(&not_leader.body);
    assert!(not_leader_body.contains(r#""error":"service_unavailable""#));
    assert!(!not_leader_body.contains("127.0.0.1:9001"));

    let election_in_progress = map_log_create_error("no leader elected yet", true);
    assert_eq!(election_in_progress.status, 503);

    let missing_job = map_log_create_error("job job-0000000000000033 not found", true);
    assert_eq!(missing_job.status, 404);

    let live_job = map_log_create_error("job job-0000000000000003 is already live", true);
    assert_eq!(live_job.status, 409);

    let req_conflict = map_log_create_error(
        "request_id conflict: existing=job-0000000000000001, requested=job-0000000000000002",
        true,
    );
    assert_eq!(req_conflict.status, 409);

    let expired = map_log_create_error("request expired: now=200 > deadline=100", true);
    assert_eq!(expired.status, 400);
}

#[test]
fn is_authorized_rejects_duplicates_and_unicode_whitespace() {
    let make_req = |headers: Vec<(&str, &str)>| HttpRequest {
        method: "GET".into(),
        path: "/v1/sandboxes".into(),
        query: None,
        headers: headers
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
        body: Vec::new(),
        keep_alive: false,
    };

    assert!(is_authorized(
        &make_req(vec![("Authorization", "Bearer secret-key")]),
        "secret-key"
    ));
    assert!(is_authorized(
        &make_req(vec![("Authorization", "bearer\tsecret-key")]),
        "secret-key"
    ));
    // Duplicate Authorization headers must be rejected even if both carry the right token.
    assert!(!is_authorized(
        &make_req(vec![
            ("Authorization", "Bearer secret-key"),
            ("Authorization", "Bearer secret-key"),
        ]),
        "secret-key"
    ));
    // Non-ASCII Unicode whitespace must not split scheme and token.
    assert!(!is_authorized(
        &make_req(vec![("Authorization", "Bearer\u{00A0}secret-key")]),
        "secret-key"
    ));
    // Trailing garbage token must be rejected.
    assert!(!is_authorized(
        &make_req(vec![("Authorization", "Bearer secret-key extra")]),
        "secret-key"
    ));
}

#[test]
fn gpu_create_rejects_incompatible_fields_before_generic_route_errors() {
    for field in [
        r#""runtime":"bare""#,
        r#""runtime":"vivid""#,
        r#""kind":"workflow""#,
        r#""kind":"image-build""#,
    ] {
        let body = format!(r#"{{{field},"gpu":{{"kind":"L40s","count":1}}}}"#);
        assert!(
            matches!(parse_create_json(&body, &mut ParsedCreate::default()),
            Err(CreateParseError::InvalidRequest(message)) if message.contains("gpu"))
        );
    }
}

#[test]
fn parse_create_request_validates_explicit_job_kind() {
    let make_json_req = |body: &str| HttpRequest {
        method: "POST".into(),
        path: "/v1/sandboxes".into(),
        query: None,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: body.as_bytes().to_vec(),
        keep_alive: false,
    };

    // Omitted and explicit `"sandbox"` both resolve to `JobKind::Sandbox`.
    let omitted = parse_create_request(&make_json_req(r#"{"tier":"on-demand"}"#))
        .expect("omitted kind should succeed");
    assert_eq!(omitted.kind, JobKind::Sandbox);

    let explicit = parse_create_request(&make_json_req(r#"{"kind":"sandbox"}"#))
        .expect("sandbox kind should succeed");
    assert_eq!(explicit.kind, JobKind::Sandbox);

    // `"image-build"` and `"image_build"` return `UnsupportedJobKind` (501) without leaking `JobKind::*`.
    for raw in [
        r#"{"kind":"image-build"}"#,
        r#"{"kind":"image_build"}"#,
        r#"{"kind":"Image-Build"}"#,
    ] {
        match parse_create_request(&make_json_req(raw)) {
            Err(CreateParseError::UnsupportedJobKind(msg)) => {
                assert!(
                    !msg.contains("JobKind::"),
                    "should not leak Rust enum variant in `{msg}`"
                );
                assert!(
                    msg.contains("is not supported on this endpoint"),
                    "unexpected message `{msg}`"
                );
            }
            Ok(_) => panic!("expected UnsupportedJobKind for {raw}"),
            Err(CreateParseError::InvalidRequest(m)) | Err(CreateParseError::InvalidJobKind(m)) => {
                panic!("expected UnsupportedJobKind for {raw}, got {m}");
            }
        }
    }

    for raw in [r#"{"kind":"function"}"#, r#"{"kind":"Workflow"}"#] {
        match parse_create_request(&make_json_req(raw)) {
            Err(CreateParseError::UnsupportedJobKind(msg)) => {
                assert!(!msg.contains("JobKind::"), "leaked enum in `{msg}`");
            }
            _ => panic!("expected UnsupportedJobKind for {raw}"),
        }
    }

    let batch = parse_create_request(&make_json_req(r#"{"tier":"batch","within_ms":5}"#))
        .expect("batch tier should parse");
    assert_eq!(batch.tier, JobTier::Batch);
    assert_eq!(batch.within_ms, Some(Ok(5)));
    assert_eq!(job_tier_str(JobTier::Batch), "batch");

    // Unknown strings and non-strings return `InvalidJobKind` (400).
    for raw in [
        r#"{"kind":"bogus"}"#,
        r#"{"kind":""}"#,
        r#"{"kind":123}"#,
        r#"{"kind":true}"#,
        r#"{"kind":[]}"#,
    ] {
        match parse_create_request(&make_json_req(raw)) {
            Err(CreateParseError::InvalidJobKind(_)) => {}
            Ok(_) => panic!("expected InvalidJobKind for {raw}"),
            Err(CreateParseError::InvalidRequest(m))
            | Err(CreateParseError::UnsupportedJobKind(m)) => {
                panic!("expected InvalidJobKind for {raw}, got {m}");
            }
        }
    }
}

#[test]
fn resume_target_apply_preserves_environment_and_mesh_ids() {
    let mesh_a = rvisor_protocol::MESH_ID_BIT | 11;
    let mesh_b = rvisor_protocol::MESH_ID_BIT | 42;
    let prev = JobCreateRequest {
        record_version: rvisor_protocol::RECORD_VERSION,
        blob_tag: rvisor_protocol::BlobTag::default(),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        shape_class: 0,
        tenant_id: 77,
        request_id: [0x11; 16],
        manifest_digest: [0; 32],
        spec_digest: [0xAA; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms: 60_000,
        flags: rvisor_protocol::CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            rvisor_protocol::PreemptionOutcome::Move,
            false,
        ),
        policy_id: 3,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 19,
        mesh_ids: [mesh_a, mesh_b, 0, 0],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    let target = ResumeTarget {
        prev,
        remembered_worker: 5,
        incarnation: 1,
        stopped: true,
        last_snapshot: Some([0xBB; 32]),
    };
    let incoming = JobCreateRequest {
        request_id: [0x22; 16],
        job_id: JobId::new(0, 9),
        environment_id: 0,
        mesh_ids: [0; 4],
        ..prev
    };
    let applied = target.apply(incoming).expect("apply resume");
    assert_eq!(applied.environment_id, 19);
    assert_eq!(applied.mesh_ids, [mesh_a, mesh_b, 0, 0]);
    assert_eq!(applied.manifest_digest, [0xBB; 32]);
    assert_eq!(applied.affinity_hint.worker_id, 5);
    assert_eq!(applied.expected_incarnation, 1);
}

#[test]
fn gpu_snapshot_and_resume_wait_timeouts_scale_while_cpu_defaults_stay_unchanged() {
    let mut cpu_req = JobCreateRequest {
        record_version: rvisor_protocol::RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 0,
        tenant_id: 1,
        request_id: [1; 16],
        manifest_digest: [0; 32],
        spec_digest: [0; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        deadline_unix_ms: u64::MAX,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    assert_eq!(snapshot_rpc_timeout(None), SNAPSHOT_RPC_TIMEOUT);
    assert_eq!(snapshot_rpc_timeout(Some(&cpu_req)), SNAPSHOT_RPC_TIMEOUT);

    cpu_req.gpu_count = 1;
    assert_eq!(
        snapshot_rpc_timeout(Some(&cpu_req)),
        GPU_SNAPSHOT_RPC_TIMEOUT
    );

    // CPU create/resume and fresh GPU create keep the 10 s default wait.
    assert_eq!(
        default_wait_ready_timeout_ms(DEFAULT_WAIT_TIMEOUT_MS, 0, true),
        DEFAULT_WAIT_TIMEOUT_MS
    );
    assert_eq!(
        default_wait_ready_timeout_ms(DEFAULT_WAIT_TIMEOUT_MS, 1, false),
        DEFAULT_WAIT_TIMEOUT_MS
    );
    // GPU manifest restore/resume raises the default wait to 180 s when un-overridden.
    assert_eq!(
        default_wait_ready_timeout_ms(DEFAULT_WAIT_TIMEOUT_MS, 1, true),
        GPU_RESUME_WAIT_TIMEOUT_MS
    );
    // An explicit server override (e.g. test config) is respected.
    assert_eq!(default_wait_ready_timeout_ms(500, 1, true), 500);
}

#[test]
fn parse_create_request_rejects_removed_and_unknown_fields_and_accepts_command() {
    let make_req = |body: &str, query: Option<&str>| HttpRequest {
        method: "POST".into(),
        path: "/v1/sandboxes".into(),
        query: query.map(str::to_owned),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: body.as_bytes().to_vec(),
        keep_alive: false,
    };

    let ok = parse_create_request(&make_req(r#"{"command":["/bin/echo","hi"]}"#, None))
        .expect("command should parse");
    assert!(ok.inline_given);
    assert_eq!(ok.inline.argv, vec!["/bin/echo", "hi"]);

    for rejected in [
        r#"{"mode":"clone"}"#,
        r#"{"mode":"resume"}"#,
        r#"{"job_id":"job-0000000000000001"}"#,
        r#"{"manifest_digest":"0000000000000000000000000000000000000000000000000000000000000001"}"#,
        r#"{"image_digest":"sha256:abc"}"#,
        r#"{"max_pids":64}"#,
        r#"{"max_open_fds":128}"#,
        r#"{"shape_class":1}"#,
        r#"{"policy_id":2}"#,
        r#"{"argv":["/bin/true"]}"#,
        r#"{"unknown_field":true}"#,
    ] {
        assert!(
            matches!(
                parse_create_request(&make_req(rejected, None)),
                Err(CreateParseError::InvalidRequest(_))
            ),
            "expected InvalidRequest for {rejected}"
        );
    }

    assert!(matches!(
        parse_create_request(&make_req("{}", Some("stream_shell=true"))),
        Err(CreateParseError::InvalidRequest(_))
    ));
}

#[test]
fn snapshot_id_map_roundtrips_deterministic_opaque_ids() {
    let map = SnapshotIdMap::new();
    let digest = [0x42u8; 32];
    let id = map.register(7, digest);
    assert_eq!(id, format_snapshot_id(&digest));
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_SNAP, &id).is_ok(),
        "expected canonical snap-* id, got {id}"
    );
    assert_eq!(map.resolve(7, &id), Some(digest));
    assert_eq!(map.resolve(8, &id), None);
    map.remove(7, &id);
    assert_eq!(map.resolve(7, &id), None);
}

#[test]
fn vivid_cpu_tag_is_parsed_validated_and_rejected_on_non_vivid() {
    let mut parsed = ParsedCreate::default();
    parse_create_json(
        r#"{"runtime":"vivid","cpu_tag":"intel-icelake-v1"}"#,
        &mut parsed,
    )
    .expect("valid vivid cpu_tag");
    assert_eq!(parsed.vivid_cpu_tag.as_deref(), Some("intel-icelake-v1"));

    // Invalid cpu_tag characters (uppercase, spaces, empty) are rejected.
    for bad in [
        r#"{"runtime":"vivid","cpu_tag":""}"#,
        r#"{"runtime":"vivid","cpu_tag":"Intel-IceLake"}"#,
        r#"{"runtime":"vivid","cpu_tag":"bad tag"}"#,
        r#"{"runtime":"vivid","cpu_tag":123}"#,
    ] {
        assert!(
            matches!(
                parse_create_json(bad, &mut ParsedCreate::default()),
                Err(CreateParseError::InvalidRequest(_))
            ),
            "expected InvalidRequest for {bad}"
        );
    }

    // cpu_tag is rejected on rvisor runtime.
    assert!(matches!(
        parse_create_json(
            r#"{"runtime":"warden","cpu_tag":"intel-icelake-v1"}"#,
            &mut ParsedCreate::default()
        ),
        Err(CreateParseError::InvalidRequest(_))
    ));
}
