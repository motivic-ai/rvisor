use rvisor_infra_autoscaler::{
    AutoscalerError, FunctionDiscoveryClient, FunctionDiscoveryError, parse_functions_snapshot,
};
use std::net::SocketAddr;

use crate::harness::{
    MockAction, MockApiServer, fn_json, http_ok_chunked, http_ok_content_length, make_config,
};

#[test]
fn chunked_content_length_and_close_delimited_bodies_decode_cleanly() {
    let body = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json("img-proc", 9, 5555, 1, "on-demand", "rvisor", 2, 0, 10, 0),
    );
    let mid = body.len() / 2;
    let (part1, part2) = body.split_at(mid);

    let close_delimited = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
    );

    let server = MockApiServer::start(vec![
        http_ok_chunked(&[part1, part2]),
        http_ok_content_length(&body),
        MockAction::Raw(close_delimited.into_bytes()),
    ]);

    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let f_chunked = client.fetch().expect("chunked decode");
    let f_cl = client.fetch().expect("content-length decode");
    let f_close = client.fetch().expect("close-delimited decode");

    assert_eq!(f_chunked.len(), 1);
    assert_eq!(f_chunked, f_cl);
    assert_eq!(f_chunked, f_close);
    assert_eq!(f_chunked[0].name, "img-proc");
    assert_eq!(f_chunked[0].queue_object_id, 5555);

    // Also verify chunked response exceeding max_response_bytes is rejected before allocating.
    server.push_action(http_ok_chunked(&[part1, part2]));
    let mut small_cfg = make_config(server.addr(), None);
    small_cfg.max_response_bytes = 32;
    let small_client = FunctionDiscoveryClient::new(small_cfg).expect("valid");
    let err = small_client.fetch().unwrap_err();
    assert!(matches!(
        err,
        FunctionDiscoveryError::ResponseTooLarge { limit: 32 }
    ));
}

#[test]
fn rejects_header_injection_unknown_tier_runtime_and_duplicates() {
    let dummy_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();

    // Header injection via CR/LF in admin_token is rejected at construction.
    for bad_token in [
        "abc\r\nX-Injected: yes",
        "abc\ndef",
        "abc\rdef",
        "abc\0def",
        "",
    ] {
        let err = FunctionDiscoveryClient::new(make_config(dummy_addr, Some(bad_token)))
            .expect_err("must reject unsafe admin_token");
        assert!(matches!(err, FunctionDiscoveryError::InvalidConfig(_)));
    }

    let bad_tier = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json("f1", 1, 100, 1, "preemptible", "rvisor", 1, 0, 4, 0),
    );
    let bad_runtime = format!(
        r#"{{"functions": [{}]}}"#,
        fn_json("f1", 1, 100, 1, "on-demand", "firecracker", 1, 0, 4, 0),
    );
    let duplicate_fn = format!(
        r#"{{"functions": [{}, {}]}}"#,
        fn_json("dup", 7, 100, 1, "on-demand", "rvisor", 1, 0, 4, 0),
        fn_json("dup", 7, 200, 1, "spot", "rvisor", 2, 0, 8, 0),
    );

    let server = MockApiServer::start(vec![
        http_ok_content_length(&bad_tier),
        http_ok_content_length(&bad_runtime),
        http_ok_content_length(&duplicate_fn),
    ]);
    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let err_tier = client.fetch().unwrap_err();
    assert!(matches!(err_tier, FunctionDiscoveryError::Parse(msg) if msg.contains("tier")));

    let err_runtime = client.fetch().unwrap_err();
    assert!(matches!(err_runtime, FunctionDiscoveryError::Parse(msg) if msg.contains("runtime")));

    let err_dup = client.fetch().unwrap_err();
    assert!(matches!(err_dup, FunctionDiscoveryError::Parse(msg) if msg.contains("duplicate")));
}

#[test]
fn optional_fields_may_be_null_or_omitted_and_spec_digest_matches_api_contract() {
    let minimal_body = r#"{
        "functions": [
            {
                "name": "minimal-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "image": null,
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "queue_age_target_ms": null,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let prefixed_digest_body = r#"{
        "functions": [
            {
                "name": "prefixed-digest-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "spec_digest": "sha256:abcd",
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let empty_digest_body = r#"{
        "functions": [
            {
                "name": "empty-digest-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "spec_digest": "",
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let whitespace_digest_body = r#"{
        "functions": [
            {
                "name": "whitespace-digest-fn",
                "tenant_id": 11,
                "revision": 1,
                "current": true,
                "spec_digest": "   ",
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;

    let server = MockApiServer::start(vec![
        http_ok_content_length(minimal_body),
        http_ok_content_length(prefixed_digest_body),
        http_ok_content_length(empty_digest_body),
        http_ok_content_length(whitespace_digest_body),
    ]);
    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let funcs = client.fetch().expect("minimal optional fields");
    assert_eq!(funcs.len(), 1);
    assert_eq!(funcs[0].image, None);
    assert_eq!(funcs[0].spec_digest, None);
    assert_eq!(funcs[0].queue_age_target_ms, None);

    let prefixed = client
        .fetch()
        .expect("sha256:abcd spec_digest must succeed");
    assert_eq!(prefixed.len(), 1);
    assert_eq!(prefixed[0].spec_digest.as_deref(), Some("sha256:abcd"));

    let err_empty = client.fetch().unwrap_err();
    assert!(matches!(err_empty, FunctionDiscoveryError::Parse(msg) if msg.contains("spec_digest")));

    let err_ws = client.fetch().unwrap_err();
    assert!(matches!(err_ws, FunctionDiscoveryError::Parse(msg) if msg.contains("spec_digest")));
}

#[test]
fn rejects_json_nesting_depth_overflow_and_invalid_u64_numbers() {
    let deep = format!("{}{}", "[".repeat(40), "]".repeat(40));
    let err_depth = parse_functions_snapshot(deep.as_bytes()).unwrap_err();
    assert!(matches!(err_depth, FunctionDiscoveryError::Parse(msg) if msg.contains("depth")));

    let u64_overflow = r#"{
        "functions": [
            {
                "name": "overflow-fn",
                "tenant_id": 18446744073709551616,
                "revision": 1,
                "current": true,
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let err_overflow = parse_functions_snapshot(u64_overflow.as_bytes()).unwrap_err();
    assert!(matches!(err_overflow, FunctionDiscoveryError::Parse(msg) if msg.contains("u64")));

    let negative_int = r#"{
        "functions": [
            {
                "name": "neg-fn",
                "tenant_id": -1,
                "revision": 1,
                "current": true,
                "queue_object_id": 202,
                "shape_class": 1,
                "cpu_millis": 500,
                "memory_mib": 256,
                "tier": "on-demand",
                "runtime": "rvisor",
                "target_concurrency": 1,
                "max_concurrency": 1,
                "min_replicas": 0,
                "max_replicas": 4,
                "buffer_replicas": 0,
                "scaleup_window_ms": 0,
                "scaledown_window_ms": 60000,
                "stale_after_ms": 10000,
                "created_at_unix_ms": 1700000000000,
                "updated_at_unix_ms": 1700000000000
            }
        ]
    }"#;
    let err_neg = parse_functions_snapshot(negative_int.as_bytes()).unwrap_err();
    assert!(matches!(err_neg, FunctionDiscoveryError::Parse(msg) if msg.contains("u64")));
}

#[test]
fn rejects_strict_http_header_violations_and_oversized_chunked_trailers() {
    let cl_and_te = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Length: 16\r\n",
        "Transfer-Encoding: chunked\r\n",
        "\r\n",
        "0\r\n\r\n"
    );
    let plus_cl = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Length: +10\r\n",
        "\r\n",
        "0123456789"
    );
    let dup_te = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Transfer-Encoding: chunked\r\n",
        "Transfer-Encoding: chunked\r\n",
        "\r\n",
        "0\r\n\r\n"
    );
    let gzip_chunked_te = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Transfer-Encoding: gzip, chunked\r\n",
        "\r\n",
        "0\r\n\r\n"
    );

    // 1024 trailer lines of 80 bytes each (> 64 KiB cumulative cap) while each single line is tiny.
    let mut oversized_trailers = String::from(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n{\"functions\":[]}\r\n0\r\n",
    );
    let one_trailer = format!("X-Pad: {}\r\n", "a".repeat(71));
    for _ in 0..1024 {
        oversized_trailers.push_str(&one_trailer);
    }
    oversized_trailers.push_str("\r\n");

    let server = MockApiServer::start(vec![
        MockAction::Raw(cl_and_te.as_bytes().to_vec()),
        MockAction::Raw(plus_cl.as_bytes().to_vec()),
        MockAction::Raw(dup_te.as_bytes().to_vec()),
        MockAction::Raw(gzip_chunked_te.as_bytes().to_vec()),
        MockAction::Raw(oversized_trailers.into_bytes()),
    ]);
    let client = FunctionDiscoveryClient::new(make_config(server.addr(), None)).expect("valid");

    let err_conflict = client.fetch().unwrap_err();
    assert!(matches!(
        err_conflict,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("both Transfer-Encoding and Content-Length")
    ));

    let err_plus_cl = client.fetch().unwrap_err();
    assert!(matches!(
        err_plus_cl,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("Content-Length")
    ));

    let err_dup_te = client.fetch().unwrap_err();
    assert!(matches!(
        err_dup_te,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("duplicate Transfer-Encoding")
    ));

    let err_gzip_te = client.fetch().unwrap_err();
    assert!(matches!(
        err_gzip_te,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("unsupported Transfer-Encoding")
    ));

    let err_trailers = client.fetch().unwrap_err();
    assert!(matches!(
        err_trailers,
        FunctionDiscoveryError::HttpProtocol(msg) if msg.contains("trailers exceeded")
    ));
}

#[test]
fn autoscaler_error_conversion_maps_invalid_pool_config_to_invalid_input_with_pool_id() {
    let err = FunctionDiscoveryError::InvalidPoolConfig {
        pool_id: "fn:7:resize:r1".to_owned(),
        message: "min_replicas must be <= max_replicas".to_owned(),
    };
    let converted = AutoscalerError::from(err);
    assert!(matches!(
        converted,
        AutoscalerError::InvalidInput(msg)
            if msg.contains("fn:7:resize:r1") && msg.contains("min_replicas must be <= max_replicas")
    ));
}
