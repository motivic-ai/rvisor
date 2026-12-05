//! Unit tests for HTTP wire parsing, RBAC authorization policy, and connection limiting.

use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_infra_svid::SvidRoleKind;

use crate::error::RegistryError;

use super::auth::authorize_request;
use super::client::read_http_response;
use super::{ConnectionLimiter, HttpRequest, MAX_HEADER_BYTES};

fn assert_invalid_data(res: Result<(u16, String, String, Vec<u8>), RegistryError>, substr: &str) {
    let err = res.expect_err("expected InvalidData error");
    match err {
        RegistryError::Io(io_err) => {
            assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
            assert!(
                io_err.to_string().contains(substr),
                "expected error containing {substr:?}, got {io_err:?}"
            );
        }
        other => panic!("expected RegistryError::Io(InvalidData), got {other:?}"),
    }
}

fn req_with_role(method: &str, path: &str, role: Option<SvidRoleKind>) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: None,
        headers: Vec::new(),
        body: Vec::new(),
        peer_role: role,
    }
}

#[test]
fn read_http_response_rejects_transfer_encoding_alone() {
    let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
    let mut cursor = io::Cursor::new(&raw[..]);
    assert_invalid_data(
        read_http_response(&mut cursor),
        "unsupported Transfer-Encoding in registry HTTP response",
    );
}

#[test]
fn read_http_response_rejects_transfer_encoding_with_content_length() {
    let cases: &[&[u8]] = &[
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\nhello",
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nContent-Length: 5\r\n\r\nhello",
    ];
    for raw in cases {
        let mut cursor = io::Cursor::new(*raw);
        assert_invalid_data(
            read_http_response(&mut cursor),
            "unsupported Transfer-Encoding in registry HTTP response",
        );
    }
}

#[test]
fn read_http_response_rejects_conflicting_content_length() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello";
    let mut cursor = io::Cursor::new(&raw[..]);
    assert_invalid_data(
        read_http_response(&mut cursor),
        "conflicting Content-Length headers",
    );
}

#[test]
fn read_http_response_enforces_exact_max_header_bytes() {
    let prefix = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Pad: ";
    let exact_pad = MAX_HEADER_BYTES - prefix.len();
    let mut exact_raw = format!("{prefix}{}\r\n\r\nhello", "a".repeat(exact_pad)).into_bytes();
    let mut exact_cursor = io::Cursor::new(&exact_raw[..]);
    let (status, reason, _ct, body) =
        read_http_response(&mut exact_cursor).expect("exact MAX_HEADER_BYTES should succeed");
    assert_eq!(status, 200);
    assert_eq!(reason, "OK");
    assert_eq!(body, b"hello");

    exact_raw.clear();
    let over_raw = format!("{prefix}{}\r\n\r\nhello", "a".repeat(exact_pad + 1)).into_bytes();
    let mut over_cursor = io::Cursor::new(&over_raw[..]);
    assert_invalid_data(
        read_http_response(&mut over_cursor),
        "HTTP response headers exceed limit",
    );
}

#[test]
fn rbac_allows_plaintext_and_all_read_endpoints() {
    let read_paths = [
        "/healthz",
        "/v1/version",
        "/v1/templates/app",
        "/v1/images",
        "/v1/images/ubuntu-latest",
        "/v1/snapshots",
        "/v1/snapshots/snap-1",
        "/v1/builds",
        "/v1/builds/1.0.0",
        "/v1/families",
        "/v1/profiles",
        "/v1/replication/status",
    ];
    let roles = [
        None,
        Some(SvidRoleKind::Api),
        Some(SvidRoleKind::Scheduler),
        Some(SvidRoleKind::Worker),
        Some(SvidRoleKind::Autoscaler),
    ];

    for path in read_paths {
        for role in roles {
            assert!(
                authorize_request(&req_with_role("GET", path, role)).is_ok(),
                "GET {path} should be allowed for {role:?}"
            );
        }
    }

    // Plaintext mode allows mutations for local/test setups.
    assert!(authorize_request(&req_with_role("POST", "/v1/gc/run", None)).is_ok());
}

#[test]
fn rbac_enforces_control_plane_vs_worker_vs_readonly_roles() {
    let api_only_mutations = [
        ("POST", "/v1/gc/run"),
        ("POST", "/v1/gc/families/run"),
        ("POST", "/v1/regions/us-east-1/state"),
        ("POST", "/v1/regions/us-east-1/evacuate"),
        ("POST", "/v1/builds/2.0.0"),
        ("POST", "/v1/builds/2.0.0/active"),
        ("DELETE", "/v1/builds/2.0.0"),
        ("POST", "/v1/templates/app"),
        ("POST", "/v1/templates/app/upgrade"),
        ("POST", "/v1/templates/app/pin"),
        ("DELETE", "/v1/templates/app"),
        ("PUT", "/v1/images/ubuntu-latest"),
        ("DELETE", "/v1/images/ubuntu-latest"),
        ("POST", "/v1/snapshots/snap-1"),
        ("PUT", "/v1/snapshots/test-foo"),
        ("DELETE", "/v1/snapshots/snap-1"),
        ("DELETE", "/v1/families/1/base_image"),
        ("PUT", "/v1/profiles"),
        ("DELETE", "/v1/profiles"),
    ];

    for (method, path) in api_only_mutations {
        assert!(
            authorize_request(&req_with_role(method, path, Some(SvidRoleKind::Api))).is_ok(),
            "Api must be allowed {method} {path}"
        );
        for denied in [
            SvidRoleKind::Worker,
            SvidRoleKind::Autoscaler,
            SvidRoleKind::Scheduler,
        ] {
            let resp = authorize_request(&req_with_role(method, path, Some(denied)))
                .expect_err(&format!("{denied:?} must be denied {method} {path}"));
            assert_eq!(resp.status, 403);
            assert_eq!(resp.content_type, "application/json");
            let body = String::from_utf8_lossy(&resp.body);
            assert!(body.contains("\"error\""), "expected JSON error: {body}");
        }
    }

    let worker_allowed_mutations = [
        ("POST", "/v1/families"),
        ("POST", "/v1/families/42/snapshots"),
        ("DELETE", "/v1/families/42/snapshots/010203"),
        ("DELETE", "/v1/families/42/snapshots/d/010203"),
        ("DELETE", "/v1/families/42/snapshots/i/010203"),
    ];
    for (method, path) in worker_allowed_mutations {
        assert!(
            authorize_request(&req_with_role(method, path, Some(SvidRoleKind::Api))).is_ok(),
            "Api must be allowed {method} {path}"
        );
        assert!(
            authorize_request(&req_with_role(method, path, Some(SvidRoleKind::Worker))).is_ok(),
            "Worker must be allowed {method} {path}"
        );
        for denied in [SvidRoleKind::Autoscaler, SvidRoleKind::Scheduler] {
            let resp = authorize_request(&req_with_role(method, path, Some(denied)))
                .expect_err(&format!("{denied:?} must be denied {method} {path}"));
            assert_eq!(resp.status, 403);
        }
    }

    // Extra nested path segments must not bypass family-snapshot RBAC checks.
    assert_eq!(
        authorize_request(&req_with_role(
            "DELETE",
            "/v1/families/42/snapshots/abc/extra",
            Some(SvidRoleKind::Worker)
        ))
        .unwrap_err()
        .status,
        403
    );
}

#[test]
fn connection_limiter_bounds_slots_and_drains_on_drop() {
    let limiter = Arc::new(ConnectionLimiter::new(2));
    let p1 = limiter.try_acquire().expect("slot 1");
    let p2 = limiter.try_acquire().expect("slot 2");
    assert_eq!(limiter.active(), 2);
    assert!(limiter.try_acquire().is_none(), "slot 3 must be rejected");

    let limiter_bg = Arc::clone(&limiter);
    let waiter = thread::spawn(move || {
        limiter_bg.wait_for_drain(Duration::from_secs(2));
        limiter_bg.active()
    });

    drop(p1);
    assert_eq!(limiter.active(), 1);
    let p3 = limiter.try_acquire().expect("slot freed after p1 drop");
    drop(p2);
    drop(p3);

    assert_eq!(waiter.join().unwrap(), 0);
}
