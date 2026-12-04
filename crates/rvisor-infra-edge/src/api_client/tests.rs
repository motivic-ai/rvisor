use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::blackout::DEFAULT_DATA_PREFIX_48;
use crate::proxy_tier::{
    BalancingPolicy, ExposureMode, HashKeySource, IngressDirectory, IngressResolveError,
    ServicePool,
};

use super::http::HttpResponse;
use super::parsers::{parse_error_envelope, parse_ingress_lookup, parse_location};
use super::service_auth::parse_service_auth_snapshot;
use super::watcher::{
    MIN_VERSION_RETRY_AFTER, WatchedService, clamp_retry_after, parse_directory_version_response,
};
use super::*;

fn location_body(change: &str, replacement: Option<&str>) -> String {
    let fields = [
        ("worker_id", "18446744073709551615"),
        ("tunnel_addr", r#""10.0.0.7:7000""#),
        ("region_id", "65535"),
        ("epoch", "18446744073709551615"),
        ("network_id", "18446744073709551615"),
    ];
    let fields = fields
        .into_iter()
        .filter_map(|(name, original)| {
            let value = if name == change {
                replacement?
            } else {
                original
            };
            Some(format!(r#""{name}":{value}"#))
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{fields}}}")
}

#[test]
fn location_requires_each_field_with_its_wire_type_and_range() {
    let id = JobId::new(3, 4);
    for key in [
        "worker_id",
        "region_id",
        "epoch",
        "network_id",
        "tunnel_addr",
    ] {
        for bad in [None, Some("null"), Some("false")] {
            assert!(
                parse_location(id, location_body(key, bad).as_bytes()).is_err(),
                "{key}: {bad:?}"
            );
        }
    }
    for key in ["worker_id", "region_id", "epoch", "network_id"] {
        for bad in [
            r#""42""#,
            "-1",
            "1.5",
            "1e1",
            "18446744073709551616",
            "1e999",
        ] {
            assert!(
                parse_location(id, location_body(key, Some(bad)).as_bytes()).is_err(),
                "{key}: {bad}"
            );
        }
    }
    assert!(parse_location(id, location_body("region_id", Some("65536")).as_bytes()).is_err());
    let loc = parse_location(id, location_body("", None).as_bytes()).unwrap();
    assert_eq!(loc.worker_id, u64::MAX);
    assert_eq!(loc.region_id, u16::MAX);
    assert_eq!(loc.epoch.0, u64::MAX);
    assert_eq!(loc.network_id, u64::MAX);
}

#[test]
fn location_requires_a_concrete_socket_address() {
    let id = JobId::new(3, 4);
    for (address, valid) in [
        ("10.0.0.7:7000", true),
        ("[2001:db8::7]:65535", true),
        ("0.0.0.0:1", false),
        ("[::]:7", false),
        ("[::1]:0", false),
        ("10.0.0.1:0", false),
        ("10.0.0.1:65536", false),
        ("10.0.0.1", false),
        ("2001:db8::1:80", false),
        ("example.org:7000", false),
    ] {
        let body = location_body("tunnel_addr", Some(&format!(r#""{address}""#)));
        assert_eq!(
            parse_location(id, body.as_bytes()).is_ok(),
            valid,
            "{address}"
        );
    }
}

#[test]
fn location_ignores_unused_fields_and_uses_the_requested_id() {
    let id = JobId::new(3, 4);
    let base = location_body("", None);
    let loc = parse_location(id, base.as_bytes()).unwrap();
    let extra = r#""job_id":18446744073709551616,"mesh_ids":{"x":[1,2,3,4,5]},"tenant_id":"100","environment_id":null,"extra":[1.5,-9223372036854775809,1e308,-1e308]"#;
    let body = format!("{},{extra}}}", base.trim_end_matches('}'));
    assert_eq!(parse_location(id, body.as_bytes()).unwrap(), loc);
    assert_eq!(loc.job_id, id);
}

#[test]
fn location_rejects_non_objects_and_unreadable_json() {
    for body in [
        b"null".as_slice(),
        b"42",
        br#""location""#,
        b"[]",
        b"true",
        b"{",
        &[0xff],
    ] {
        assert!(parse_location(JobId::new(3, 4), body).is_err());
    }
    let base = location_body("", None);
    for unread in [r#""\u+041""#, r#""\u00g1""#, "01", "1e", "+1", "nul"] {
        let body = format!(r#"{},"unread":{unread}}}"#, base.trim_end_matches('}'));
        assert!(
            parse_location(JobId::new(3, 4), body.as_bytes()).is_err(),
            "{unread}"
        );
    }
}

#[test]
fn error_envelope_is_read_beside_a_number_out_of_range() {
    let stamped = br#"{"error":"domain_revoked","extra":1e308,"directory_version":7,"directory_epoch":"0123456789abcdef"}"#;
    assert_eq!(
        parse_error_envelope(stamped).unwrap(),
        (
            "domain_revoked".to_owned(),
            Some((0x0123_4567_89ab_cdef, 7))
        )
    );
    assert_eq!(
        parse_error_envelope(br#"{"error":1e308}"#).unwrap(),
        ("unknown_error".to_owned(), None)
    );
    let bad_stamp =
        br#"{"error":"x","directory_version":1e308,"directory_epoch":"0123456789abcdef"}"#;
    assert!(parse_error_envelope(bad_stamp).is_err());
}

#[test]
fn base64_rfc4648_vectors_and_strict_rejection() {
    let vectors: &[(&[u8], &str)] = &[
        (b"", ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
    ];
    for &(raw, enc) in vectors {
        assert_eq!(base64_encode(raw), enc);
        assert_eq!(base64_decode(enc).unwrap(), raw);
    }

    let all_bytes: Vec<u8> = (0u8..=255u8).collect();
    let encoded = base64_encode(&all_bytes);
    assert_eq!(base64_decode(&encoded).unwrap(), all_bytes);

    // Strict rejections: unpadded, invalid character, non-canonical trailing bits.
    assert!(base64_decode("Zm8").is_err());
    assert!(base64_decode("Zm9$").is_err());
    assert!(base64_decode("Zh==").is_err()); // non-zero low 4 bits before ==
}

#[test]
fn json_roundtrip_and_strict_validation() {
    let raw = br#"{"u":18446744073709551615,"neg":-42,"ok":true,"nil":null,"arr":[1,"a\nb\u0041\ud83d\ude00"]}"#;
    let val = json::parse_bytes(raw).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(obj.get("u").unwrap().as_u64(), Some(u64::MAX));
    assert_eq!(obj.get("ok").unwrap().as_bool(), Some(true));
    let arr = obj.get("arr").unwrap().as_array().unwrap();
    assert_eq!(arr[1].as_str(), Some("a\nbA\u{1F600}"));

    // Trailing garbage, leading zeros, and unescaped controls must fail.
    assert!(json::parse_bytes(br#"{"a":1} extra"#).is_err());
    assert!(json::parse_bytes(br#"{"a":01}"#).is_err());
    assert!(json::parse_bytes(b"\"raw\nnewline\"").is_err());
}

#[test]
fn rfc8446_server_cert_verify_prefix_validation() {
    let sha256_payload = build_tls13_server_cert_verify_payload(&[0xaa; 32]).unwrap();
    assert_eq!(sha256_payload.len(), 130);
    assert!(validate_tls13_server_cert_verify_payload(&sha256_payload).is_ok());

    let sha384_payload = build_tls13_server_cert_verify_payload(&[0xbb; 48]).unwrap();
    assert_eq!(sha384_payload.len(), 146);
    assert!(validate_tls13_server_cert_verify_payload(&sha384_payload).is_ok());

    // Reject wrong length.
    assert!(build_tls13_server_cert_verify_payload(&[0xaa; 16]).is_err());
    assert!(validate_tls13_server_cert_verify_payload(&sha256_payload[..129]).is_err());

    // Reject mutated space prefix.
    let mut bad_space = sha256_payload.clone();
    bad_space[63] = b'!';
    assert!(validate_tls13_server_cert_verify_payload(&bad_space).is_err());

    // Reject client context string instead of server context string.
    let mut client_ctx = Vec::with_capacity(130);
    client_ctx.extend_from_slice(&[0x20; 64]);
    client_ctx.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
    client_ctx.extend_from_slice(&[0xcc; 32]);
    assert!(validate_tls13_server_cert_verify_payload(&client_ctx).is_err());

    // Reject missing NUL separator byte.
    let mut bad_nul = sha256_payload.clone();
    bad_nul[97] = b' ';
    assert!(validate_tls13_server_cert_verify_payload(&bad_nul).is_err());
}

#[test]
fn job_id_parsing_and_debug_redaction() {
    assert_eq!(
        parse_job_id("job-000g00000000001a").unwrap(),
        JobId::new(1, 42)
    );
    assert_eq!(
        parse_job_id("job-zzzg000000000000").unwrap(),
        JobId::new(65535, 0)
    );
    assert!(parse_job_id("1").is_err());
    assert!(matches!(
        parse_job_id("1:42"),
        Err(ApiClientError::InvalidResponse(msg)) if msg.starts_with("invalid job_id: ")
    ));

    let cfg = ApiClientConfig::new("127.0.0.1:8080".parse().unwrap())
        .with_bearer_token("super-secret-bearer")
        .with_signer_token("super-secret-signer");
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("super-secret-bearer"));
    assert!(!dbg.contains("super-secret-signer"));
    assert!(dbg.contains("REDACTED"));

    let cert = FetchedCertMaterial {
        hostname: "app.example.com".into(),
        tenant_id: 7,
        cert_id: 3,
        cert_chain_pem: "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----".into(),
        private_key_bytes: b"TOP_SECRET_PRIVATE_KEY_DER_BYTES".to_vec(),
    };
    let cert_dbg = format!("{cert:?}");
    assert!(!cert_dbg.contains("TOP_SECRET_PRIVATE_KEY"));
    assert!(cert_dbg.contains("REDACTED"));
}

const TEST_EPOCH_HEX: &str = "0123456789abcdef";
const TEST_EPOCH: u64 = 0x0123_4567_89ab_cdef;
const TEST_EPOCH_2: u64 = 0xfedc_ba98_7654_3210;

#[test]
fn parses_single_job_without_network_id() {
    let body = br#"{
        "routable": true,
        "hostname": "job.apps.rvisor.local",
        "directory_epoch": "0123456789abcdef",
        "directory_version": 7,
        "tenant_id": 42,
        "domain_kind": "platform_wildcard",
        "exposure_mode": "shared_proxy",
        "ownership_state": "platform_wildcard",
        "target": {
            "kind": "single_job",
            "job_id": "job-000g00000000000a",
            "port": 8080,
            "tls_mode": "terminate"
        }
    }"#;
    let parsed = parse_ingress_lookup(body, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
    assert_eq!(
        parsed.target,
        ApiIngressTarget::SingleJob(ApiSingleJobTarget {
            job_id: JobId::new(1, 10),
            port: 8080,
            tls_mode: ApiTlsMode::Terminate,
            endpoint: None,
        })
    );
}

#[test]
fn parses_rvisor_infra_api_routes_m5_replica_ready_payload() {
    let body = br#"{
        "routable": true,
        "hostname": "svc.apps.rvisor.local",
        "directory_epoch": "0123456789abcdef",
        "directory_version": 7,
        "tenant_id": 42,
        "domain_kind": "platform_wildcard",
        "exposure_mode": "shared_proxy",
        "cert_id": 1,
        "cert_tenant_id": 0,
        "ownership_state": "platform_wildcard",
        "target": {
            "kind": "replica_pool",
            "service_id": "svc-42",
            "tenant_id": 42,
            "network_id": 42,
            "balancing_policy": {
                "kind": "bounded_consistent_hash",
                "key": "client_ip",
                "load_bound": 125
            },
            "scale_from_zero": true,
            "drain_timeout_ms": 5000,
            "replicas": [
                {
                    "job_id": "job-000g00000000000a",
                    "endpoint": "127.0.0.1:8080",
                    "state": "ready",
                    "reported_load_score": 150
                },
                {
                    "job_id": "job-000g00000000000b",
                    "endpoint": "127.0.0.1:8081",
                    "state": "draining",
                    "reported_load_score": 900
                }
            ]
        }
    }"#;
    let parsed = parse_ingress_lookup(body, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
    assert!(parsed.routable);
    assert_eq!(parsed.directory_epoch, TEST_EPOCH);
    assert_eq!(parsed.directory_version, 7);
    match parsed.target {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(pool.replicas.len(), 2);
            assert_eq!(pool.replicas[0].state, ApiReplicaState::Healthy);
            assert_eq!(pool.replicas[0].reported_load_score, Some(150));
            assert_eq!(pool.replicas[1].state, ApiReplicaState::Draining);
        }
        other => panic!("expected replica_pool, got {other:?}"),
    }
}

#[test]
fn parses_rvisor_infra_api_bounded_consistent_hash_default_key() {
    let body = br#"{
        "routable": true,
        "hostname": "bch.apps.rvisor.local",
        "directory_epoch": "0123456789abcdef",
        "directory_version": 8,
        "tenant_id": 10,
        "domain_kind": "platform_wildcard",
        "exposure_mode": "shared_proxy",
        "cert_id": 1,
        "cert_tenant_id": 0,
        "ownership_state": "platform_wildcard",
        "target": {
            "kind": "replica_pool",
            "service_id": "svc-bch",
            "tenant_id": 10,
            "balancing_policy": {
                "kind": "bounded_consistent_hash",
                "key": "default",
                "load_bound": 125
            },
            "scale_from_zero": false,
            "drain_timeout_ms": 10000,
            "replicas": []
        }
    }"#;
    let parsed = parse_ingress_lookup(body, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
    match parsed.target {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(
                pool.balancing_policy,
                BalancingPolicy::BoundedConsistentHash {
                    key_source: HashKeySource::ClientAddr,
                    load_bound_pct: 125,
                }
            );
        }
        other => panic!("expected replica_pool, got {other:?}"),
    }
}

fn feed_cfg() -> ServiceAuthFeedConfig {
    ServiceAuthFeedConfig::new(
        ApiClientConfig::new("127.0.0.1:9".parse().unwrap()),
        "web",
        10,
    )
}

#[test]
fn parses_issue_278_service_auth_snapshot_and_refuses_foreign_ones() {
    let salt = "00112233445566778899aabbccddeeff";
    let hash = "ab".repeat(32);
    let body = |svc: &str, tenant: u64, scheme: &str, salt: &str| {
        format!(
            r#"{{"auth_mode":"bearer_token","auth_required":true,"directory_version":41,"max_age_ms":5000,"service_id":"{svc}","tenant_id":{tenant},"token_hash":"{scheme}","token_version":7,"tokens":[{{"hash_hex":"{hash}","salt_hex":"{salt}","token_id":"0123456789abcdef01234567"}}]}}"#
        )
    };
    let t0 = Instant::now();
    let snap = parse_service_auth_snapshot(
        body("web", 10, SERVICE_TOKEN_HASH_SCHEME, salt).as_bytes(),
        &feed_cfg(),
        t0,
    )
    .expect("parse snapshot");
    assert!(snap.auth_required);
    assert_eq!(snap.max_age, Duration::from_millis(5000));
    assert_eq!(snap.fetched_at, t0);
    assert_eq!(snap.tokens.len(), 1);
    assert_eq!(snap.tokens[0].token_id, "0123456789abcdef01234567");
    assert_eq!(snap.tokens[0].salt[1], 0x11);
    assert_eq!(snap.tokens[0].hash, [0xab; 32]);

    for bad in [
        body("other", 10, SERVICE_TOKEN_HASH_SCHEME, salt),
        body("web", 11, SERVICE_TOKEN_HASH_SCHEME, salt),
        body("web", 10, "rvisor-service-token-v2", salt),
        body("web", 10, SERVICE_TOKEN_HASH_SCHEME, "0011"),
        body("web", 10, SERVICE_TOKEN_HASH_SCHEME, &"zz".repeat(16)),
    ] {
        assert!(
            parse_service_auth_snapshot(bad.as_bytes(), &feed_cfg(), t0).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn snapshot_with_max_age_below_the_floor_is_malformed() {
    let body = |ms: u64| {
        format!(
            r#"{{"auth_required":true,"max_age_ms":{ms},"service_id":"web","tenant_id":10,"token_hash":"rvisor-service-token-v1","tokens":[]}}"#
        )
    };
    let floor = MIN_SERVICE_AUTH_MAX_AGE.as_millis() as u64;
    let t0 = Instant::now();
    for ms in [0, 1, floor - 1] {
        assert!(parse_service_auth_snapshot(body(ms).as_bytes(), &feed_cfg(), t0).is_err());
    }
    assert!(parse_service_auth_snapshot(body(floor).as_bytes(), &feed_cfg(), t0).is_ok());
}

#[test]
fn negative_lookup_cache_stays_bounded() {
    let dir = ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(ApiClientConfig::new("127.0.0.1:9".parse().unwrap()))
            .with_ttls(Duration::from_secs(60), Duration::from_secs(60)),
    );
    let now = Instant::now();
    for i in 0..MAX_CACHED_HOSTS + 500 {
        let key = format!("h{i}.example");
        dir.store_negative_cache(&key, None, IngressResolveError::NotFound, None, now);
    }
    assert_eq!(
        dir.cache_len(),
        MAX_CACHED_HOSTS,
        "unexpired entries: capped"
    );

    // Expired entries are swept to make room.
    let later = now + Duration::from_secs(61);
    dir.store_negative_cache(
        "fresh.example",
        None,
        IngressResolveError::NotFound,
        None,
        later,
    );
    assert_eq!(dir.cache_len(), 1);
}

#[test]
fn parses_replica_pool_hold_settings_and_rejects_invalid_values() {
    let make = |extra: &str| {
        format!(
            r#"{{
                "routable": true,
                "hostname": "hold.apps.rvisor.local",
                "directory_epoch": "{TEST_EPOCH_HEX}",
                "directory_version": 9,
                "tenant_id": 10,
                "domain_kind": "platform_wildcard",
                "exposure_mode": "shared_proxy",
                "cert_id": 1,
                "cert_tenant_id": 0,
                "ownership_state": "platform_wildcard",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-hold",
                    "tenant_id": 10,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    {extra}
                    "replicas": []
                }}
            }}"#
        )
    };

    let parse_pool = |extra: &str| -> Result<ApiReplicaPoolTarget, ApiClientError> {
        let parsed = parse_ingress_lookup(
            make(extra).as_bytes(),
            30_000,
            30_000,
            DEFAULT_DATA_PREFIX_48,
        )?;
        match parsed.target {
            ApiIngressTarget::ReplicaPool(pool) => Ok(pool),
            other => panic!("expected replica_pool, got {other:?}"),
        }
    };

    // Present (including max_held above edge per-service cap: accepted at parse time, clamped by coordinator).
    let present = parse_pool(r#""hold_timeout_ms": 15000, "max_held": 64,"#).unwrap();
    assert_eq!(present.hold_timeout_ms, Some(15_000));
    assert_eq!(present.max_held, Some(64));

    let above_cap = parse_pool(r#""hold_timeout_ms": 120000, "max_held": 2048,"#).unwrap();
    assert_eq!(above_cap.hold_timeout_ms, Some(120_000));
    assert_eq!(above_cap.max_held, Some(2048));

    // Absent.
    let absent = parse_pool("").unwrap();
    assert_eq!(absent.hold_timeout_ms, None);
    assert_eq!(absent.max_held, None);

    // Explicit JSON null.
    let nulls = parse_pool(r#""hold_timeout_ms": null, "max_held": null,"#).unwrap();
    assert_eq!(nulls.hold_timeout_ms, None);
    assert_eq!(nulls.max_held, None);

    // Zero, negative, non-integer, wrong-type, and out-of-range values are rejected.
    for bad in [
        r#""hold_timeout_ms": 0,"#,
        r#""max_held": 0,"#,
        r#""hold_timeout_ms": -0,"#,
        r#""max_held": -0,"#,
        r#""hold_timeout_ms": -1,"#,
        r#""max_held": -1,"#,
        r#""hold_timeout_ms": 1.5,"#,
        r#""hold_timeout_ms": 100.0,"#,
        r#""hold_timeout_ms": 1e3,"#,
        r#""max_held": 2.5,"#,
        r#""max_held": 10.0,"#,
        r#""hold_timeout_ms": true,"#,
        r#""max_held": false,"#,
        r#""hold_timeout_ms": 18446744073709551616,"#,
        r#""max_held": 18446744073709551616,"#,
        r#""max_held": 4294967296,"#,
        r#""max_held": "64","#,
    ] {
        assert!(
            matches!(parse_pool(bad), Err(ApiClientError::InvalidResponse(_))),
            "expected InvalidResponse for `{bad}`"
        );
    }
}

#[test]
fn unreachable_api_is_unavailable_not_unknown() {
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(dead)));
    assert_eq!(
        dir.resolve_hostname("web.example").err(),
        Some(IngressResolveError::Unavailable)
    );
    assert_eq!(dir.cache_len(), 0, "a transient failure is not cached");
}

#[test]
fn wakeup_response_parsing_accepts_202_with_u64_and_rejects_200_or_bad_version() {
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        "127.0.0.1:9".parse().unwrap(),
    )));

    let ok = HttpResponse {
        status: 202,
        body: br#"{"directory_epoch":"0123456789abcdef","directory_version":42}"#.to_vec(),
        retry_after_secs: None,
    };
    assert_eq!(parse_wakeup_response(&ok, &dir), Ok(42));
    assert_eq!(dir.directory_epoch(), Some(TEST_EPOCH));
    assert_eq!(dir.directory_version(), 42);

    // 200 (the old blocking response) is invalid.
    let blocking_200 = HttpResponse {
        status: 200,
        body: br#"{"ready":true,"endpoint":"127.0.0.1:8080","job_id":"job-000g000000000001","directory_epoch":"0123456789abcdef","directory_version":43}"#
            .to_vec(),
        retry_after_secs: None,
    };
    assert!(matches!(
        parse_wakeup_response(&blocking_200, &dir),
        Err(ApiClientError::InvalidResponse(_))
    ));

    // 202 without valid `directory_version` + `directory_epoch` is invalid.
    for bad_body in [
        b"{}".as_slice(),
        br#"{"directory_version":42}"#,
        br#"{"directory_epoch":"0123456789abcde","directory_version":42}"#,
        br#"{"directory_epoch":"0123456789abcdef0","directory_version":42}"#,
        br#"{"directory_epoch":1234567890123456,"directory_version":42}"#,
        br#"{"directory_epoch":"0123456789ABCDEF","directory_version":42}"#,
        br#"{"directory_epoch":"0123456789abcdeg","directory_version":42}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":"42"}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":42.5}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":-1}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":null}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":true}"#,
        b"[]",
    ] {
        let resp = HttpResponse {
            status: 202,
            body: bad_body.to_vec(),
            retry_after_secs: None,
        };
        assert!(
            matches!(
                parse_wakeup_response(&resp, &dir),
                Err(ApiClientError::InvalidResponse(_))
            ),
            "expected InvalidResponse for {}",
            String::from_utf8_lossy(bad_body)
        );
    }

    // Non-2xx returns ApiError with error envelope and updates directory_version.
    let err_503 = HttpResponse {
        status: 503,
        body: br#"{"error":"wakeup_unavailable","directory_epoch":"0123456789abcdef","directory_version":50}"#.to_vec(),
        retry_after_secs: Some(1),
    };
    assert_eq!(
        parse_wakeup_response(&err_503, &dir),
        Err(ApiClientError::ApiError {
            status: 503,
            code: "wakeup_unavailable".into(),
            directory_epoch: Some(TEST_EPOCH),
            directory_version: Some(50),
        })
    );
    assert_eq!(dir.directory_version(), 50);
}

#[test]
fn version_response_parsing_and_retry_after_bounds() {
    assert_eq!(
        parse_directory_version_response(
            br#"{"directory_epoch":"0123456789abcdef","directory_version":9}"#
        ),
        Ok((TEST_EPOCH, 9))
    );
    for bad in [
        b"{}".as_slice(),
        br#"{"directory_version":9}"#,
        br#"{"directory_epoch":"0123456789abcde","directory_version":9}"#,
        br#"{"directory_epoch":"0123456789ABCDEF","directory_version":9}"#,
        br#"{"directory_epoch":"0123456789abcdeg","directory_version":9}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":"9"}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":1.5}"#,
        br#"{"directory_epoch":"0123456789abcdef","directory_version":-2}"#,
    ] {
        assert!(matches!(
            parse_directory_version_response(bad),
            Err(ApiClientError::InvalidResponse(_))
        ));
    }

    assert_eq!(clamp_retry_after(None), Duration::from_secs(1));
    assert_eq!(clamp_retry_after(Some(0)), MIN_VERSION_RETRY_AFTER);
    assert_eq!(clamp_retry_after(Some(2)), Duration::from_secs(2));
    assert_eq!(clamp_retry_after(Some(30)), Duration::from_secs(5));
}

struct TestPoolLookup<'a> {
    hostname: &'a str,
    directory_epoch: u64,
    directory_version: u64,
    service_id: &'a str,
    tenant_id: u64,
    policy: BalancingPolicy,
    scale_from_zero: bool,
    hold_timeout_ms: Option<u64>,
    max_held: Option<u32>,
    replicas: Vec<(JobId, SocketAddr)>,
}

fn make_replica_pool_lookup(spec: TestPoolLookup<'_>) -> ApiIngressLookup {
    ApiIngressLookup {
        routable: true,
        hostname: spec.hostname.to_owned(),
        directory_epoch: spec.directory_epoch,
        directory_version: spec.directory_version,
        tenant_id: spec.tenant_id,
        domain_kind: ApiDomainKind::PlatformWildcard,
        exposure_mode: ExposureMode::SharedProxy,
        cert_id: None,
        cert_tenant_id: None,
        ownership_state: ApiOwnershipState::PlatformWildcard,
        target: ApiIngressTarget::ReplicaPool(ApiReplicaPoolTarget {
            service_id: spec.service_id.to_owned(),
            tenant_id: spec.tenant_id,
            balancing_policy: spec.policy,
            scale_from_zero: spec.scale_from_zero,
            drain_timeout_ms: 5_000,
            hold_timeout_ms: spec.hold_timeout_ms,
            max_held: spec.max_held,
            owner_job_id: None,
            auto_resume: false,
            replicas: spec
                .replicas
                .into_iter()
                .map(|(job_id, endpoint)| ApiReplicaEntry {
                    job_id,
                    endpoint,
                    state: ApiReplicaState::Healthy,
                    reported_load_score: None,
                })
                .collect(),
            variant_routing: None,
        }),
    }
}

#[test]
fn replica_pool_service_ids_are_sorted_and_keep_any_adopted_name() {
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        "127.0.0.1:9".parse().unwrap(),
    )));
    for id in ["svc-b", "job:runner", "svc-a"] {
        let pool = Arc::new(ServicePool::new(
            id.into(),
            7,
            BalancingPolicy::RoundRobin,
            false,
        ));
        dir.adopt_service_pool(pool).expect("adopt");
    }
    assert_eq!(
        dir.replica_pool_service_ids(),
        ["job:runner", "svc-a", "svc-b"]
    );
}

#[test]
fn adopt_service_pool_reconciles_same_arc_and_refuses_duplicate() {
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        "127.0.0.1:9".parse().unwrap(),
    )));

    // Empty service_id is refused.
    let empty_pool = Arc::new(ServicePool::new(
        "   ".into(),
        7,
        BalancingPolicy::RoundRobin,
        false,
    ));
    assert!(matches!(
        dir.adopt_service_pool(empty_pool),
        Err(ApiClientError::InvalidInput(_))
    ));

    let pool = Arc::new(ServicePool::new(
        "svc-adopt".into(),
        7,
        BalancingPolicy::RoundRobin,
        false,
    ));
    dir.adopt_service_pool(Arc::clone(&pool))
        .expect("first adopt succeeds");
    assert!(Arc::ptr_eq(
        &pool,
        &dir.get_service_pool("svc-adopt")
            .expect("adopted pool present")
    ));

    // A second adoption for the same service is refused.
    let dup = Arc::new(ServicePool::new(
        "svc-adopt".into(),
        7,
        BalancingPolicy::RoundRobin,
        false,
    ));
    assert!(matches!(
        dir.adopt_service_pool(dup),
        Err(ApiClientError::InvalidInput(_))
    ));

    let ep1: SocketAddr = "127.0.0.1:18081".parse().unwrap();
    let ep2: SocketAddr = "127.0.0.1:18082".parse().unwrap();
    let lookup1 = make_replica_pool_lookup(TestPoolLookup {
        hostname: "adopt.apps.rvisor.local",
        directory_epoch: TEST_EPOCH,
        directory_version: 1,
        service_id: "svc-adopt",
        tenant_id: 7,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: true,
        hold_timeout_ms: Some(2_500),
        max_held: Some(12),
        replicas: vec![(JobId::new(1, 1), ep1)],
    });
    let resolved1 = dir
        .apply_lookup_to_cache("adopt.apps.rvisor.local", lookup1)
        .expect("apply lookup 1");
    assert!(Arc::ptr_eq(&pool, &resolved1.pool));
    assert!(Arc::ptr_eq(
        &pool,
        &dir.get_service_pool("svc-adopt").unwrap()
    ));
    assert_eq!(pool.policy(), BalancingPolicy::LeastInFlight);
    assert!(pool.scale_from_zero());
    assert_eq!(pool.hold_timeout(), Some(Duration::from_millis(2_500)));
    assert_eq!(pool.max_held(), Some(12));
    assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep1)]);

    // A higher-version lookup swaps members on the exact same Arc.
    let lookup2 = make_replica_pool_lookup(TestPoolLookup {
        hostname: "adopt.apps.rvisor.local",
        directory_epoch: TEST_EPOCH,
        directory_version: 2,
        service_id: "svc-adopt",
        tenant_id: 7,
        policy: BalancingPolicy::RoundRobin,
        scale_from_zero: false,
        hold_timeout_ms: None,
        max_held: None,
        replicas: vec![(JobId::new(1, 2), ep2)],
    });
    let resolved2 = dir
        .apply_lookup_to_cache("adopt.apps.rvisor.local", lookup2)
        .expect("apply lookup 2");
    assert!(Arc::ptr_eq(&pool, &resolved2.pool));
    assert_eq!(pool.policy(), BalancingPolicy::RoundRobin);
    assert!(!pool.scale_from_zero());
    assert_eq!(pool.hold_timeout(), None);
    assert_eq!(pool.max_held(), None);
    assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 2), ep2)]);

    // Adopting a pool for a service that already exists via lookup is also refused.
    let other_lookup = make_replica_pool_lookup(TestPoolLookup {
        hostname: "other.apps.rvisor.local",
        directory_epoch: TEST_EPOCH,
        directory_version: 3,
        service_id: "svc-other",
        tenant_id: 7,
        policy: BalancingPolicy::RoundRobin,
        scale_from_zero: false,
        hold_timeout_ms: None,
        max_held: None,
        replicas: vec![(JobId::new(1, 3), ep1)],
    });
    dir.apply_lookup_to_cache("other.apps.rvisor.local", other_lookup)
        .expect("apply other lookup");
    let late_pool = Arc::new(ServicePool::new(
        "svc-other".into(),
        7,
        BalancingPolicy::RoundRobin,
        false,
    ));
    assert!(matches!(
        dir.adopt_service_pool(late_pool),
        Err(ApiClientError::InvalidInput(_))
    ));
}

#[test]
fn adopt_service_pool_rejects_tenant_mismatch_without_mutating_pool() {
    let api_cfg = ApiClientConfig::new("127.0.0.1:9".parse().unwrap());
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let watcher = DirectoryVersionWatcher::new(api_cfg, Arc::clone(&dir));

    let ep_evil: SocketAddr = "127.0.0.1:19999".parse().unwrap();
    let ep_good: SocketAddr = "127.0.0.1:18080".parse().unwrap();

    let pool = Arc::new(ServicePool::new(
        "svc-guard".into(),
        7,
        BalancingPolicy::RoundRobin,
        false,
    ));
    dir.adopt_service_pool(Arc::clone(&pool)).unwrap();

    // Wrong tenant -> fails closed with NotFound, negative-cached, pool untouched, hostname
    // not registered.
    let wrong_tenant = make_replica_pool_lookup(TestPoolLookup {
        hostname: "evil-tenant.apps.rvisor.local",
        directory_epoch: TEST_EPOCH,
        directory_version: 10,
        service_id: "svc-guard",
        tenant_id: 99,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: true,
        hold_timeout_ms: Some(1_234),
        max_held: Some(5),
        replicas: vec![(JobId::new(9, 1), ep_evil)],
    });
    assert_eq!(
        dir.apply_lookup_to_cache("evil-tenant.apps.rvisor.local", wrong_tenant)
            .err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(
        dir.resolve_hostname_cached("evil-tenant.apps.rvisor.local")
            .and_then(Result::err),
        Some(IngressResolveError::NotFound)
    );
    assert!(pool.eligible_replicas().is_empty());
    assert_eq!(pool.policy(), BalancingPolicy::RoundRobin);
    assert!(!pool.scale_from_zero());
    assert_eq!(pool.hold_timeout(), None);
    assert_eq!(pool.max_held(), None);
    assert!(dir.hostnames_for_service("svc-guard").is_empty());

    // Matching tenant in the same epoch at a lower version than the rejected mismatch still
    // applies cleanly because mismatched lookups never advance applied_version_by_service.
    let good = make_replica_pool_lookup(TestPoolLookup {
        hostname: "good.apps.rvisor.local",
        directory_epoch: TEST_EPOCH,
        directory_version: 5,
        service_id: "svc-guard",
        tenant_id: 7,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: false,
        hold_timeout_ms: None,
        max_held: None,
        replicas: vec![(JobId::new(1, 1), ep_good)],
    });
    let resolved = dir
        .apply_lookup_to_cache("good.apps.rvisor.local", good)
        .expect("matching lookup applies");
    assert!(Arc::ptr_eq(&pool, &resolved.pool));
    assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep_good)]);
    assert_eq!(dir.directory_restarts_observed(), 0);

    let good_v20 = make_replica_pool_lookup(TestPoolLookup {
        hostname: "good.apps.rvisor.local",
        directory_epoch: TEST_EPOCH,
        directory_version: 20,
        service_id: "svc-guard",
        tenant_id: 7,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: false,
        hold_timeout_ms: None,
        max_held: None,
        replicas: vec![(JobId::new(1, 1), ep_good)],
    });
    dir.apply_lookup_to_cache("good.apps.rvisor.local", good_v20)
        .expect("v20 positive lookup applies");
    assert_eq!(dir.directory_version(), 20);
    assert_eq!(dir.directory_restarts_observed(), 0);

    // An older (v15 < v20) mismatching lookup in the same epoch fails closed but must NOT
    // overwrite the newer v20 positive cache entry (`!host_has_newer` guard) or mutate `pool`.
    let stale_wrong_tenant = make_replica_pool_lookup(TestPoolLookup {
        hostname: "good.apps.rvisor.local",
        directory_epoch: TEST_EPOCH,
        directory_version: 15,
        service_id: "svc-guard",
        tenant_id: 99,
        policy: BalancingPolicy::RoundRobin,
        scale_from_zero: true,
        hold_timeout_ms: Some(999),
        max_held: Some(3),
        replicas: vec![(JobId::new(9, 2), ep_evil)],
    });
    assert_eq!(
        dir.apply_lookup_to_cache("good.apps.rvisor.local", stale_wrong_tenant)
            .err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(dir.directory_restarts_observed(), 0);
    let cached = dir
        .resolve_hostname_cached("good.apps.rvisor.local")
        .expect("positive cache entry preserved")
        .expect("must remain positive, not overwritten by older negative entry");
    assert!(Arc::ptr_eq(&pool, &cached.pool));
    assert_eq!(
        dir.cached_lookup("good.apps.rvisor.local")
            .expect("cached raw lookup")
            .directory_version,
        20
    );
    assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep_good)]);
    assert_eq!(pool.policy(), BalancingPolicy::LeastInFlight);
    assert!(!pool.scale_from_zero());

    // Seed a watched service on `watcher` (without spawning its background thread) so we can
    // directly observe `on_directory_restart` when a mismatching lookup carries a new epoch.
    {
        let mut wst = watcher.shared.state.lock().unwrap();
        assert_eq!(wst.restart_gen, 0);
        wst.watched.insert(
            "svc-watched".to_owned(),
            WatchedService {
                deadline: Instant::now() + Duration::from_secs(60),
                refreshed_at: Some(20),
                needs_retry: false,
            },
        );
    }

    // A mismatching lookup with a new epoch still fails closed without mutating `pool`,
    // resets the directory state, and delivers the restart notification to listeners.
    let restart_wrong_tenant = make_replica_pool_lookup(TestPoolLookup {
        hostname: "restart-evil.apps.rvisor.local",
        directory_epoch: TEST_EPOCH_2,
        directory_version: 2,
        service_id: "svc-guard",
        tenant_id: 99,
        policy: BalancingPolicy::RoundRobin,
        scale_from_zero: true,
        hold_timeout_ms: Some(777),
        max_held: Some(2),
        replicas: vec![(JobId::new(9, 3), ep_evil)],
    });
    assert_eq!(
        dir.apply_lookup_to_cache("restart-evil.apps.rvisor.local", restart_wrong_tenant)
            .err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(dir.directory_restarts_observed(), 1);
    assert_eq!(dir.directory_epoch(), Some(TEST_EPOCH_2));
    assert_eq!(dir.directory_version(), 2);
    assert!(
        dir.resolve_hostname_cached("good.apps.rvisor.local")
            .is_none(),
        "old-epoch positive cache entry must be cleared by the restart"
    );
    assert_eq!(
        dir.resolve_hostname_cached("restart-evil.apps.rvisor.local")
            .and_then(Result::err),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep_good)]);
    assert_eq!(pool.policy(), BalancingPolicy::LeastInFlight);
    assert!(!pool.scale_from_zero());
    assert_eq!(pool.hold_timeout(), None);
    assert_eq!(pool.max_held(), None);
    {
        let wst = watcher.shared.state.lock().unwrap();
        assert_eq!(
            wst.restart_gen, 1,
            "restart notification must be delivered on tenant-mismatch early return"
        );
        let entry = wst
            .watched
            .get("svc-watched")
            .expect("watched entry retained");
        assert_eq!(entry.refreshed_at, None);
        assert!(entry.needs_retry);
    }
}
