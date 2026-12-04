use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use rvisor_infra_autoscaler::{
    AWS_SPOT_DEFAULT_NOTICE_MS, AwsDriver, AwsDriverConfig, AwsTransport, CloudDriver, CloudEvent,
    CloudInstanceId, HttpAwsTransport, HttpMethod, HttpRequest, InstanceState, NoticeSource,
    SpotAction, json_quote, parse_eventbridge_event, parse_imds_rebalance, parse_imds_spot_action,
    parse_json, parse_rfc3339_unix_ms,
};

use crate::harness::MockAwsTransport;

// ---------------------------------------------------------------------------
// 7. Real Loopback HTTP/1.1 Transport + IMDSv2 + EventBridge + B5/M8/m7 Tests
// ---------------------------------------------------------------------------

struct MockHttpServerGuard {
    addr: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for MockHttpServerGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn start_mock_aws_http_server(
    imds_action_json: Arc<Mutex<Option<String>>>,
    imds_rebalance_json: Arc<Mutex<Option<String>>>,
    eb_events_raw: Arc<Mutex<Vec<String>>>,
    force_401_once: Arc<AtomicBool>,
) -> MockHttpServerGuard {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback port 0");
    let addr = listener.local_addr().unwrap().to_string();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown);

    let handle = thread::spawn(move || {
        let mut token_gen = 0u32;
        while !shutdown_clone.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if shutdown_clone.load(Ordering::SeqCst) {
                break;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("/");

            let mut content_len = 0usize;
            let mut token_hdr = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.trim().split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("x-aws-ec2-metadata-token") {
                        token_hdr = v.trim().to_owned();
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                let _ = reader.read_exact(&mut body);
            }

            let (status, resp_body, chunked) = match (method, path) {
                ("PUT", "/latest/api/token") => {
                    token_gen += 1;
                    ("200 OK", format!("tok-{token_gen}"), false)
                }
                ("GET", "/latest/meta-data/spot/instance-action") => {
                    if force_401_once.swap(false, Ordering::SeqCst) {
                        ("401 Unauthorized", "expired".to_owned(), false)
                    } else if token_hdr.is_empty() {
                        ("401 Unauthorized", "missing token".to_owned(), false)
                    } else if let Some(json) = imds_action_json.lock().unwrap().clone() {
                        ("200 OK", json, false)
                    } else {
                        ("404 Not Found", "not found".to_owned(), false)
                    }
                }
                ("GET", "/latest/meta-data/events/recommendations/rebalance") => {
                    if let Some(json) = imds_rebalance_json.lock().unwrap().clone() {
                        ("200 OK", json, false)
                    } else {
                        ("404 Not Found", "not found".to_owned(), false)
                    }
                }
                ("GET", "/events") => {
                    let drained: Vec<String> = {
                        let mut guard = eb_events_raw.lock().unwrap();
                        std::mem::take(&mut *guard)
                    };
                    // `eb_events_raw` holds pre-formatted JSON elements (both quoted strings AND raw JSON objects!).
                    ("200 OK", format!("{{\"events\":[{}]}}", drained.join(",")), true)
                }
                ("POST", "/ec2/describe-instances") => (
                    "200 OK",
                    r#"{"instances":[{"instanceId":"i-http-01","state":"terminated","reason":"SpotInterruption"}]}"#
                        .to_owned(),
                    false,
                ),
                _ => ("404 Not Found", "unknown".to_owned(), false),
            };

            if chunked {
                let resp = format!(
                    "HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{resp_body}\r\n0\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            let _ = stream.flush();
        }
    });

    MockHttpServerGuard {
        addr,
        shutdown,
        handle: Some(handle),
    }
}

#[test]
fn aws_driver_real_http_loopback_imdsv2_ec2_and_eventbridge_parsers() {
    let imds_action = Arc::new(Mutex::new(None::<String>));
    let imds_rebalance = Arc::new(Mutex::new(None::<String>));
    let eb_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let force_401_once = Arc::new(AtomicBool::new(true));

    let server = start_mock_aws_http_server(
        Arc::clone(&imds_action),
        Arc::clone(&imds_rebalance),
        Arc::clone(&eb_events),
        Arc::clone(&force_401_once),
    );
    let base_url = format!("http://{}", server.addr);

    let mut cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", &base_url);
    cfg.imds_endpoint = Some(base_url.clone());
    cfg.eventbridge_endpoint = Some(base_url);
    cfg.local_instance_id = Some(CloudInstanceId::new("i-http-01"));

    let driver = AwsDriver::with_http_transport(cfg);
    driver
        .register_worker_instance(CloudInstanceId::new("i-http-01"), 901)
        .unwrap();

    assert!(driver.poll_imds_spot_action().unwrap().is_none());
    assert!(driver.poll_imds_rebalance().unwrap().is_none());

    *imds_action.lock().unwrap() =
        Some(r#"{"action":"hibernate","time":"2026-11-29T04:10:00Z"}"#.to_owned());
    *imds_rebalance.lock().unwrap() = Some(r#"{"noticeTime":"2026-11-29T04:05:00Z"}"#.to_owned());

    // Push string-encoded EventBridge event AND raw JSON object EventBridge events (Minor 7).
    let eb1 = r#"{
        "version": "0",
        "id": "eb-1",
        "detail-type": "EC2 Spot Instance Interruption Warning",
        "source": "aws.ec2",
        "account": "111122223333",
        "time": "2026-11-29T04:08:00Z",
        "region": "us-east-1",
        "resources": ["arn:aws:ec2:us-east-1:111122223333:instance/i-http-01"],
        "detail": {"instance-id": "i-http-01", "instance-action": "stop"}
    }"#;
    let eb2_raw_obj = r#"{
        "version": "0",
        "id": "eb-2",
        "detail-type": "EC2 Instance Rebalance Recommendation",
        "source": "aws.ec2",
        "account": "111122223333",
        "time": "2026-11-29T04:04:00Z",
        "region": "us-east-1",
        "resources": [],
        "detail": {"instance-id": "i-http-01"}
    }"#;
    let eb3_raw_obj = r#"{
        "version": "0",
        "id": "eb-3",
        "detail-type": "EC2 Instance State-change Notification",
        "source": "aws.ec2",
        "account": "111122223333",
        "time": "2026-11-29T04:10:01Z",
        "region": "us-east-1",
        "resources": [],
        "detail": {"instance-id": "i-http-01", "state": "terminated"}
    }"#;
    eb_events.lock().unwrap().push(json_quote(eb1));
    eb_events.lock().unwrap().push(eb2_raw_obj.to_owned());
    eb_events.lock().unwrap().push(eb3_raw_obj.to_owned());

    let polled = driver.poll_events().unwrap();
    assert_eq!(polled.len(), 5);
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::ReclaimNotice(n)
            if n.worker_id == Some(901)
                && n.action == SpotAction::Hibernate
                && n.source == NoticeSource::ImdsV2
    )));
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::ReclaimNotice(n)
            if n.worker_id == Some(901)
                && n.action == SpotAction::Stop
                && n.source == NoticeSource::EventBridge
                && n.deadline_unix_ms
                    == parse_rfc3339_unix_ms("2026-11-29T04:08:00Z").unwrap()
                        + AWS_SPOT_DEFAULT_NOTICE_MS
    )));
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::RebalanceRecommendation(r)
            if r.worker_id == Some(901) && r.source == NoticeSource::EventBridge
    )));
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::InstanceTerminated {
            worker_id: Some(901),
            ..
        }
    )));

    let conf = driver
        .confirm_terminated(&CloudInstanceId::new("i-http-01"))
        .unwrap();
    assert!(conf.confirmed_terminated);
    assert_eq!(conf.state, InstanceState::Terminated);

    // Negative parser cases.
    assert!(parse_imds_spot_action(CloudInstanceId::new("i-1"), "not-json", 0).is_err());
    assert!(
        parse_imds_spot_action(
            CloudInstanceId::new("i-1"),
            r#"{"action":"explode","time":"2026-11-29T04:00:00Z"}"#,
            0
        )
        .is_err()
    );
    assert!(parse_imds_rebalance(CloudInstanceId::new("i-1"), r#"{}"#).is_err());
    assert!(
        parse_eventbridge_event(
            r#"{"source":"aws.s3","detail-type":"x","time":"2026-11-29T04:00:00Z","detail":{"instance-id":"i-1"}}"#,
            0
        )
        .is_err()
    );
}

#[test]
fn b3_confirm_terminated_rejects_bare_404_and_accepts_explicit_not_found_error_code() {
    let transport = MockAwsTransport::default();
    let cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", "http://ec2.mock");
    let driver = AwsDriver::new(cfg, transport.clone());
    let id = CloudInstanceId::new("i-b3-check");

    // Bare text HTTP 404 (e.g. misconfigured proxy/path) MUST return Err, NEVER confirmed_terminated!
    transport.set_describe_override(Some((404, "Not Found".to_owned())));
    assert!(driver.confirm_terminated(&id).is_err());

    // JSON HTTP 404 with unrelated errorCode MUST return Err!
    transport.set_describe_override(Some((404, r#"{"errorCode":"UnknownRoute"}"#.to_owned())));
    assert!(driver.confirm_terminated(&id).is_err());

    // HTTP 400 or 404 with explicit EC2 `InvalidInstanceID.NotFound` JSON confirms terminated!
    for status in [200u16, 400, 404] {
        transport.set_describe_override(Some((
            status,
            r#"{"errorCode":"InvalidInstanceID.NotFound"}"#.to_owned(),
        )));
        let conf = driver.confirm_terminated(&id).unwrap();
        assert!(conf.confirmed_terminated);
        assert_eq!(conf.state, InstanceState::Terminated);
        assert_eq!(conf.reason.as_deref(), Some("InvalidInstanceID.NotFound"));
    }
}

#[test]
fn b4_rfc3339_malformed_utf8_and_m1_json_edge_cases_never_panic() {
    // Exact B4 trigger plus multi-byte UTF-8 across every field boundary.
    let bad_timestamps = [
        "2026-11-29T03:05:0\u{00e9}Z",
        "20\u{00e9}6-11-29T03:05:00Z",
        "2026-1\u{00e9}-29T03:05:00Z",
        "2026-11-2\u{00e9}T03:05:00Z",
        "2026-11-29T0\u{00e9}:05:00Z",
        "2026-11-29T03:0\u{00e9}:00Z",
        "2026-11-29T03:05:00+0\u{00e9}:00",
        "2026-11-29T03:05:00+00:0\u{00e9}",
    ];
    for ts in bad_timestamps {
        assert!(
            parse_rfc3339_unix_ms(ts).is_err(),
            "malformed UTF-8 timestamp `{ts}` must return Err without panicking"
        );
    }

    // M1: Reject leading `+` in `\u` escape, reject `1e30` in `as_u64()`, and parse large UTF-8 string fast.
    assert!(parse_json(r#"{"x":"\u+041"}"#).is_err());
    assert_eq!(parse_json("1e30").unwrap().as_u64(), None);
    let big_utf8 = format!("\"{}\"", "é".repeat(32_768));
    let parsed = parse_json(&big_utf8).unwrap();
    assert_eq!(parsed.as_str().unwrap().chars().count(), 32_768);
}

fn run_one_shot_raw_http_server(
    raw_response: Vec<u8>,
    trickle_delay: Option<Duration>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            if let Some(delay) = trickle_delay {
                for b in raw_response {
                    if stream.write_all(&[b]).is_err() {
                        break;
                    }
                    let _ = stream.flush();
                    thread::sleep(delay);
                }
            } else {
                let _ = stream.write_all(&raw_response);
                let _ = stream.flush();
            }
        }
    });
    (addr, handle)
}

#[test]
fn b5_http_transport_framing_injection_204_chunked_and_slowloris_deadline() {
    let transport = HttpAwsTransport::new(Duration::from_secs(1), Duration::from_secs(1))
        .with_total_timeout(Duration::from_millis(250));

    // 1. Request-line CRLF/space injection and invalid header names/values rejected pre-connect.
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/foo HTTP/1.1\r\nX-Evil: 1".to_owned(),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/ok".to_owned(),
                headers: vec![("Bad:Name".to_owned(), "val".to_owned())],
                body: vec![],
            })
            .is_err()
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/ok".to_owned(),
                headers: vec![("".to_owned(), "val".to_owned())],
                body: vec![],
            })
            .is_err()
    );

    // 2. HTTP 204 No Content returns immediately with empty body even if server holds socket open!
    let listener_204 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_204 = listener_204.local_addr().unwrap().to_string();
    let hold_open = Arc::new(AtomicBool::new(true));
    let hold_open_clone = Arc::clone(&hold_open);
    let h_204 = thread::spawn(move || {
        if let Ok((mut s, _)) = listener_204.accept() {
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let _ = s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
            let _ = s.flush();
            while hold_open_clone.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });
    let resp_204 = transport
        .send(&HttpRequest {
            method: HttpMethod::Get,
            url: format!("http://{addr_204}/events"),
            headers: vec![],
            body: vec![],
        })
        .unwrap();
    hold_open.store(false, Ordering::SeqCst);
    h_204.join().unwrap();
    assert_eq!(resp_204.status, 204);
    assert!(resp_204.body.is_empty());

    // 3. Invalid HTTP version rejected.
    let (addr_ver, h_ver) = run_one_shot_raw_http_server(b"GARBAGE 200 OK\r\n\r\n".to_vec(), None);
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_ver}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_ver.join().unwrap();

    // 4. Conflicting duplicate Content-Length rejected.
    let (addr_cl, h_cl) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\nhi".to_vec(),
        None,
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_cl}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_cl.join().unwrap();

    // 5. Chunked leading `+` size rejected.
    let (addr_plus, h_plus) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+4\r\nTEST\r\n0\r\n\r\n".to_vec(),
        None,
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_plus}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_plus.join().unwrap();

    // 6. Chunk missing exact `\r\n` terminator rejected.
    let (addr_nocrlf, h_nocrlf) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nTESTXX0\r\n\r\n".to_vec(),
        None,
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_nocrlf}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_nocrlf.join().unwrap();

    // 7. Oversized line (> 8 KiB) rejected cleanly without OOM.
    let huge_line = format!("HTTP/1.1 200 OK\r\nX-Huge: {}\r\n\r\n", "A".repeat(10_000));
    let (addr_big, h_big) = run_one_shot_raw_http_server(huge_line.into_bytes(), None);
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_big}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_big.join().unwrap();

    // 8. Slowloris trickling 1 byte every 40ms aborted by overall total_timeout (250ms).
    let (addr_slow, h_slow) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n01234567890123456789".to_vec(),
        Some(Duration::from_millis(40)),
    );
    let slow_res = transport.send(&HttpRequest {
        method: HttpMethod::Get,
        url: format!("http://{addr_slow}/"),
        headers: vec![],
        body: vec![],
    });
    assert!(slow_res.is_err());
    h_slow.join().unwrap();

    // 9. M8: Short IMDSv2 TTL (2s) caches token cleanly without thrashing on every call.
    let mock_t = MockAwsTransport::default();
    let clock = Arc::new(AtomicU64::new(10_000));
    let clock_c = Arc::clone(&clock);
    let mut cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", "http://ec2.mock");
    cfg.imds_endpoint = Some("http://169.254.169.254".to_owned());
    cfg.imds_token_ttl_secs = 2; // 2000ms TTL -> proportional margin 1000ms -> caches for 1000ms!
    let drv = AwsDriver::with_clock(
        cfg,
        mock_t.clone(),
        Arc::new(move || clock_c.load(Ordering::Relaxed)),
    );
    let _ = drv.poll_imds_spot_action().unwrap();
    clock.store(10_500, Ordering::Relaxed);
    let _ = drv.poll_imds_spot_action().unwrap();
    assert_eq!(
        mock_t.imds_token_calls(),
        1,
        "2s TTL must cache within first 1s"
    );
    clock.store(11_100, Ordering::Relaxed);
    let _ = drv.poll_imds_spot_action().unwrap();
    assert_eq!(
        mock_t.imds_token_calls(),
        2,
        "token refreshes after proportional margin"
    );

    // M8: Reject IMDSv2 token containing CRLF / control bytes.
    mock_t.state.lock().unwrap().imds_token = "bad\r\ntoken".to_owned();
    clock.store(20_000, Ordering::Relaxed);
    assert!(drv.poll_imds_spot_action().is_err());
}
