//! Periodic per-process load reporter feeding active `held` and `in_flight` counts to
//! `POST /v1/internal/ingress/wakeup` (`"wait": false`).
//!
//! Every `period` (default 5 s) one background thread walks [`ApiIngressDirectory`]'s live service
//! pools and, for each service with `held + in_flight > 0`, posts
//! `{"service_id", "timeout_ms": 3 * period, "queued": held, "in_flight": n, "wait": false}` and
//! reads the `202 Accepted` stamp through the same parser as [`crate::api_client::ApiReplicaWakeup`].
//! No post is sent for a service with nothing held and nothing in flight: the API ignores a zero
//! post today, and the demand entry lapses by its own timeout.
//!
//! Posts run sequentially on the reporter's thread with the client's `io_timeout`; a slow API
//! delays reports and never delays proxied requests. With `S` reporting services and an API that
//! times out, an uncapped pass would take `S * io_timeout`, so each pass is capped at `period`
//! and the next pass carries on in round-robin order from where the previous pass stopped so no
//! service is starved.

use std::collections::HashSet;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::api_client::{
    ApiClientConfig, ApiClientError, ApiIngressDirectory, HttpApiClient, INGRESS_WAKEUP_PATH,
    MAX_WAKE_DEMAND_TTL, build_wakeup_body, duration_to_ms_ceil, parse_wakeup_response,
};
use crate::proxy_tier::{IngressDirectory, ScaleFromZeroCoordinator};

/// Default interval between periodic load-report passes (5 s).
pub const DEFAULT_LOAD_REPORT_PERIOD: Duration = Duration::from_secs(5);

/// Minimum `--load-report-ms` value accepted by the `service-router` CLI (1 000 ms).
pub const MIN_LOAD_REPORT_PERIOD_MS: u64 = 1_000;

/// Longest period: three periods must fit in the API's 60 s demand entry
/// ([`MAX_WAKE_DEMAND_TTL`]), or the entry would lapse between reports.
pub const MAX_LOAD_REPORT_PERIOD_MS: u64 = 20_000;

/// Configuration for [`LoadReporter`].
#[derive(Clone, Debug)]
pub struct LoadReporterConfig {
    /// API endpoint, bearer token, timeouts, and optional mTLS configuration.
    pub client: ApiClientConfig,
    /// Interval between load-report passes (default: [`DEFAULT_LOAD_REPORT_PERIOD`], 5 s).
    pub period: Duration,
}

impl LoadReporterConfig {
    pub fn new(client: ApiClientConfig) -> Self {
        Self {
            client,
            period: DEFAULT_LOAD_REPORT_PERIOD,
        }
    }

    pub fn with_period(mut self, period: Duration) -> Self {
        self.period = period;
        self
    }
}

struct ReporterState {
    stopped: bool,
    active_stream: Option<TcpStream>,
    failing_services: HashSet<String>,
}

struct ReporterShared {
    client_config: ApiClientConfig,
    period: Duration,
    timeout_ms: u64,
    state: Mutex<ReporterState>,
    cv: Condvar,
    reports_sent: AtomicU64,
    reports_failed: AtomicU64,
    error_logs_emitted: AtomicU64,
    thread_exited: AtomicBool,
}

impl ReporterShared {
    fn is_stopped(&self) -> bool {
        self.state.lock().unwrap().stopped
    }
}

/// One per-process background load reporter paired with an [`ApiIngressDirectory`] and optional
/// [`ScaleFromZeroCoordinator`].
///
/// Holds only weak references to the directory and coordinator so it never forms a reference
/// cycle keeping a router alive. Dropping the reporter (or calling [`Self::stop`]) aborts any
/// in-flight report, wakes the reporter thread promptly, and joins it.
pub struct LoadReporter {
    shared: Arc<ReporterShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl LoadReporter {
    /// Start the periodic load reporter thread.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `config.period` is zero or longer than
    /// [`MAX_LOAD_REPORT_PERIOD_MS`].
    pub fn start(
        config: LoadReporterConfig,
        directory: &Arc<ApiIngressDirectory>,
        coordinator: Option<&Arc<ScaleFromZeroCoordinator>>,
    ) -> io::Result<Self> {
        if config.period.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "load report period must be non-zero",
            ));
        }

        let report_ttl = config.period.saturating_mul(3);
        if report_ttl > MAX_WAKE_DEMAND_TTL {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "load report period must be at most 20 s",
            ));
        }
        let timeout_ms = duration_to_ms_ceil(report_ttl);
        let shared = Arc::new(ReporterShared {
            client_config: config.client,
            period: config.period,
            timeout_ms,
            state: Mutex::new(ReporterState {
                stopped: false,
                active_stream: None,
                failing_services: HashSet::new(),
            }),
            cv: Condvar::new(),
            reports_sent: AtomicU64::new(0),
            reports_failed: AtomicU64::new(0),
            error_logs_emitted: AtomicU64::new(0),
            thread_exited: AtomicBool::new(false),
        });

        let dir_weak = Arc::downgrade(directory);
        let coord_weak = coordinator.map(Arc::downgrade);
        let shared_bg = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rvisor-load-report".into())
            .spawn(move || reporter_loop(shared_bg, dir_weak, coord_weak))?;

        Ok(Self {
            shared,
            thread: Mutex::new(Some(handle)),
        })
    }

    /// Configured reporting period.
    pub fn period(&self) -> Duration {
        self.shared.period
    }

    /// Total load-report POSTs accepted (`202 Accepted` with a valid directory stamp).
    pub fn reports_sent(&self) -> u64 {
        self.shared.reports_sent.load(Ordering::Acquire)
    }

    /// Total load-report POSTs that failed (transport error, non-202 status, or malformed body).
    pub fn reports_failed(&self) -> u64 {
        self.shared.reports_failed.load(Ordering::Acquire)
    }

    /// Total failure-streak log lines emitted to stderr (at most one per service per streak;
    /// `404` responses are counted in [`Self::reports_failed`] without logging).
    pub fn error_logs_emitted(&self) -> u64 {
        self.shared.error_logs_emitted.load(Ordering::Acquire)
    }

    /// Return `true` if `service_id` is currently inside a logged failure streak.
    pub fn is_in_failure_streak(&self, service_id: &str) -> bool {
        self.shared
            .state
            .lock()
            .unwrap()
            .failing_services
            .contains(service_id)
    }

    /// Return `true` once the reporter thread has exited.
    pub fn is_stopped(&self) -> bool {
        self.shared.thread_exited.load(Ordering::Acquire)
    }

    /// Stop the reporter thread promptly, abort any in-flight HTTP POST, and join the thread.
    pub fn stop(&self) {
        let active = {
            let mut st = self.shared.state.lock().unwrap();
            st.stopped = true;
            self.shared.cv.notify_all();
            st.active_stream.take()
        };
        if let Some(stream) = active {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let handle = self.thread.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

impl Drop for LoadReporter {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ExitFlagGuard<'a>(&'a AtomicBool);

impl Drop for ExitFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

enum PassOutcome {
    Continue,
    Stop,
}

fn reporter_loop(
    shared: Arc<ReporterShared>,
    directory_weak: Weak<ApiIngressDirectory>,
    coordinator_weak: Option<Weak<ScaleFromZeroCoordinator>>,
) {
    let _exit_guard = ExitFlagGuard(&shared.thread_exited);
    let client = HttpApiClient::new(shared.client_config.clone());
    let mut cursor_after: Option<String> = None;
    let mut next_wait = shared.period;

    loop {
        if !wait_or_stopped(&shared, next_wait) {
            return;
        }
        let pass_start = Instant::now();
        let pass_deadline = pass_start + shared.period;
        match run_pass(
            &shared,
            &client,
            &directory_weak,
            coordinator_weak.as_ref(),
            &mut cursor_after,
            pass_deadline,
        ) {
            PassOutcome::Continue => {}
            PassOutcome::Stop => return,
        }
        next_wait = pass_deadline.saturating_duration_since(Instant::now());
    }
}

fn wait_or_stopped(shared: &ReporterShared, wait: Duration) -> bool {
    let mut st = shared.state.lock().unwrap();
    if st.stopped {
        return false;
    }
    if wait.is_zero() {
        return true;
    }
    let deadline = Instant::now() + wait;
    while !st.stopped {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if left.is_zero() {
            break;
        }
        let (guard, _) = shared.cv.wait_timeout(st, left).unwrap();
        st = guard;
    }
    !st.stopped
}

fn run_pass(
    shared: &ReporterShared,
    client: &HttpApiClient,
    directory_weak: &Weak<ApiIngressDirectory>,
    coordinator_weak: Option<&Weak<ScaleFromZeroCoordinator>>,
    cursor_after: &mut Option<String>,
    pass_deadline: Instant,
) -> PassOutcome {
    if shared.is_stopped() {
        return PassOutcome::Stop;
    }

    // 1. Snapshot sorted service IDs under the directory read lock, then release both the lock
    //    and the strong directory Arc before reading coordinator state or doing network I/O.
    let service_ids = {
        let Some(dir) = directory_weak.upgrade() else {
            return PassOutcome::Stop;
        };
        dir.service_ids_snapshot()
    };

    {
        let mut st = shared.state.lock().unwrap();
        if st.stopped {
            return PassOutcome::Stop;
        }
        st.failing_services
            .retain(|id| service_ids.binary_search(id).is_ok());
    }

    if service_ids.is_empty() {
        return PassOutcome::Continue;
    }

    let start_idx = match cursor_after.as_deref() {
        Some(prev) => service_ids
            .iter()
            .position(|id| id.as_str() > prev)
            .unwrap_or(0),
        None => 0,
    };

    let mut posted_in_pass = 0usize;
    let len = service_ids.len();
    for offset in 0..len {
        if shared.is_stopped() {
            return PassOutcome::Stop;
        }
        if posted_in_pass > 0 && Instant::now() >= pass_deadline {
            break;
        }

        let service_id = &service_ids[(start_idx + offset) % len];

        // 2. Read live `in_flight` and `held` without holding the directory lock across the
        //    coordinator lock and without holding any lock or strong Arc across network I/O.
        let in_flight = {
            let Some(dir) = directory_weak.upgrade() else {
                return PassOutcome::Stop;
            };
            let pool = dir.get_service_pool(service_id);
            drop(dir);
            pool.map_or(0, |p| p.total_in_flight())
        };
        let held = coordinator_weak
            .and_then(Weak::upgrade)
            .map_or(0, |coord| coord.held_count(service_id) as u64);

        if held.saturating_add(in_flight) == 0 {
            continue;
        }

        let body = build_wakeup_body(service_id, shared.timeout_ms, held, in_flight);
        let resp = client.request_abortable(
            "POST",
            INGRESS_WAKEUP_PATH,
            Some(body.as_bytes()),
            shared.client_config.bearer_token.as_deref(),
            shared.client_config.io_timeout,
            |stream: &TcpStream| {
                let mut st = shared.state.lock().unwrap();
                if st.stopped {
                    false
                } else {
                    st.active_stream = stream.try_clone().ok();
                    true
                }
            },
            || {
                shared.state.lock().unwrap().active_stream = None;
            },
        );

        let parsed = match resp {
            Ok(http_resp) => {
                let Some(dir) = directory_weak.upgrade() else {
                    return PassOutcome::Stop;
                };
                parse_wakeup_response(&http_resp, &dir)
            }
            Err(err) => Err(err),
        };

        match parsed {
            Ok(_version) => {
                shared.reports_sent.fetch_add(1, Ordering::AcqRel);
                shared
                    .state
                    .lock()
                    .unwrap()
                    .failing_services
                    .remove(service_id);
            }
            Err(ApiClientError::ApiError { status: 404, .. }) => {
                shared.reports_failed.fetch_add(1, Ordering::AcqRel);
                shared
                    .state
                    .lock()
                    .unwrap()
                    .failing_services
                    .remove(service_id);
            }
            Err(err) => {
                if shared.is_stopped() {
                    return PassOutcome::Stop;
                }
                shared.reports_failed.fetch_add(1, Ordering::AcqRel);
                let first_in_streak = shared
                    .state
                    .lock()
                    .unwrap()
                    .failing_services
                    .insert(service_id.clone());
                if first_in_streak {
                    shared.error_logs_emitted.fetch_add(1, Ordering::AcqRel);
                    eprintln!(
                        "rvisor-infra-edge: load report failed for service `{service_id}`: {err}"
                    );
                }
            }
        }

        *cursor_after = Some(service_id.clone());
        posted_in_pass += 1;
    }

    PassOutcome::Continue
}
