use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use rvisor_protocol::JobId;

use crate::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
use crate::proxy_tier::{BalancingPolicy, IngressDirectory, ReplicaHealth, ServicePool};

use super::auto_resume::{
    ReadyMemberActivation, ReadyMemberEndpoint, build_sandbox_resume_body,
    parse_sandbox_resume_response, sandbox_resume_path,
};
use super::http::HttpResponse;
use super::parsers::parse_ingress_lookup;
use super::*;

const TEST_EPOCH_HEX: &str = "0123456789abcdef";
const TEST_EPOCH: u64 = 0x0123_4567_89ab_cdef;

fn dummy_directory() -> ApiIngressDirectory {
    ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        "127.0.0.1:9".parse().unwrap(),
    )))
}

fn lookup_json(service_id: &str, version: u64, top_extra: &str, target_extra: &str) -> String {
    format!(
        r#"{{
            "routable": true,
            "hostname": "{service_id}.apps.rvisor.test",
            "directory_epoch": "{TEST_EPOCH_HEX}",
            "directory_version": {version},
            "tenant_id": 42,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "ownership_state": "platform_wildcard",
            {top_extra}
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "balancing_policy": "round_robin",
                "scale_from_zero": false,
                {target_extra}
                "replicas": []
            }}
        }}"#
    )
}

#[test]
fn lookup_parses_auto_resume_with_owner_job_id_variants_and_enables_scale_from_zero() {
    let job_id = JobId::new(1, 77);
    let job_str = job_id.to_string();

    for (case, top_extra, target_extra) in [
        (
            "target.owner_job_id",
            String::new(),
            format!(r#""owner_job_id": "{job_str}", "auto_resume": true,"#),
        ),
        (
            "target.resume_job_id",
            String::new(),
            format!(r#""resume_job_id": "{job_str}", "auto_resume": true,"#),
        ),
        (
            "top_level.owner_job_id",
            format!(r#""owner_job_id": "{job_str}","#),
            r#""auto_resume": true,"#.to_owned(),
        ),
    ] {
        let body = lookup_json("tunnel-abc", 1, &top_extra, &target_extra);
        let parsed = parse_ingress_lookup(body.as_bytes(), 30_000, 30_000, DEFAULT_DATA_PREFIX_48)
            .unwrap_or_else(|e| panic!("{case}: parse failed: {e}"));

        match &parsed.target {
            ApiIngressTarget::ReplicaPool(pool) => {
                assert!(pool.auto_resume, "{case}: auto_resume should be true");
                assert_eq!(pool.owner_job_id, Some(job_id), "{case}: owner_job_id");
                assert!(!pool.scale_from_zero, "{case}: raw scale_from_zero");
            }
            other => panic!("{case}: expected ReplicaPool, got {other:?}"),
        }

        let dir = dummy_directory();
        let resolved = dir
            .apply_lookup_to_cache("tunnel-abc.apps.rvisor.test", parsed)
            .expect("apply lookup");
        assert!(
            resolved.pool.scale_from_zero(),
            "{case}: effective scale_from_zero must be auto-enabled"
        );
        assert_eq!(
            dir.auto_resume_target("tunnel-abc"),
            Some(AutoResumeTarget {
                job_id,
                tenant_id: 42,
            }),
            "{case}: auto_resume_target registered"
        );
    }
}

#[test]
fn lookup_rejects_auto_resume_without_owner_job_id() {
    for target_extra in [
        r#""auto_resume": true,"#,
        r#""owner_job_id": null, "auto_resume": true,"#,
        r#""resume_job_id": null, "auto_resume": true,"#,
    ] {
        let body = lookup_json("tunnel-missing-owner", 1, "", target_extra);
        let err = parse_ingress_lookup(body.as_bytes(), 30_000, 30_000, DEFAULT_DATA_PREFIX_48)
            .expect_err("auto_resume without owner_job_id must fail closed");
        assert_eq!(
            err,
            ApiClientError::InvalidResponse("`auto_resume` requires `owner_job_id`".into())
        );
    }
}

#[test]
fn lookup_clears_auto_resume_target_when_disabled_and_manual_registration_works() {
    let job_id = JobId::new(1, 88);
    let dir = dummy_directory();

    let enabled_body = lookup_json(
        "tunnel-toggle",
        1,
        "",
        &format!(r#""owner_job_id": "{job_id}", "auto_resume": true,"#),
    );
    let enabled = parse_ingress_lookup(
        enabled_body.as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    let resolved = dir
        .apply_lookup_to_cache("tunnel-toggle.apps.rvisor.test", enabled)
        .unwrap();
    assert!(resolved.pool.scale_from_zero());
    assert_eq!(
        dir.auto_resume_target("tunnel-toggle"),
        Some(AutoResumeTarget {
            job_id,
            tenant_id: 42,
        })
    );

    // Subsequent lookup disables auto_resume -> clears target and turns off scale_from_zero.
    let disabled_body = lookup_json(
        "tunnel-toggle",
        2,
        "",
        &format!(r#""owner_job_id": "{job_id}", "auto_resume": false,"#),
    );
    let disabled = parse_ingress_lookup(
        disabled_body.as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    let resolved2 = dir
        .apply_lookup_to_cache("tunnel-toggle.apps.rvisor.test", disabled)
        .unwrap();
    assert!(!resolved2.pool.scale_from_zero());
    assert_eq!(dir.auto_resume_target("tunnel-toggle"), None);

    // Direct register / clear API.
    let manual = AutoResumeTarget {
        job_id,
        tenant_id: 42,
    };
    dir.register_auto_resume_target("tunnel-manual", manual);
    assert_eq!(dir.auto_resume_target("tunnel-manual"), Some(manual));
    dir.clear_auto_resume_target("tunnel-manual");
    assert_eq!(dir.auto_resume_target("tunnel-manual"), None);
}

#[test]
fn replica_pool_service_ids_excludes_auto_resume_job_tunnels() {
    let job_id = JobId::new(1, 99);
    let dir = dummy_directory();

    let normal_body = lookup_json("svc-normal", 1, "", r#""scale_from_zero": true,"#);
    let normal = parse_ingress_lookup(
        normal_body.as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("svc-normal.apps.rvisor.test", normal)
        .unwrap();

    let tunnel_body = lookup_json(
        "tunnel-paused",
        2,
        "",
        &format!(r#""owner_job_id": "{job_id}", "auto_resume": true,"#),
    );
    let tunnel = parse_ingress_lookup(
        tunnel_body.as_bytes(),
        30_000,
        30_000,
        DEFAULT_DATA_PREFIX_48,
    )
    .unwrap();
    dir.apply_lookup_to_cache("tunnel-paused.apps.rvisor.test", tunnel)
        .unwrap();

    assert_eq!(dir.replica_pool_service_ids(), vec!["svc-normal"]);
}

#[test]
fn sandbox_resume_path_and_body_are_canonical() {
    let job_id = JobId::new(1, 123);
    assert_eq!(
        sandbox_resume_path(job_id),
        format!("/internal/v1/sandboxes/{job_id}/resume?wait=false")
    );
    assert_eq!(build_sandbox_resume_body(None), r#"{"wait":false}"#);
    assert_eq!(build_sandbox_resume_body(Some("")), r#"{"wait":false}"#);
    assert_eq!(build_sandbox_resume_body(Some("   ")), r#"{"wait":false}"#);
    assert_eq!(
        build_sandbox_resume_body(Some("tunnel-abc")),
        r#"{"service_id":"tunnel-abc","wait":false}"#
    );
}

#[test]
fn parse_sandbox_resume_response_handles_2xx_idempotent_409_and_errors() {
    let dir = dummy_directory();
    let job_id = JobId::new(1, 123);

    // 200 / 201 / 202 succeed and observe optional directory stamp.
    for (status, ver) in [(200, 10u64), (201, 11), (202, 12)] {
        let resp = HttpResponse {
            status,
            body: format!(
                r#"{{"status":"starting","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
            )
            .into_bytes(),
            retry_after_secs: None,
        };
        assert_eq!(
            parse_sandbox_resume_response(&resp, &dir, Some("tunnel-abc"), Some(job_id)),
            Ok(None)
        );
        assert_eq!(dir.directory_epoch(), Some(TEST_EPOCH));
        assert_eq!(dir.directory_version(), ver);
    }

    // 202 without directory stamp also succeeds.
    let no_stamp = HttpResponse {
        status: 202,
        body: br#"{"state":"starting"}"#.to_vec(),
        retry_after_secs: None,
    };
    assert_eq!(
        parse_sandbox_resume_response(&no_stamp, &dir, Some("tunnel-abc"), Some(job_id)),
        Ok(None)
    );

    // 409 already_live (with or without message) is idempotent Ok(None).
    for body in [
        format!(
            r#"{{"error":"already_live","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":13}}"#
        ),
        format!(
            r#"{{"error":"conflict","message":"sandbox is already live","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":14}}"#
        ),
        format!(
            r#"{{"error":"conflict","message":"Sandbox is ALREADY RUNNING","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":15}}"#
        ),
    ] {
        let resp = HttpResponse {
            status: 409,
            body: body.into_bytes(),
            retry_after_secs: None,
        };
        assert_eq!(
            parse_sandbox_resume_response(&resp, &dir, Some("tunnel-abc"), Some(job_id)),
            Ok(None)
        );
    }
    assert_eq!(dir.directory_version(), 15);

    // 409 not_resumable / resume_conflict / unrelated conflict fail fast with ApiError.
    for (body, expected_code) in [
        (
            format!(
                r#"{{"error":"not_resumable","message":"sandbox exited","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":16}}"#
            ),
            "not_resumable",
        ),
        (
            format!(
                r#"{{"error":"resume_conflict","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":17}}"#
            ),
            "resume_conflict",
        ),
        (
            format!(
                r#"{{"error":"conflict","message":"snapshot missing","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":18}}"#
            ),
            "conflict",
        ),
    ] {
        let resp = HttpResponse {
            status: 409,
            body: body.into_bytes(),
            retry_after_secs: None,
        };
        assert_eq!(
            parse_sandbox_resume_response(&resp, &dir, Some("tunnel-abc"), Some(job_id)),
            Err(ApiClientError::ApiError {
                status: 409,
                code: expected_code.to_owned(),
                directory_epoch: Some(TEST_EPOCH),
                directory_version: Some(dir.directory_version()),
            })
        );
    }
    assert_eq!(dir.directory_version(), 18);

    // 404 and 500 fail fast with ApiError and observe directory stamp.
    for (status, code, ver) in [(404, "not_found", 19u64), (500, "internal_error", 20)] {
        let resp = HttpResponse {
            status,
            body: format!(
                r#"{{"error":"{code}","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
            )
            .into_bytes(),
            retry_after_secs: None,
        };
        assert_eq!(
            parse_sandbox_resume_response(&resp, &dir, Some("tunnel-abc"), Some(job_id)),
            Err(ApiClientError::ApiError {
                status,
                code: code.to_owned(),
                directory_epoch: Some(TEST_EPOCH),
                directory_version: Some(ver),
            })
        );
        assert_eq!(dir.directory_version(), ver);
    }
}

#[test]
fn parse_sandbox_resume_response_extracts_inline_ready_member_variants() {
    let dir = dummy_directory();
    let job_id = JobId::new(1, 200);
    let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

    // Nested `ready_member` on 202 with fallback service_id & job_id.
    let nested_resp = HttpResponse {
        status: 202,
        body: format!(
            r#"{{"state":"running","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":21,"ready_member":{{"endpoint":"{addr}","tenant_id":42}}}}"#
        )
        .into_bytes(),
        retry_after_secs: None,
    };
    assert_eq!(
        parse_sandbox_resume_response(&nested_resp, &dir, Some("tunnel-inline"), Some(job_id)),
        Ok(Some(ReadyMemberActivation {
            service_id: "tunnel-inline".to_owned(),
            job_id,
            endpoint: ReadyMemberEndpoint::Addr(addr),
            tenant_id: Some(42),
            directory_epoch: Some(TEST_EPOCH),
            directory_version: Some(21),
        }))
    );

    // Top-level `port` on 200 with explicit service_id & job_id.
    let top_port_resp = HttpResponse {
        status: 200,
        body: format!(
            r#"{{"state":"running","service_id":"tunnel-explicit","job_id":"{job_id}","port":9090,"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":22}}"#
        )
        .into_bytes(),
        retry_after_secs: None,
    };
    assert_eq!(
        parse_sandbox_resume_response(&top_port_resp, &dir, None, None),
        Ok(Some(ReadyMemberActivation {
            service_id: "tunnel-explicit".to_owned(),
            job_id,
            endpoint: ReadyMemberEndpoint::Port(9090),
            tenant_id: None,
            directory_epoch: Some(TEST_EPOCH),
            directory_version: Some(22),
        }))
    );

    // Idempotent 409 already_live with inline `ready_member`.
    let live_409 = HttpResponse {
        status: 409,
        body: format!(
            r#"{{"error":"already_live","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":23,"ready_member":{{"endpoint":"{addr}"}}}}"#
        )
        .into_bytes(),
        retry_after_secs: None,
    };
    assert_eq!(
        parse_sandbox_resume_response(&live_409, &dir, Some("tunnel-409"), Some(job_id)),
        Ok(Some(ReadyMemberActivation {
            service_id: "tunnel-409".to_owned(),
            job_id,
            endpoint: ReadyMemberEndpoint::Addr(addr),
            tenant_id: None,
            directory_epoch: Some(TEST_EPOCH),
            directory_version: Some(23),
        }))
    );

    // Missing service_id (and fallback None) or malformed endpoint returns Ok(None) safely.
    let no_svc = HttpResponse {
        status: 200,
        body: format!(r#"{{"endpoint":"{addr}"}}"#).into_bytes(),
        retry_after_secs: None,
    };
    assert_eq!(
        parse_sandbox_resume_response(&no_svc, &dir, None, Some(job_id)),
        Ok(None)
    );
    let bad_ep = HttpResponse {
        status: 200,
        body: br#"{"endpoint":"not-a-socket-addr"}"#.to_vec(),
        retry_after_secs: None,
    };
    assert_eq!(
        parse_sandbox_resume_response(&bad_ep, &dir, Some("tunnel-bad"), Some(job_id)),
        Ok(None)
    );
}

#[test]
fn activate_ready_member_enforces_invariants_and_notifies_listeners() {
    let dir = dummy_directory();
    let job_id = JobId::new(1, 303);
    let wrong_job = JobId::new(1, 304);
    let pool = Arc::new(ServicePool::new(
        "tunnel-direct".to_owned(),
        42,
        BalancingPolicy::RoundRobin,
        true,
    ));
    dir.adopt_service_pool(Arc::clone(&pool)).unwrap();
    dir.register_auto_resume_target(
        "tunnel-direct",
        AutoResumeTarget {
            job_id,
            tenant_id: 42,
        },
    );

    let fired = Arc::new(Mutex::new(Vec::<String>::new()));
    let fired_bg = Arc::clone(&fired);
    dir.register_activation_listener(Arc::new(move |svc| {
        fired_bg.lock().unwrap().push(svc.to_owned());
    }));

    // Empty service_id & port 0 fail with InvalidInput.
    assert!(matches!(
        dir.activate_ready_member_port("", job_id, 8080),
        Err(ApiClientError::InvalidInput(_))
    ));
    assert!(matches!(
        dir.activate_ready_member_port("tunnel-direct", job_id, 0),
        Err(ApiClientError::InvalidInput(_))
    ));
    assert!(matches!(
        dir.activate_ready_member_endpoint("tunnel-direct", job_id, "127.0.0.1:0".parse().unwrap()),
        Err(ApiClientError::InvalidInput(_))
    ));

    // Unknown service fails closed with 404.
    assert!(matches!(
        dir.activate_ready_member_port("unknown-svc", job_id, 8080),
        Err(ApiClientError::ApiError { status: 404, ref code, .. }) if code == "service_not_found"
    ));

    // Tenant mismatch fails closed with 403.
    assert!(matches!(
        dir.activate_ready_member(ReadyMemberActivation {
            service_id: "tunnel-direct".to_owned(),
            job_id,
            endpoint: ReadyMemberEndpoint::Port(8080),
            tenant_id: Some(99),
            directory_epoch: Some(TEST_EPOCH),
            directory_version: Some(5),
        }),
        Err(ApiClientError::ApiError { status: 403, ref code, .. }) if code == "tenant_mismatch"
    ));

    // Job mismatch fails closed with 403.
    assert!(matches!(
        dir.activate_ready_member_port("tunnel-direct", wrong_job, 8080),
        Err(ApiClientError::ApiError { status: 403, ref code, .. }) if code == "job_mismatch"
    ));
    assert_eq!(pool.eligible_replica_count(), 0);
    assert!(fired.lock().unwrap().is_empty());

    // Valid port activation derives IPv6 and notifies listener.
    let ok = dir
        .activate_ready_member(ReadyMemberActivation {
            service_id: "tunnel-direct".to_owned(),
            job_id,
            endpoint: ReadyMemberEndpoint::Port(8080),
            tenant_id: Some(42),
            directory_epoch: Some(TEST_EPOCH),
            directory_version: Some(10),
        })
        .unwrap();
    assert!(ok);
    let expected_addr =
        SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id), 8080));
    assert_eq!(
        pool.replica_snapshot(),
        vec![(job_id, expected_addr, ReplicaHealth::Healthy)]
    );
    assert_eq!(fired.lock().unwrap().as_slice(), &["tunnel-direct"]);

    // Stale version (< 10) is ignored without mutating pool or firing listener.
    let stale = dir
        .activate_ready_member(ReadyMemberActivation {
            service_id: "tunnel-direct".to_owned(),
            job_id,
            endpoint: ReadyMemberEndpoint::Addr("127.0.0.1:7777".parse().unwrap()),
            tenant_id: Some(42),
            directory_epoch: Some(TEST_EPOCH),
            directory_version: Some(9),
        })
        .unwrap();
    assert!(!stale);
    assert_eq!(
        pool.replica_snapshot(),
        vec![(job_id, expected_addr, ReplicaHealth::Healthy)]
    );
    assert_eq!(fired.lock().unwrap().len(), 1);
    assert_eq!(
        dir.get_service_pool("tunnel-direct")
            .unwrap()
            .eligible_replica_count(),
        1
    );
}
