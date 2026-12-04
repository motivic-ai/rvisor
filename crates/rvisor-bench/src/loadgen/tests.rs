use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::http::{HttpClient, find_header_end};
use super::runner::{AttemptOutcome, WorkerResult, aggregate_results};
use super::*;

#[test]
fn parse_job_id_handles_kv_and_json() {
    assert_eq!(
        parse_job_id("job_id=job-000000000000001a\n"),
        Some("job-000000000000001a".to_owned())
    );
    assert_eq!(
        parse_job_id("status=ready\njob_id=job-001g000000000033\n"),
        Some("job-001g000000000033".to_owned())
    );
    assert_eq!(
        parse_job_id("{\"job_id\": \"job-000g000000000007\"}"),
        Some("job-000g000000000007".to_owned())
    );
    assert_eq!(parse_job_id("status=ok\n"), None);
}

#[test]
fn loadgen_detects_duplicates_and_verifies_idempotency() {
    // 1. Broken server: assigns a brand-new job_id on every request, ignoring request_id.
    let broken_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let broken_addr = broken_listener.local_addr().unwrap();
    let broken_srv = thread::spawn(move || {
        let mut seq = 0u64;
        for stream in broken_listener.incoming().take(24) {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            seq += 1;
            let body = format!("job_id=0:{seq}\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let broken_report = run_loadgen(&LoadgenConfig {
        target: format!("http://{broken_addr}"),
        requests: 12,
        concurrency: 4,
        retries: 12,
        terminate: false,
        tier: LoadgenTier::OnDemand,
        timeout: Duration::from_secs(5),
    })
    .expect("run loadgen against broken server");
    let _ = broken_srv.join();

    assert_eq!(broken_report.requests, 12);
    assert_eq!(broken_report.retries_sent, 12);
    assert_eq!(broken_report.retries_matched, 0);
    assert_eq!(broken_report.duplicates, 12);
    assert_eq!(broken_report.losses, 0);

    // 2. Proper idempotent server: deduplicates by request_id and supports keep-alive.
    let ok_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ok_addr = ok_listener.local_addr().unwrap();
    ok_listener.set_nonblocking(true).unwrap();
    let table: Arc<Mutex<(u64, HashMap<String, String>)>> =
        Arc::new(Mutex::new((0, HashMap::new())));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ok_srv = {
        let table = Arc::clone(&table);
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop.load(Ordering::Acquire) {
                match ok_listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_nodelay(true);
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let table = Arc::clone(&table);
                        conns.push(thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while let Ok(n) = s.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                let text = String::from_utf8_lossy(&buf[..n]);
                                let req_id = text
                                    .lines()
                                    .find_map(|l| l.strip_prefix("request_id="))
                                    .unwrap_or("")
                                    .trim()
                                    .to_owned();
                                let sid = {
                                    let mut guard = table.lock().unwrap();
                                    if let Some(existing) = guard.1.get(&req_id) {
                                        existing.clone()
                                    } else {
                                        guard.0 += 1;
                                        let sid = format!("0:{}", guard.0);
                                        guard.1.insert(req_id, sid.clone());
                                        sid
                                    }
                                };
                                let body = format!("job_id={sid}\n");
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                                    body.len()
                                );
                                if s.write_all(resp.as_bytes()).is_err() {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        })
    };

    let ok_report = run_loadgen(&LoadgenConfig {
        target: format!("http://{ok_addr}"),
        requests: 16,
        concurrency: 4,
        retries: 16,
        terminate: false,
        tier: LoadgenTier::Spot,
        timeout: Duration::from_secs(5),
    })
    .expect("run loadgen against idempotent server");
    stop.store(true, Ordering::Release);
    let _ = ok_srv.join();

    assert_eq!(ok_report.requests, 16);
    assert_eq!(ok_report.retries_sent, 16);
    assert_eq!(ok_report.retries_matched, 16);
    assert_eq!(ok_report.duplicates, 0);
    assert_eq!(ok_report.losses, 0);
    assert!(ok_report.p50_ms <= ok_report.p95_ms);
    assert!(ok_report.p95_ms <= ok_report.p99_ms);
    assert!(ok_report.p99_ms <= ok_report.max_ms);
    let json = ok_report.format_json();
    assert!(json.contains("\"duplicates\":0"));
    assert!(json.contains("\"losses\":0"));
    assert!(json.contains("\"retries_matched\":16"));
}

#[test]
fn fail_then_retry_succeeds_counts_zero_losses_and_zero_duplicates() {
    // 1. Direct aggregate_results check: original attempt fails (None), retry succeeds.
    let cfg = LoadgenConfig {
        target: "http://127.0.0.1:1".to_owned(),
        requests: 3,
        concurrency: 1,
        retries: 4,
        terminate: false,
        tier: LoadgenTier::OnDemand,
        timeout: Duration::from_secs(1),
    };
    let worker = WorkerResult {
        latencies_ns: vec![1_000; 7],
        outcomes: vec![
            // req 0: original fails, retry succeeds -> NOT lost.
            AttemptOutcome {
                req_idx: 0,
                is_retry: false,
                job_id: None,
            },
            AttemptOutcome {
                req_idx: 0,
                is_retry: true,
                job_id: Some("job-000000000000000a".to_owned()),
            },
            // req 1: original fails, retry 1 succeeds, retry 2 matches -> NOT lost, 1 matched.
            AttemptOutcome {
                req_idx: 1,
                is_retry: false,
                job_id: None,
            },
            AttemptOutcome {
                req_idx: 1,
                is_retry: true,
                job_id: Some("job-000000000000000b".to_owned()),
            },
            AttemptOutcome {
                req_idx: 1,
                is_retry: true,
                job_id: Some("job-000000000000000b".to_owned()),
            },
            // req 2: original succeeds, retry fails -> still NOT lost.
            AttemptOutcome {
                req_idx: 2,
                is_retry: false,
                job_id: Some("job-000000000000000c".to_owned()),
            },
            AttemptOutcome {
                req_idx: 2,
                is_retry: true,
                job_id: None,
            },
        ],
        terminates_sent: 0,
        terminates_ok: 0,
        terminate_errors: 0,
    };
    let report = aggregate_results(&cfg, Duration::from_millis(10), vec![worker], 7);
    assert_eq!(report.losses, 0);
    assert_eq!(report.duplicates, 0);
    assert_eq!(report.retries_sent, 4);
    assert_eq!(report.retries_matched, 1);

    // 2. Truly lost request (neither original nor retry returns a job_id) IS counted.
    let lost_cfg = LoadgenConfig {
        requests: 2,
        retries: 2,
        ..cfg
    };
    let lost_worker = WorkerResult {
        latencies_ns: vec![1_000; 4],
        outcomes: vec![
            AttemptOutcome {
                req_idx: 0,
                is_retry: false,
                job_id: None,
            },
            AttemptOutcome {
                req_idx: 0,
                is_retry: true,
                job_id: Some("job-000000000000000m".to_owned()),
            },
            AttemptOutcome {
                req_idx: 1,
                is_retry: false,
                job_id: None,
            },
            AttemptOutcome {
                req_idx: 1,
                is_retry: true,
                job_id: None,
            },
        ],
        terminates_sent: 0,
        terminates_ok: 0,
        terminate_errors: 0,
    };
    let lost_report = aggregate_results(&lost_cfg, Duration::from_millis(10), vec![lost_worker], 4);
    assert_eq!(lost_report.losses, 1);
    assert_eq!(lost_report.duplicates, 0);

    // 3. End-to-end run_loadgen against a server that returns 500 on the first attempt
    //    of every request_id and 200 with a unique job_id on the retry.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let mut seen_once: HashMap<String, Option<String>> = HashMap::new();
        let mut seq = 0u64;
        for stream in listener.incoming().take(16) {
            let Ok(mut s) = stream else { break };
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let Some(text) = read_test_http_request(&mut s) else {
                continue;
            };
            let req_id = text
                .lines()
                .find_map(|l| l.strip_prefix("request_id="))
                .unwrap_or("")
                .trim()
                .to_owned();
            let resp = match seen_once.get(&req_id) {
                None => {
                    seen_once.insert(req_id, None);
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_owned()
                }
                Some(None) => {
                    seq += 1;
                    let sid = format!("0:{seq}");
                    seen_once.insert(req_id, Some(sid.clone()));
                    let body = format!("job_id={sid}\n");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                Some(Some(sid)) => {
                    let body = format!("job_id={sid}\n");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            };
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let e2e_report = run_loadgen(&LoadgenConfig {
        target: format!("http://{addr}"),
        requests: 8,
        concurrency: 1,
        retries: 8,
        terminate: false,
        tier: LoadgenTier::OnDemand,
        timeout: Duration::from_secs(5),
    })
    .expect("run loadgen against fail-then-succeed server");
    srv.join().unwrap();

    assert_eq!(e2e_report.requests, 8);
    assert_eq!(e2e_report.retries_sent, 8);
    assert_eq!(e2e_report.losses, 0);
    assert_eq!(e2e_report.duplicates, 0);
}

fn read_test_http_request(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut scratch = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        match stream.read(&mut scratch) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    };
    let header_str = String::from_utf8_lossy(&buf[..header_end - 4]);
    let content_len: usize = header_str
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find_map(|(k, v)| {
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let total = header_end + content_len;
    while buf.len() < total {
        match stream.read(&mut scratch) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(String::from_utf8_lossy(&buf[..buf.len().min(total)]).into_owned())
}

fn send_single_raw_response(
    raw_resp: &'static [u8],
    keep_open: bool,
) -> (io::Result<(u16, Vec<u8>)>, bool) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let mut req_buf = [0u8; 1024];
        let _ = s.read(&mut req_buf);
        let _ = s.write_all(raw_resp);
        let _ = s.flush();
        if keep_open {
            let _ = done_rx.recv_timeout(Duration::from_secs(3));
        }
    });

    let mut client = HttpClient::new(addr, Duration::from_secs(2));
    let req = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let res = client
        .send_request(req)
        .map(|(status, body)| (status, body.to_vec()));
    let stream_kept = client.stream.is_some();
    let _ = done_tx.send(());
    srv.join().unwrap();
    (res, stream_kept)
}

#[test]
fn http_framing_chunked_takes_precedence_over_content_length() {
    // RFC 9112 §6.3: Transfer-Encoding: chunked overrides Content-Length.
    // Keep socket open to prove the client does NOT wait for 99999 bytes.
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 99999\r\nTransfer-Encoding: chunked\r\n\r\n1c\r\njob_id=job-000000000000qqhh\n\r\n0\r\nX-Trailer: ok\r\n\r\n";
    let t0 = Instant::now();
    let (res, stream_kept) = send_single_raw_response(raw, true);
    let (status, body) = res.expect("chunked response must succeed despite huge Content-Length");
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "client stalled waiting for Content-Length"
    );
    assert_eq!(status, 200);
    assert_eq!(body, b"job_id=job-000000000000qqhh\n");
    assert!(stream_kept);
}

#[test]
fn http_framing_rejects_premature_eof_in_chunked_trailers() {
    // Case 1: EOF immediately after `0\r\n` without terminating empty `\r\n`.
    let raw1 = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n";
    let (res1, stream_kept1) = send_single_raw_response(raw1, false);
    let err1 = res1.expect_err("premature EOF after 0-chunk must fail");
    assert_eq!(err1.kind(), ErrorKind::UnexpectedEof);
    assert!(
        !stream_kept1,
        "connection must not stay keep-alive after premature trailer EOF"
    );

    // Case 2: EOF after a trailer header line without final empty `\r\n`.
    let raw2 =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-Checksum: 123\r\n";
    let (res2, stream_kept2) = send_single_raw_response(raw2, false);
    let err2 = res2.expect_err("premature EOF in chunked trailers must fail");
    assert_eq!(err2.kind(), ErrorKind::UnexpectedEof);
    assert!(!stream_kept2);
}

#[test]
fn http_framing_rejects_bad_chunk_terminator() {
    // Chunk payload must be followed by `\r\n`, not arbitrary bytes (`XX`).
    let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n";
    let (res, stream_kept) = send_single_raw_response(raw, false);
    let err = res.expect_err("invalid chunk terminator must fail");
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(!stream_kept);
}

#[test]
fn http_framing_handles_bodyless_204_and_304_without_stalling() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        let mut req_buf = [0u8; 1024];

        // Request 1 -> 204 No Content (no Content-Length, keep-alive stays open).
        let _ = s.read(&mut req_buf).unwrap();
        s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();

        // Request 2 -> 304 Not Modified (with Content-Length metadata header, 0 body bytes).
        let _ = s.read(&mut req_buf).unwrap();
        s.write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 4096\r\n\r\n")
            .unwrap();

        // Request 3 -> 200 OK over the same persistent connection.
        let _ = s.read(&mut req_buf).unwrap();
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
    });

    // Use a 5s timeout so stalling on 204/304 would be immediately caught.
    let mut client = HttpClient::new(addr, Duration::from_secs(5));
    let req = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";

    let t0 = Instant::now();
    let (s1, b1) = client.send_request(req).expect("204 should succeed");
    assert_eq!((s1, b1), (204, &b""[..]));
    assert!(client.stream.is_some());

    let (s2, b2) = client.send_request(req).expect("304 should succeed");
    assert_eq!((s2, b2), (304, &b""[..]));
    assert!(client.stream.is_some());

    let (s3, b3) = client
        .send_request(req)
        .expect("200 on reused conn should succeed");
    assert_eq!((s3, b3), (200, &b"ok"[..]));

    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "bodyless 204/304 stalled unexpectedly: {:?}",
        t0.elapsed()
    );
    drop(client);
    srv.join().unwrap();
}

#[test]
fn http_framing_rejects_oversized_and_overflowing_lengths() {
    // Overflowing Content-Length (usize::MAX) and oversized Content-Length (> 16 MiB).
    let raw_cl_overflow = b"HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n";
    let (res1, _) = send_single_raw_response(raw_cl_overflow, false);
    assert_eq!(res1.unwrap_err().kind(), ErrorKind::InvalidData);

    let raw_cl_too_big = b"HTTP/1.1 200 OK\r\nContent-Length: 33554432\r\n\r\n";
    let (res2, _) = send_single_raw_response(raw_cl_too_big, false);
    assert_eq!(res2.unwrap_err().kind(), ErrorKind::InvalidData);

    // Overflowing and oversized chunk sizes.
    let raw_chunk_overflow =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n";
    let (res3, _) = send_single_raw_response(raw_chunk_overflow, false);
    assert_eq!(res3.unwrap_err().kind(), ErrorKind::InvalidData);

    let raw_chunk_too_big = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2000000\r\n";
    let (res4, _) = send_single_raw_response(raw_chunk_too_big, false);
    assert_eq!(res4.unwrap_err().kind(), ErrorKind::InvalidData);
}

#[test]
fn escape_json_escapes_control_characters() {
    let raw = "a\"b\\c\nd\re\tf\x00g\x07h\x08i\x0cj\x1fk";
    let escaped = escape_json(raw);
    assert_eq!(escaped, r#"a\"b\\c\nd\re\tf\u0000g\u0007h\bi\fj\u001fk"#);
    let parsed = rvisor_common::json::parse_str(&format!("\"{escaped}\""), 1024).unwrap();
    assert_eq!(parsed, rvisor_common::json::Value::String(raw.to_owned()));
}
