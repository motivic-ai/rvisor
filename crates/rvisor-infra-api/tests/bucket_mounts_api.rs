#![forbid(unsafe_code)]

//! Live HTTP integration tests for `CloudBucketMount` (`mounts` / `bucket_mounts`)
//! on `POST /v1/sandboxes` and `GET /v1/sandboxes/<id>` (Wave 2B #2898).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::LocalDirStore;
use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer, SpecStore};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

struct HttpResp {
    status: u16,
    body: String,
}

fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect to ApiServer");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");

    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(raw.as_bytes()).expect("write request");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("read status");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");

    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read header");
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().expect("content-length");
        }
    }

    let mut buf = vec![0u8; content_len];
    reader.read_exact(&mut buf).expect("read body");
    HttpResp {
        status,
        body: String::from_utf8(buf).expect("UTF-8 response body"),
    }
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let pat = format!(r#""{key}":""#);
    let rest = &body[body.find(&pat)? + pat.len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

fn start_api(api_key: Option<&str>) -> (tempfile::TempDir, ApiServer) {
    let tmp = tempfile::Builder::new()
        .prefix("w2b-bucket-mounts-api-")
        .tempdir()
        .expect("create temp dir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob dir");
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(api_key.map(str::to_owned))
            .with_spec_store(SpecStore::new(Arc::new(store))),
    )
    .expect("start ApiServer");
    (tmp, api)
}

#[test]
fn create_sandbox_with_s3_r2_gcs_mounts_and_inspect_via_get() {
    let (_tmp, api) = start_api(None);
    let addr = api.local_addr();
    let headers = [
        ("Content-Type", "application/json"),
        ("Accept", "application/json"),
    ];

    let create_body = r#"{
        "mounts": {
            "/data": {
                "type": "cloud_bucket",
                "uri": "s3://ml-weights/llama",
                "secret": "aws-ro",
                "read_only": true
            },
            "/r2": {
                "type": "cloud_bucket",
                "uri": "r2://artifacts/runs",
                "secret": "r2-rw",
                "read_only": false,
                "endpoint": "https://acct123.r2.cloudflarestorage.com"
            },
            "/gcs": {
                "type": "cloud_bucket",
                "uri": "gs://outputs-bucket/exp1",
                "read_only": false
            }
        }
    }"#;

    let created = http_request(addr, "POST", "/v1/sandboxes", &headers, create_body);
    assert_eq!(created.status, 201, "create failed: {}", created.body);
    let job_id = extract_json_str(&created.body, "job_id").expect("job_id in create response");
    assert!(
        created.body.contains(r#""bucket_mounts":"#),
        "expected bucket_mounts in create response: {}",
        created.body
    );

    let fetched = http_request(
        addr,
        "GET",
        &format!("/v1/sandboxes/{job_id}"),
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(fetched.status, 200, "get failed: {}", fetched.body);
    assert!(
        fetched.body.contains(r#""mount_path":"/data""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""uri":"s3://ml-weights/llama""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""provider":"s3""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""bucket":"ml-weights""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""prefix":"llama""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""secret_name":"aws-ro""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""read_only":true"#),
        "{}",
        fetched.body
    );

    assert!(
        fetched.body.contains(r#""mount_path":"/r2""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""provider":"r2""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""read_only":false"#),
        "{}",
        fetched.body
    );

    assert!(
        fetched.body.contains(r#""mount_path":"/gcs""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""provider":"gs""#),
        "{}",
        fetched.body
    );

    // Sandbox without bucket mounts omits the field cleanly.
    let plain = http_request(addr, "POST", "/v1/sandboxes", &headers, "{}");
    assert_eq!(plain.status, 201, "plain create failed: {}", plain.body);
    let plain_id = extract_json_str(&plain.body, "job_id").expect("plain job_id");
    let plain_get = http_request(
        addr,
        "GET",
        &format!("/v1/sandboxes/{plain_id}"),
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(plain_get.status, 200);
    assert!(
        !plain_get.body.contains("bucket_mounts"),
        "expected no bucket_mounts key on plain sandbox: {}",
        plain_get.body
    );
}

#[test]
fn create_sandbox_with_bucket_mounts_array_shape() {
    let (_tmp, api) = start_api(None);
    let addr = api.local_addr();
    let headers = [
        ("Content-Type", "application/json"),
        ("Accept", "application/json"),
    ];

    let body = r#"{
        "bucket_mounts": [
            {
                "mount_path": "/weights",
                "uri": "s3://models-bucket/v1",
                "secret_name": "aws-models",
                "read_only": true
            }
        ]
    }"#;
    let created = http_request(addr, "POST", "/v1/sandboxes", &headers, body);
    assert_eq!(created.status, 201, "{}", created.body);
    let job_id = extract_json_str(&created.body, "job_id").expect("job_id");

    let fetched = http_request(
        addr,
        "GET",
        &format!("/v1/sandboxes/{job_id}"),
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(fetched.status, 200);
    assert!(
        fetched.body.contains(r#""mount_path":"/weights""#),
        "{}",
        fetched.body
    );
    assert!(
        fetched.body.contains(r#""secret_name":"aws-models""#),
        "{}",
        fetched.body
    );
}

#[test]
fn invalid_bucket_mounts_return_400_invalid_request() {
    let (_tmp, api) = start_api(Some("admin-secret-key"));
    let addr = api.local_addr();
    let headers = [
        ("Authorization", "Bearer admin-secret-key"),
        ("Content-Type", "application/json"),
        ("Accept", "application/json"),
    ];

    let cases = [
        (
            "invalid scheme",
            r#"{"mounts": {"/data": {"type": "cloud_bucket", "uri": "ftp://bucket/key"}}}"#,
        ),
        (
            "path traversal",
            r#"{"mounts": {"/../etc": {"type": "cloud_bucket", "uri": "s3://bucket/key"}}}"#,
        ),
        (
            "duplicate mount path",
            r#"{"bucket_mounts": [
                {"mount_path": "/data", "uri": "s3://bucket/a"},
                {"mount_path": "/data/", "uri": "s3://bucket/b"}
            ]}"#,
        ),
        (
            "mounts on bare runtime",
            r#"{
                "runtime": "bare",
                "spec_digest": "2222222222222222222222222222222222222222222222222222222222222222",
                "mounts": {"/data": {"type": "cloud_bucket", "uri": "s3://bucket/key"}}
            }"#,
        ),
        (
            "mounts on vivid runtime",
            r#"{
                "runtime": "vivid",
                "mounts": {"/data": {"type": "cloud_bucket", "uri": "s3://bucket/key"}}
            }"#,
        ),
    ];

    for (label, body) in cases {
        let resp = http_request(addr, "POST", "/v1/sandboxes", &headers, body);
        assert_eq!(
            resp.status, 400,
            "case `{label}` expected 400, got {}: {}",
            resp.status, resp.body
        );
        assert!(
            resp.body.contains(r#""error":"invalid_request""#),
            "case `{label}` expected invalid_request error, got: {}",
            resp.body
        );
    }
}
