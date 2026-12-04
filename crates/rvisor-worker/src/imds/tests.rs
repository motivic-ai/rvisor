use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use super::http::{MAX_HTTP_HEADER_BYTES, read_bounded_http_response, validate_path_safe};
use super::*;
use std::io::{ErrorKind, Read, Write};
use std::time::Instant;

#[test]
fn endpoint_parser_validates_scheme_and_rejects_crlf() {
    let ep = ImdsEndpoint::parse("http://127.0.0.1:8080").unwrap();
    assert_eq!(ep.host_header(), "127.0.0.1:8080");
    assert_eq!(ep.full_path("/latest/api/token"), "/latest/api/token");

    let ep_pref = ImdsEndpoint::parse("http://127.0.0.1:9000/imds/").unwrap();
    assert_eq!(
        ep_pref.full_path("/latest/api/token"),
        "/imds/latest/api/token"
    );

    assert!(ImdsEndpoint::parse("https://169.254.169.254").is_err());
    assert!(ImdsEndpoint::parse("http://127.0.0.1:80\r\nX-Injected: 1").is_err());
    assert!(ImdsEndpoint::parse("http://").is_err());
}

#[test]
fn rfc3339_and_reclaim_notice_parsing() {
    assert_eq!(parse_rfc3339_utc_unix_ms("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_rfc3339_utc_unix_ms("1970-01-01T00:00:01.250Z"),
        Some(1_250)
    );
    assert_eq!(
        parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00Z"),
        Some(1_795_910_400_000)
    );

    let notice = parse_reclaim_notice(
        r#"{"action": "terminate", "time": "2099-01-01T00:00:00Z"}"#,
        120_000,
    );
    assert_eq!(notice.action, "terminate");
    assert_eq!(notice.deadline_ms, 120_000);

    let reb = parse_rebalance_notice(r#"{"noticeTime": "2026-11-29T08:48:00Z"}"#);
    assert_eq!(reb.notice_time.as_deref(), Some("2026-11-29T08:48:00Z"));
}

#[test]
fn imdsv2_token_caching_401_refresh_and_notices_over_loopback() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let token_requests = Arc::new(AtomicUsize::new(0));
    let reject_first_token = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let srv_tokens = Arc::clone(&token_requests);
    let srv_reject = Arc::clone(&reject_first_token);
    let srv_stop = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut active_token = String::from("tok-1");
        while !srv_stop.load(Ordering::Acquire) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");

            if first_line.starts_with("PUT /latest/api/token ") {
                let count = srv_tokens.fetch_add(1, Ordering::AcqRel) + 1;
                active_token = format!("tok-{count}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    active_token.len(),
                    active_token
                );
                let _ = stream.write_all(resp.as_bytes());
                continue;
            }

            let sent_token = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("x-aws-ec2-metadata-token")
                        .then(|| v.trim())
                })
                .unwrap_or("");

            if srv_reject.swap(false, Ordering::AcqRel) || sent_token != active_token {
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }

            if first_line.starts_with("GET /latest/meta-data/events/recommendations/rebalance ") {
                let body = r#"{"noticeTime":"2026-11-29T08:48:00Z"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first_line.starts_with("GET /latest/meta-data/spot/instance-action ") {
                let body = r#"{"action":"terminate","time":"2099-01-01T00:00:00Z"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });

    let ep = ImdsEndpoint::parse(&format!("http://{addr}")).unwrap();
    let mut client = ImdsClient::new(ImdsConfig::new(ep, 50, 120_000));

    // Poll 1: acquires token once and caches it for both metadata requests.
    let out1 = client.poll_once().unwrap();
    assert!(out1.rebalance.is_some());
    assert_eq!(out1.reclaim.as_ref().unwrap().action, "terminate");
    assert_eq!(out1.reclaim.as_ref().unwrap().deadline_ms, 120_000);
    assert_eq!(token_requests.load(Ordering::Acquire), 1);

    // Poll 2: reuses cached token (still 1 token fetch).
    let _ = client.poll_once().unwrap();
    assert_eq!(token_requests.load(Ordering::Acquire), 1);

    // Poll 3: server rejects cached token with 401 -> automatic single refresh!
    reject_first_token.store(true, Ordering::Release);
    let out3 = client.poll_once().unwrap();
    assert!(out3.reclaim.is_some());
    assert_eq!(token_requests.load(Ordering::Acquire), 2);

    stop.store(true, Ordering::Release);
    handle.join().unwrap();
}

#[test]
fn rfc3339_rejects_overflow_years_and_bad_fractionals_and_past_reclaim_is_zero() {
    // Extreme / out-of-range years must return None without panicking.
    assert_eq!(
        parse_rfc3339_utc_unix_ms("9999999999999999-01-01T00:00:00Z"),
        None
    );
    assert_eq!(parse_rfc3339_utc_unix_ms("10000-01-01T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc_unix_ms("1969-12-31T23:59:59Z"), None);
    assert_eq!(parse_rfc3339_utc_unix_ms("-2026-01-01T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc_unix_ms("+2026-01-01T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc_unix_ms("2025-02-29T00:00:00Z"), None);
    assert!(parse_rfc3339_utc_unix_ms("2024-02-29T00:00:00Z").is_some());

    // Malformed fractional seconds (`+5`, trailing garbage, empty) must be rejected.
    assert_eq!(parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00.+5Z"), None);
    assert_eq!(parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00.12xZ"), None);
    assert_eq!(parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00.Z"), None);
    assert_eq!(
        parse_rfc3339_utc_unix_ms("1970-01-01T00:00:01.5Z"),
        Some(1_500)
    );
    assert_eq!(
        parse_rfc3339_utc_unix_ms("1970-01-01T00:00:01.050999Z"),
        Some(1_050)
    );

    // Past or exact-now RFC 3339 reclaim timestamp MUST report 0ms (never 120s fallback!).
    let now_ms = parse_rfc3339_utc_unix_ms("2026-11-29T12:00:00Z").unwrap();
    let past = parse_reclaim_notice_at(
        r#"{"action":"terminate","time":"2026-11-29T11:59:55Z"}"#,
        120_000,
        now_ms,
    );
    assert_eq!(past.deadline_ms, 0);

    let imminent = parse_reclaim_notice_at(
        r#"{"action":"terminate","time":"2026-11-29T12:00:00Z"}"#,
        120_000,
        now_ms,
    );
    assert_eq!(imminent.deadline_ms, 0);

    // Missing or unparseable time falls back to configured budget.
    let unparseable = parse_reclaim_notice_at(
        r#"{"action":"terminate","time":"not-a-date"}"#,
        90_000,
        now_ms,
    );
    assert_eq!(unparseable.deadline_ms, 90_000);
}

#[test]
fn slowloris_peer_aborts_within_total_request_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut req = [0u8; 1024];
        let _ = stream.read(&mut req);
        // Drip-feed 1 byte every 40ms (faster than io_timeout=500ms, exceeding total_timeout=200ms).
        for b in b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n" {
            if srv_stop.load(Ordering::Acquire) {
                break;
            }
            if stream.write_all(&[*b]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
    });

    let ep = ImdsEndpoint::parse(&format!("http://{addr}")).unwrap();
    let mut cfg = ImdsConfig::new(ep, 50, 120_000);
    cfg.io_timeout = Duration::from_millis(500);
    cfg.total_timeout = Duration::from_millis(200);
    let mut client = ImdsClient::new(cfg);

    let start = Instant::now();
    let res = client.poll_once();
    let elapsed = start.elapsed();

    assert!(res.is_err(), "Slowloris peer must fail with timeout error");
    assert!(
        elapsed < Duration::from_millis(450),
        "Slowloris request must abort near total_timeout=200ms, took {elapsed:?}"
    );

    stop.store(true, Ordering::Release);
    let _ = srv.join();
}

#[test]
fn near_16k_header_preserves_body_in_same_chunk_and_rejects_oversized_headers() {
    use std::io::Cursor;

    // Header block of ~16,300 bytes + "\r\n\r\n" + body arriving cleanly across reads.
    let mut resp = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nX-Pad: ".to_vec();
    let pad_len = (MAX_HTTP_HEADER_BYTES - 16) - resp.len();
    resp.resize(resp.len() + pad_len, b'a');
    resp.extend_from_slice(b"\r\n\r\nhello-world!");

    let mut cur = Cursor::new(resp);
    let parsed = read_bounded_http_response(&mut cur).unwrap();
    assert_eq!(parsed.status, 200);
    assert_eq!(parsed.body, b"hello-world!");

    // Header block strictly > 16 KiB must be rejected.
    let mut too_big = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
    too_big.resize(MAX_HTTP_HEADER_BYTES + 8, b'b');
    too_big.extend_from_slice(b"\r\n\r\nok");
    let mut cur_big = Cursor::new(too_big);
    assert!(matches!(
        read_bounded_http_response(&mut cur_big),
        Err(ImdsError::Protocol(_))
    ));
}

#[test]
fn http_parser_rejects_smuggling_headers_and_decodes_chunked_incrementally() {
    use std::io::Cursor;

    // Conflicting Content-Length headers rejected.
    let dup_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\nabcd";
    assert!(matches!(
        read_bounded_http_response(&mut Cursor::new(&dup_cl[..])),
        Err(ImdsError::Protocol(_))
    ));

    // Simultaneous Transfer-Encoding: chunked + Content-Length rejected.
    let both =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n4\r\nabcd\r\n0\r\n\r\n";
    assert!(matches!(
        read_bounded_http_response(&mut Cursor::new(&both[..])),
        Err(ImdsError::Protocol(_))
    ));

    // Valid chunked response with trailers.
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-Trailer: ok\r\n\r\n";
    let ok = read_bounded_http_response(&mut Cursor::new(&chunked[..])).unwrap();
    assert_eq!(ok.body, b"hello world");

    // Malformed final chunk without trailing CRLF / invalid trailer rejected.
    let bad_term =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\ngarbage\r\n";
    assert!(matches!(
        read_bounded_http_response(&mut Cursor::new(&bad_term[..])),
        Err(ImdsError::Protocol(_))
    ));

    // Path validation rejects spaces, non-ASCII, and missing leading slash.
    assert!(validate_path_safe("/latest/meta-data/spot/instance-action").is_ok());
    assert!(validate_path_safe("/latest/foo HTTP/1.1").is_err());
    assert!(validate_path_safe("latest/no-leading-slash").is_err());
    assert!(validate_path_safe("/latest/\u{00e9}").is_err());
}

#[test]
fn poll_once_preserves_reclaim_notice_when_rebalance_endpoint_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !srv_stop.load(Ordering::Acquire) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let mut buf = [0u8; 2048];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("PUT /latest/api/token ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\ntok-x",
                );
            } else if first.starts_with("GET /latest/meta-data/spot/instance-action ") {
                let body = r#"{"action":"terminate","time":"2099-01-01T00:00:00Z"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                // Simulate 500 error on rebalance endpoint!
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });

    let ep = ImdsEndpoint::parse(&format!("http://{addr}")).unwrap();
    let mut client = ImdsClient::new(ImdsConfig::new(ep, 50, 120_000));
    let outcome = client.poll_once().unwrap();
    assert!(
        outcome.reclaim.is_some(),
        "200 OK reclaim notice must NEVER be discarded when rebalance poll fails"
    );
    assert!(outcome.rebalance.is_none());

    stop.store(true, Ordering::Release);
    srv.join().unwrap();
}
