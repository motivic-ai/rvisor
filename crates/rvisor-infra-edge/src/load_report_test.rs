use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::api_client::{ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig};
use crate::proxy_tier::{BalancingPolicy, InFlightLease, RequestContext, ServicePool};

use super::*;

struct StubWakeupServer {
    addr: SocketAddr,
    status: Arc<AtomicU16>,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StubWakeupServer {
    fn start(initial_status: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral stub");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let status = Arc::new(AtomicU16::new(initial_status));
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let status_bg = Arc::clone(&status);
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("load-report-stub".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 4096];
                            let _ = stream.read(&mut buf);
                            hits_bg.fetch_add(1, Ordering::AcqRel);
                            let code = status_bg.load(Ordering::Acquire);
                            let (reason, body) = match code {
                                202 => (
                                    "Accepted",
                                    r#"{"directory_epoch":"0123456789abcdef","directory_version":1}"#,
                                ),
                                404 => (
                                    "Not Found",
                                    r#"{"error":{"code":"not_found","message":"missing"},"directory_epoch":"0123456789abcdef","directory_version":1}"#,
                                ),
                                _ => (
                                    "Internal Server Error",
                                    r#"{"error":{"code":"internal","message":"boom"},"directory_epoch":"0123456789abcdef","directory_version":1}"#,
                                ),
                            };
                            let resp = format!(
                                "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn stub server");

        Self {
            addr,
            status,
            hits,
            stop,
            handle: Some(handle),
        }
    }

    fn set_status(&self, code: u16) {
        self.status.store(code, Ordering::Release);
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Acquire)
    }
}

impl Drop for StubWakeupServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn directory_with_inflight_service(
    service_id: &str,
    api_addr: SocketAddr,
) -> (Arc<ApiIngressDirectory>, InFlightLease) {
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_addr),
    )));
    let pool = Arc::new(ServicePool::new(
        service_id.to_string(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool.add_replica(JobId::new(1, 1), "127.0.0.1:18080".parse().unwrap());
    let lease = pool
        .acquire_replica(&RequestContext::from_client_addr(
            "127.0.0.1:9999".parse().unwrap(),
        ))
        .expect("acquire in-flight lease");
    dir.adopt_service_pool(pool).expect("adopt service pool");
    (dir, lease)
}

#[test]
fn start_rejects_invalid_periods_and_stop_is_idempotent() {
    let client = ApiClientConfig::new("127.0.0.1:1".parse().unwrap());
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        client.clone(),
    )));

    assert!(
        LoadReporter::start(
            LoadReporterConfig::new(client.clone()).with_period(Duration::ZERO),
            &dir,
            None,
        )
        .is_err()
    );
    assert!(
        LoadReporter::start(
            LoadReporterConfig::new(client.clone()).with_period(Duration::from_secs(21)),
            &dir,
            None,
        )
        .is_err()
    );

    let reporter = LoadReporter::start(
        LoadReporterConfig::new(client).with_period(Duration::from_secs(5)),
        &dir,
        None,
    )
    .expect("start reporter");
    assert_eq!(reporter.period(), Duration::from_secs(5));
    assert!(!reporter.is_stopped());

    // Calling stop() twice is idempotent and joins the background thread promptly.
    reporter.stop();
    assert!(reporter.is_stopped());
    reporter.stop();
    assert!(reporter.is_stopped());
}

#[test]
fn failure_streak_suppresses_error_logs_and_recovers_on_accepted() {
    let server = StubWakeupServer::start(500);
    let (dir, _lease) = directory_with_inflight_service("svc-alpha", server.addr);

    let client = ApiClientConfig::new(server.addr)
        .with_timeouts(Duration::from_secs(1), Duration::from_secs(1));
    let reporter = LoadReporter::start(
        LoadReporterConfig::new(client).with_period(Duration::from_millis(30)),
        &dir,
        None,
    )
    .expect("start reporter");

    // Wait for at least 3 failed passes under HTTP 500.
    let deadline = Instant::now() + Duration::from_secs(5);
    while reporter.reports_failed() < 3 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for failed reports"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(reporter.is_in_failure_streak("svc-alpha"));
    assert_eq!(
        reporter.error_logs_emitted(),
        1,
        "error logs must be suppressed after the first failure in a streak"
    );
    assert_eq!(reporter.reports_sent(), 0);
    assert!(server.hits() >= 3);

    // Switch stub to 202 Accepted: reporter must recover and clear the failure streak.
    server.set_status(202);
    let deadline = Instant::now() + Duration::from_secs(5);
    while reporter.reports_sent() < 2 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for recovery reports"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!reporter.is_in_failure_streak("svc-alpha"));
    assert_eq!(reporter.error_logs_emitted(), 1);

    // Switch stub to 404 Not Found: increments reports_failed without entering failure streak or logging.
    let failed_before_404 = reporter.reports_failed();
    server.set_status(404);
    let deadline = Instant::now() + Duration::from_secs(5);
    while reporter.reports_failed() <= failed_before_404 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for 404 report"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!reporter.is_in_failure_streak("svc-alpha"));
    assert_eq!(reporter.error_logs_emitted(), 1);

    // Drop cleanup stops and joins the background thread.
    drop(reporter);
}
