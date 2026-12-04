use super::*;
use crate::api_http::{MAX_JSON_DEPTH, parse_http_status_line};

fn valid_json_body() -> String {
    let m1 = MESH_ID_BIT | 11;
    let m2 = MESH_ID_BIT | 22;
    format!(
        r#"{{"job_id":"1-5","worker_id":42,"tunnel_addr":"127.0.0.1:9001","region_id":7,"epoch":9,"tenant_id":100,"environment_id":200,"network_id":300,"mesh_ids":[{m1},{m2}]}}"#
    )
}

#[test]
fn config_validation_and_debug_redaction() {
    let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let secret = "super-secret-token-xyz-987654";
    let cfg = ApiLocationClientConfig::new(loopback).with_bearer_token(secret);
    assert!(cfg.validate().is_ok());

    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(secret), "bearer token leaked in Debug: {dbg}");
    assert!(
        dbg.contains("<redacted>"),
        "expected redaction marker: {dbg}"
    );

    let client = ApiLocationFetch::new(cfg.clone()).unwrap();
    let client_dbg = format!("{client:?}");
    assert!(
        !client_dbg.contains(secret),
        "bearer token leaked in client Debug: {client_dbg}"
    );

    // IPv6 loopback is allowed.
    let v6_loopback: SocketAddr = "[::1]:8080".parse().unwrap();
    assert!(ApiLocationClientConfig::new(v6_loopback).validate().is_ok());

    // Zero timeouts and max_response_bytes rejected.
    let mut bad = ApiLocationClientConfig::new(loopback);
    bad.connect_timeout = Duration::ZERO;
    assert!(bad.validate().is_err());

    let mut bad = ApiLocationClientConfig::new(loopback);
    bad.io_timeout = Duration::ZERO;
    assert!(bad.validate().is_err());

    let mut bad = ApiLocationClientConfig::new(loopback);
    bad.max_response_bytes = 0;
    assert!(bad.validate().is_err());

    // Invalid base_addr rejected.
    for addr_str in [
        "127.0.0.1:0",
        "0.0.0.0:8080",
        "[::]:8080",
        "[::ffff:0.0.0.0]:8080",
        "224.0.0.1:8080",
        "[ff02::1]:8080",
        "[::ffff:224.0.0.1]:8080",
        "255.255.255.255:8080",
        "[::ffff:255.255.255.255]:8080",
    ] {
        let addr: SocketAddr = addr_str.parse().unwrap();
        assert!(
            ApiLocationClientConfig::new(addr).validate().is_err(),
            "expected invalid base_addr: {addr_str}"
        );
    }

    // Empty and ASCII control-character bearer tokens rejected without leaking the token.
    for bad_tok in [
        "",
        "tok\r\nX-Inject: 1",
        "tok\nline",
        "tok\0nul",
        "tok\r",
        "tok\ttab",
        "tok\x7fdel",
    ] {
        let err = ApiLocationClientConfig::new(loopback)
            .with_bearer_token(bad_tok)
            .validate()
            .unwrap_err();
        if !bad_tok.is_empty() {
            assert!(
                !err.message().contains(bad_tok),
                "error leaked token: {}",
                err.message()
            );
        }
    }
}

#[test]
fn parse_valid_location_ipv4_ipv6_and_extra_fields() {
    let job_id = JobId::new(1, 5);
    let entry = parse_location_entry(job_id, valid_json_body().as_bytes()).unwrap();
    assert_eq!(entry.job_id, job_id);
    assert_eq!(entry.worker_id, 42);
    assert_eq!(entry.worker_addr, "127.0.0.1:9001".parse().unwrap());
    assert_eq!(entry.region_id, 7);
    assert_eq!(entry.epoch, PlacementEpoch(9));
    assert_eq!(entry.tenant_id, 100);
    assert_eq!(entry.environment_id, 200);
    assert_eq!(entry.network_id, 300);
    assert_eq!(
        entry.mesh_ids,
        MeshSet::new(&[MESH_ID_BIT | 11, MESH_ID_BIT | 22]).unwrap()
    );

    // IPv6 tunnel_addr, empty mesh_ids, and extra unknown fields including nested/floats/negatives.
    let body = r#"{
        "job_id": "ignored-mismatched-id",
        "worker_id": 1,
        "tunnel_addr": "[2001:db8::1]:4500",
        "region_id": 65535,
        "epoch": 0,
        "tenant_id": 18446744073709551615,
        "environment_id": 4294967295,
        "network_id": 0,
        "mesh_ids": [],
        "extra_nested": {"a": [1, -2, 3.14, 1e-5, true, false, null, "hi\n\u0041\uD83D\uDE00"]}
    }"#;
    let entry = parse_location_entry(job_id, body.as_bytes()).unwrap();
    assert_eq!(entry.job_id, job_id);
    assert_eq!(entry.worker_addr, "[2001:db8::1]:4500".parse().unwrap());
    assert_eq!(entry.region_id, u16::MAX);
    assert_eq!(entry.tenant_id, u64::MAX);
    assert_eq!(entry.environment_id, u32::MAX);
    assert_eq!(entry.mesh_ids, MeshSet::EMPTY);
}

#[test]
fn parse_rejects_malformed_and_invalid_fields() {
    let job_id = JobId::new(2, 9);

    // Non-object top-level and trailing garbage.
    for bad in [
        "[]",
        "null",
        "42",
        r#""str""#,
        &format!("{} trailing", valid_json_body()),
    ] {
        assert!(
            parse_location_entry(job_id, bad.as_bytes()).is_err(),
            "expected error for: {bad}"
        );
    }

    // Duplicate key on an otherwise complete, valid location object.
    let dup_body = format!(
        "{},\"worker_id\":99}}",
        valid_json_body().trim_end_matches('}')
    );
    let dup_err = parse_location_entry(job_id, dup_body.as_bytes()).unwrap_err();
    assert!(
        dup_err.message().contains("duplicate key"),
        "expected duplicate key error, got: {}",
        dup_err.message()
    );

    // Unescaped control character in an otherwise complete, valid location object.
    let ctrl_body = format!(
        "{},\"extra\":\"line1\nline2\"}}",
        valid_json_body().trim_end_matches('}')
    );
    let ctrl_err = parse_location_entry(job_id, ctrl_body.as_bytes()).unwrap_err();
    assert!(
        ctrl_err.message().contains("control character"),
        "expected control character error, got: {}",
        ctrl_err.message()
    );

    // Deeply nested JSON rejected cleanly without stack overflow.
    let deep = format!(
        "{}1{}",
        "[".repeat(MAX_JSON_DEPTH + 10),
        "]".repeat(MAX_JSON_DEPTH + 10)
    );
    assert!(parse_location_entry(job_id, deep.as_bytes()).is_err());

    // Tunnel address validation.
    for bad_addr in [
        "",
        "not-a-socket-addr",
        "127.0.0.1:0",
        "0.0.0.0:9000",
        "[::]:9000",
        "[::ffff:0.0.0.0]:9000",
        "224.0.0.1:9000",
        "[ff02::1]:9000",
        "[::ffff:224.0.0.1]:9000",
        "255.255.255.255:9000",
        "[::ffff:255.255.255.255]:9000",
    ] {
        let body = format!(
            r#"{{"worker_id":1,"tunnel_addr":"{bad_addr}","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}}"#
        );
        assert!(
            parse_location_entry(job_id, body.as_bytes()).is_err(),
            "expected invalid tunnel_addr: {bad_addr}"
        );
    }

    // Overflow, negative, float, string, MESH_ID_BIT in network_id, invalid mesh_ids.
    let m1 = MESH_ID_BIT | 1;
    let m2 = MESH_ID_BIT | 2;
    let m3 = MESH_ID_BIT | 3;
    let m4 = MESH_ID_BIT | 4;
    let m5 = MESH_ID_BIT | 5;
    for bad in [
        // region_id > u16::MAX
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":65536,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
        // environment_id > u32::MAX
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":4294967296,"network_id":1,"mesh_ids":[]}"#.to_owned(),
        // float for integer
        r#"{"worker_id":1.0,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
        // negative for integer
        r#"{"worker_id":-1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
        // string for integer
        r#"{"worker_id":"1","tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
        // network_id with MESH_ID_BIT set
        format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":{m1},"mesh_ids":[]}}"#),
        // mesh_ids missing MESH_ID_BIT
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[42]}"#.to_owned(),
        // mesh_ids duplicate
        format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m1}]}}"#),
        // mesh_ids > 4
        format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m2},{m3},{m4},{m5}]}}"#),
    ] {
        assert!(
            parse_location_entry(job_id, bad.as_bytes()).is_err(),
            "expected error for: {bad}"
        );
    }
}

#[test]
fn parse_http_status_line_validation() {
    assert_eq!(parse_http_status_line("HTTP/1.1 200 OK").unwrap(), 200);
    assert_eq!(
        parse_http_status_line("HTTP/1.0 404 Not Found").unwrap(),
        404
    );
    assert_eq!(parse_http_status_line("HTTP/1.1 503").unwrap(), 503);

    for bad in [
        "",
        "HTTP/2 200 OK",
        "HTTP/1.9 200 OK",
        "HTTP/1.1 99 Low",
        "HTTP/1.1 600 High",
        "HTTP/1.1 20 OK",
        "HTTP/1.1 +200 OK",
        "HTTP/1.1 abc OK",
        " HTTP/1.1 200 OK",
    ] {
        assert!(
            parse_http_status_line(bad).is_err(),
            "expected invalid status line: {bad:?}"
        );
    }
}
