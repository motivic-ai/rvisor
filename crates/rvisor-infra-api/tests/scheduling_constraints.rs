#![forbid(unsafe_code)]

//! End-to-end HTTP integration tests for canonical `#794` scheduling constraints
//! (`rvisor_protocol::constraints::JobSchedulingConstraints`) on `POST /v1/sandboxes`.

use rvisor_blob::{BlobStore, ColdBootSpec, MemoryStore};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer, SpecStore};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{JobId, JobRuntime, LeaderTerm};

fn start_server(log: &SharedShardLog) -> ApiServer {
    let config = ApiConfig::new(
        "127.0.0.1:0".parse().expect("loopback addr"),
        ApiBackend::EmbeddedLog(log.clone()),
    );
    ApiServer::start(config).expect("start ApiServer")
}

fn post_json(addr: SocketAddr, body: &str) -> (u16, String) {
    post(addr, "application/json", body)
}

fn post(addr: SocketAddr, content_type: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    let req = format!(
        "POST /v1/sandboxes HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n\
         Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read response");
    let status = resp
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code")
        .parse()
        .expect("parse status code");
    let body = resp
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_owned();
    (status, body)
}

fn job_id_of(body: &str) -> JobId {
    let start = body.find(r#""job_id":""#).expect("job_id in body") + 10;
    body[start..]
        .split_once('"')
        .expect("closing quote")
        .0
        .parse::<JobId>()
        .expect("job id text")
}

#[test]
fn full_scheduling_constraints_payload_succeeds_and_logs_resources() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let blobs = Arc::new(MemoryStore::new());
    let (image, _) = blobs.put_data(b"image").unwrap();
    let specs = SpecStore::new(blobs.clone())
        .with_image_alias("test", image)
        .unwrap();
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_spec_store(specs),
    )
    .unwrap();
    let addr = api.local_addr();

    let payload = r#"{
        "runtime": "rvisor",
        "image": "test",
        "tty": true,
        "max_pids": 100,
        "unknown_field": true,
        "arch": "x86_64",
        "os": "linux",
        "cpu_caps": ["avx2", "avx512f"],
        "cpu_perf": 1.5,
        "cpu_class": "zen5",
        "gpu": {"kind": "h100", "count": 1},
        "region": "us-west",
        "vcpus": {"requested": 0.25, "limit": 1.0},
        "ram_mib": {"requested": 256, "limit": 1024},
        "disk_mib": 20480,
        "sensitive": false
    }"#;

    let (status, body) = post_json(addr, payload);
    assert_eq!(status, 201, "body={body}");
    let jid = job_id_of(&body);
    let rec = log
        .query_job(jid)
        .create_request
        .expect("logged create request");
    let (spec, _) = blobs
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec![],
            env: vec![],
            tty: true,
            options: Default::default(),
        })
        .unwrap();
    assert_eq!(rec.runtime, JobRuntime::Rvisor);
    assert_eq!(rec.spec_digest, spec.digest);
    assert_eq!(rec.cpu_millis, 250);
    assert_eq!(rec.memory_mib, 256);
    assert!(!rec.flags.is_sensitive());
}

#[test]
fn scalar_shorthands_and_sensitive_fixed_resources_set_sensitive_flag() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = start_server(&log);
    let addr = api.local_addr();

    let (status, body) = post_json(addr, r#"{"vcpus":0.125,"ram_mib":256,"sensitive":true}"#);
    assert_eq!(status, 201, "body={body}");
    let jid = job_id_of(&body);
    let rec = log
        .query_job(jid)
        .create_request
        .expect("logged create request");
    assert!(rec.flags.is_sensitive());
    assert_eq!(rec.cpu_millis, 125);
    assert_eq!(rec.memory_mib, 256);

    // Flat vcpus_limit and ram_mib_limit alongside scalar values with sensitive=false.
    let (status, body) = post_json(
        addr,
        r#"{"vcpus":0.5,"vcpus_limit":2.0,"ram_mib":512,"ram_mib_limit":2048,"sensitive":false}"#,
    );
    assert_eq!(status, 201, "body={body}");
    let jid2 = job_id_of(&body);
    let rec2 = log
        .query_job(jid2)
        .create_request
        .expect("logged create request");
    assert!(!rec2.flags.is_sensitive());
    assert_eq!(rec2.cpu_millis, 500);
    assert_eq!(rec2.memory_mib, 512);
}

#[test]
fn sensitive_rejects_burstable_vcpus_or_ram() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = start_server(&log);
    let addr = api.local_addr();

    for payload in [
        r#"{"vcpus":{"requested":0.25,"limit":1.0},"ram_mib":256,"sensitive":true}"#,
        r#"{"vcpus":0.25,"ram_mib":{"requested":256,"limit":1024},"sensitive":true}"#,
        r#"{"vcpus":0.25,"vcpus_limit":1.0,"sensitive":true}"#,
        r#"{"ram_mib":256,"ram_mib_limit":512,"sensitive":true}"#,
    ] {
        let (status, body) = post_json(addr, payload);
        assert_eq!(status, 400, "payload={payload} body={body}");
        assert!(
            body.contains("sensitive"),
            "expected sensitive error for payload={payload}, got body={body}"
        );
    }
}

#[test]
fn invalid_constraints_and_legacy_conflicts_return_400() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = start_server(&log);
    let addr = api.local_addr();

    for payload in [
        // Below minimum resource bounds.
        r#"{"vcpus":0.1}"#,
        r#"{"ram_mib":128}"#,
        r#"{"disk_mib":10239}"#,
        // Invalid enum/token values.
        r#"{"arch":"mips64"}"#,
        r#"{"os":"windows"}"#,
        r#"{"region":"US_WEST"}"#,
        r#"{"gpu":{"kind":"h100","count":0}}"#,
        // Conflicting new and legacy resource fields.
        r#"{"vcpus":0.5,"cpu_millis":500}"#,
        r#"{"ram_mib":512,"memory_mib":512}"#,
        r#"{"vcpus_limit":1.0,"cpu_millis":500}"#,
        r#"{"ram_mib_limit":1024,"memory_mib":512}"#,
    ] {
        let (status, body) = post_json(addr, payload);
        assert_eq!(status, 400, "payload={payload} body={body}");
    }
}

#[test]
fn vivid_accepts_constraints_while_rustvm_and_unknown_runtimes_are_refused() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = start_server(&log);
    let addr = api.local_addr();

    let (status, body) = post_json(addr, r#"{"runtime":"rustvm"}"#);
    assert_eq!(status, 501, "body={body}");
    assert!(
        body.contains("unsupported_runtime") && body.contains("rustvm"),
        "{body}"
    );

    for (cpu, ram) in [
        ("1.5", "768"),
        (r#"{"requested":1.5}"#, r#"{"requested":768}"#),
        (
            r#"{"requested":1.5,"limit":null}"#,
            r#"{"requested":768,"unused":null}"#,
        ),
    ] {
        for (ct, payload) in [
            (
                "application/json",
                format!(r#"{{"runtime":"vivid","vcpus":{cpu},"ram_mib":{ram},"sensitive":true}}"#),
            ),
            (
                "text/plain",
                format!("runtime=vivid\nvcpus={cpu}\nram_mib={ram}\nsensitive=true"),
            ),
        ] {
            let (status, body) = post(addr, ct, &payload);
            assert_eq!(status, 201, "{payload}: {body}");
            let record = log.query_job(job_id_of(&body)).create_request.unwrap();
            assert_eq!(record.runtime, JobRuntime::Vivid);
            assert_eq!(record.cpu_millis, 1500);
            assert_eq!(record.memory_mib, 768);
            assert!(record.flags.is_sensitive());
        }
    }
    let count = log.list_jobs().len();
    for (field, requested) in [("vcpus", "1.5"), ("ram_mib", "768")] {
        for (member, value) in [
            (
                "limit",
                format!(r#"{{"requested":{requested},"limit":{requested}}}"#),
            ),
            ("limit", format!(r#"{{"limit":{requested}}}"#)),
            (
                "unknown",
                format!(r#"{{"requested":{requested},"unknown":0}}"#),
            ),
        ] {
            for (ct, payload) in [
                (
                    "application/json",
                    format!(r#"{{"runtime":"vivid","{field}":{value}}}"#),
                ),
                ("text/plain", format!("runtime=vivid\n{field}={value}")),
            ] {
                let (status, body) = post(addr, ct, &payload);
                assert_eq!(status, 400, "{payload}: {body}");
                assert!(
                    body.contains("invalid_request")
                        && body.contains(&format!("`{field}.{member}`")),
                    "{body}"
                );
            }
        }
    }
    for (field, legacy, value) in [
        ("vcpus", "cpu_millis", "2"),
        ("ram_mib", "memory_mib", "768"),
    ] {
        for (ct, payload) in [
            (
                "application/json",
                format!(r#"{{"runtime":"vivid","{field}":{value},"{legacy}":512}}"#),
            ),
            (
                "text/plain",
                format!("runtime=vivid\n{field}={value}\n{legacy}=512"),
            ),
        ] {
            let (status, body) = post(addr, ct, &payload);
            assert_eq!(status, 400, "{payload}: {body}");
            assert!(
                body.contains("invalid_request") && body.contains(legacy) && body.contains(field),
                "{body}"
            );
        }
    }
    assert_eq!(log.list_jobs().len(), count);

    let (status, body) = post_json(addr, r#"{"runtime":"unknown-rt"}"#);
    assert_eq!(status, 400, "body={body}");
}

#[test]
fn legacy_cpu_millis_and_memory_mib_unchanged() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = start_server(&log);
    let addr = api.local_addr();

    let (status, body) = post_json(addr, r#"{"cpu_millis":64,"memory_mib":64}"#);
    assert_eq!(status, 201, "body={body}");
    let jid = job_id_of(&body);
    let rec = log
        .query_job(jid)
        .create_request
        .expect("logged create request");
    assert_eq!(rec.cpu_millis, 64);
    assert_eq!(rec.memory_mib, 64);
    assert!(!rec.flags.is_sensitive());
}
