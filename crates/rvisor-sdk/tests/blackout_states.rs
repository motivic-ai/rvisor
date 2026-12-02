#![forbid(unsafe_code)]

//! Unit and HTTP integration tests for `region_blackout` and `missing` job states
//! in `rvisor-sdk` (Issue #689).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{Client, FrontendSandboxesSummary, JobId, SandboxInfo, WaitOptions, parse_json};

struct SequenceServer {
    base_url: String,
    shutdown: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl SequenceServer {
    /// Serves a sequence of JSON bodies on `GET /v1/sandboxes/<id>` (repeating the last
    /// body once the sequence is exhausted).
    fn start(bodies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");

        let shutdown = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(bodies));

        let stop = Arc::clone(&shutdown);
        let calls_ref = Arc::clone(&calls);
        let bodies_ref = Arc::clone(&bodies);

        let handle = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                        let mut line = String::new();
                        // Drain request headers.
                        while reader.read_line(&mut line).unwrap_or(0) > 0 {
                            if line == "\r\n" || line == "\n" {
                                break;
                            }
                            line.clear();
                        }
                        let idx = calls_ref.fetch_add(1, Ordering::SeqCst);
                        let body = {
                            let guard = bodies_ref.lock().unwrap();
                            let pos = idx.min(guard.len().saturating_sub(1));
                            guard[pos].clone()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            shutdown,
            calls,
            handle: Some(handle),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Drop for SequenceServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn sandbox_info_parses_region_blackout_and_missing_json_and_kv() {
    let blackout_json = parse_json(
        r#"{"job_id":"job-000000000000001a","state":"region_blackout","region":"us-east-1","tier":"on-demand"}"#,
    )
    .expect("parse blackout json");
    let sb = SandboxInfo::from_json_value(&blackout_json).expect("decode blackout");
    assert_eq!(sb.job_id, JobId::new(0, 42));
    assert_eq!(sb.state, "region_blackout");
    assert_eq!(sb.region.as_deref(), Some("us-east-1"));
    assert!(!sb.is_exited());
    assert!(sb.is_region_blackout());
    assert!(!sb.is_missing());
    assert!(sb.is_unavailable());
    assert!(!sb.is_terminal());

    // Round-trip JSON preserves `region`.
    let encoded = sb.to_json_value();
    assert_eq!(
        encoded.get("region").and_then(|v| v.as_str()),
        Some("us-east-1")
    );
    assert_eq!(SandboxInfo::from_json_value(&encoded).unwrap(), sb);

    // Round-trip plain-text KV preserves `region` and `region_blackout`.
    let kv = sb.to_kv_text();
    assert!(kv.contains("state=region_blackout\n"));
    assert!(kv.contains("region=us-east-1\n"));
    assert_eq!(SandboxInfo::from_kv_text(&kv).unwrap(), sb);

    // `missing` state is terminal and unavailable, but NOT exited.
    let missing_kv = "job_id=job-000g000000000007\nstate=missing\nregion=eu-west-1\n";
    let missing = SandboxInfo::from_kv_text(missing_kv).expect("decode missing kv");
    assert_eq!(missing.job_id, JobId::new(1, 7));
    assert_eq!(missing.region.as_deref(), Some("eu-west-1"));
    assert!(!missing.is_exited());
    assert!(!missing.is_region_blackout());
    assert!(missing.is_missing());
    assert!(missing.is_unavailable());
    assert!(missing.is_terminal());

    // When `region` is absent, `to_json_value` omits `"region"` completely.
    let no_region = SandboxInfo::from_json_value(
        &parse_json(r#"{"job_id":"job-0000000000000001","state":"running"}"#).unwrap(),
    )
    .unwrap();
    assert!(no_region.region.is_none());
    assert!(no_region.to_json_value().get("region").is_none());
    assert!(!no_region.is_exited());
    assert!(!no_region.is_region_blackout());
    assert!(!no_region.is_missing());
    assert!(!no_region.is_unavailable());
    assert!(!no_region.is_terminal());

    // Actual exit state remains `is_exited()` + `is_terminal()` and NOT unavailable.
    let exited = SandboxInfo::from_json_value(
        &parse_json(
            r#"{"job_id":"job-0000000000000002","state":"exited","exit":{"reason":"exited","exit_code":0,"exited_at_unix_ms":1000,"exit_count":1}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(exited.is_exited());
    assert!(exited.is_terminal());
    assert!(!exited.is_region_blackout());
    assert!(!exited.is_missing());
    assert!(!exited.is_unavailable());
}

#[test]
fn frontend_summary_backward_compat_and_populated_counts() {
    // Older API server omitting `region_blackout` and `missing`.
    let old_json =
        parse_json(r#"{"total":3,"pending":1,"placed":0,"running":1,"exited":1,"shard_count":2}"#)
            .unwrap();
    let old_summary = FrontendSandboxesSummary::from_json_value(&old_json).unwrap();
    assert_eq!(old_summary.total, 3);
    assert_eq!(old_summary.pending, 1);
    assert_eq!(old_summary.running, 1);
    assert_eq!(old_summary.exited, 1);
    assert_eq!(old_summary.region_blackout, 0);
    assert_eq!(old_summary.missing, 0);
    assert_eq!(old_summary.shard_count, 2);

    // Populated blackout and missing counts.
    let new_json = parse_json(
        r#"{"total":5,"pending":0,"placed":0,"running":1,"exited":1,"region_blackout":2,"missing":1,"shard_count":4}"#,
    )
    .unwrap();
    let new_summary = FrontendSandboxesSummary::from_json_value(&new_json).unwrap();
    assert_eq!(new_summary.total, 5);
    assert_eq!(new_summary.region_blackout, 2);
    assert_eq!(new_summary.missing, 1);
    assert_eq!(new_summary.shard_count, 4);

    let roundtrip =
        FrontendSandboxesSummary::from_json_value(&new_summary.to_json_value()).unwrap();
    assert_eq!(roundtrip, new_summary);
}

#[test]
fn wait_for_exit_returns_immediately_on_missing() {
    let srv = SequenceServer::start(vec![
        r#"{"job_id":"job-000000000000000a","state":"missing","region":"us-west-2"}"#.to_owned(),
    ]);
    let client = Client::connect(&srv.base_url).expect("connect");
    let info = client
        .wait_for_exit(
            JobId::new(0, 10),
            WaitOptions::new()
                .with_poll_interval(Duration::from_millis(10))
                .with_timeout(Duration::from_secs(2))
                .wait_through_blackout(true),
        )
        .expect("wait_for_exit returns missing immediately");
    assert!(info.is_missing());
    assert!(info.is_terminal());
    assert!(!info.is_exited());
    assert_eq!(srv.call_count(), 1);
}

#[test]
fn wait_for_exit_returns_immediately_on_region_blackout_by_default() {
    let srv = SequenceServer::start(vec![
        r#"{"job_id":"job-000000000000000b","state":"region_blackout","region":"us-east-1"}"#
            .to_owned(),
    ]);
    let client = Client::connect(&srv.base_url).expect("connect");
    let info = client
        .wait_for_exit(
            JobId::new(0, 11),
            WaitOptions::new()
                .with_poll_interval(Duration::from_millis(10))
                .with_timeout(Duration::from_secs(2)),
        )
        .expect("wait_for_exit returns region_blackout when wait_through_blackout=false");
    assert!(info.is_region_blackout());
    assert!(info.is_unavailable());
    assert!(!info.is_exited());
    assert!(!info.is_terminal());
    assert_eq!(srv.call_count(), 1);
}

#[test]
fn wait_for_exit_waits_through_blackout_when_opted_in() {
    let srv = SequenceServer::start(vec![
        r#"{"job_id":"job-000000000000000c","state":"region_blackout","region":"us-east-1"}"#.to_owned(),
        r#"{"job_id":"job-000000000000000c","state":"region_blackout","region":"us-east-1"}"#.to_owned(),
        r#"{"job_id":"job-000000000000000c","state":"running","region":"us-east-1"}"#.to_owned(),
        r#"{"job_id":"job-000000000000000c","state":"exited","region":"us-east-1","exit":{"reason":"exited","exit_code":0,"exited_at_unix_ms":2000,"exit_count":1}}"#.to_owned(),
    ]);
    let client = Client::connect(&srv.base_url).expect("connect");
    let info = client
        .wait_for_exit(
            JobId::new(0, 12),
            WaitOptions::new()
                .with_poll_interval(Duration::from_millis(10))
                .with_timeout(Duration::from_secs(2))
                .wait_through_blackout(true),
        )
        .expect("wait_for_exit polls past blackout until exit");
    assert!(info.is_exited());
    assert!(info.is_terminal());
    assert_eq!(info.exit.as_ref().map(|e| e.exit_code), Some(0));
    assert_eq!(srv.call_count(), 4);
}
