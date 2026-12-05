use std::collections::HashMap;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::proxy_tier::{
    IngressDirectory, IngressResolveError, ReplicaWakeup, ScaleFromZeroCoordinator, WakeDemand,
    WakeupError,
};

use super::auto_resume::{
    ReadyMemberActivation, build_sandbox_resume_body, parse_sandbox_resume_response,
    sandbox_resume_path,
};

use super::codec::json;
use super::config::ApiClientConfig;
use super::directory::ApiIngressDirectory;
use super::http::{HttpApiClient, HttpResponse};
use super::parsers::{api_error, parse_error_envelope, required_directory_stamp};
use super::types::ApiClientError;

// ===========================================================================
// 4. `DirectoryVersionWatcher` & `ApiReplicaWakeup`: Non-Blocking Wakeup
// ===========================================================================

/// Path of the control plane's non-blocking wakeup / load-report endpoint.
pub(crate) const INGRESS_WAKEUP_PATH: &str = "/internal/v1/ingress/wakeup";

/// Upper bound on how long a wake demand entry lives at the control plane
/// (`rvisor-infra-api` clamps `timeout_ms` on `POST /internal/v1/ingress/wakeup` to 60 s).
pub const MAX_WAKE_DEMAND_TTL: Duration = Duration::from_secs(60);

/// Path of the control plane's directory version long-poll endpoint.
pub const INGRESS_VERSION_PATH: &str = "/internal/v1/ingress/version";

/// Upper bound on `timeout_ms` for `GET /internal/v1/ingress/version` (30 s).
pub const MAX_VERSION_POLL_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_VERSION_RETRY_AFTER: Duration = Duration::from_secs(1);
const MAX_VERSION_RETRY_AFTER: Duration = Duration::from_secs(5);
pub(super) const MIN_VERSION_RETRY_AFTER: Duration = Duration::from_millis(50);

/// Callback invoked with a `service_id` after [`DirectoryVersionWatcher`] refreshes it,
/// always outside every watcher and directory lock.
pub type DirectoryRefreshCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub(super) struct WatchedService {
    pub(super) deadline: Instant,
    pub(super) refreshed_at: Option<u64>,
    pub(super) needs_retry: bool,
}

pub(super) struct WatcherState {
    pub(super) watched: HashMap<String, WatchedService>,
    pub(super) stopped: bool,
    pub(super) active_stream: Option<TcpStream>,
    active_poll: Option<(u64, Instant)>,
    pub(super) restart_poll: bool,
    next_retry_at: Option<Instant>,
    pub(super) restart_gen: u64,
    last_restart_at: Option<Instant>,
    on_refresh: Option<DirectoryRefreshCallback>,
}

impl WatcherState {
    fn request_poll_restart(&mut self) -> Option<TcpStream> {
        self.restart_poll = true;
        self.active_stream.take()
    }

    fn clear_retry_if_idle(&mut self) {
        if !self.watched.values().any(|entry| entry.needs_retry) {
            self.next_retry_at = None;
        }
    }
}

pub(super) struct WatcherShared {
    config: ApiClientConfig,
    directory: Arc<ApiIngressDirectory>,
    pub(super) state: Mutex<WatcherState>,
    cv: Condvar,
}

pub(super) fn on_directory_restart(shared: &WatcherShared, new_gen: u64) {
    let stream_to_abort = {
        let mut st = shared.state.lock().unwrap();
        if st.stopped || new_gen <= st.restart_gen {
            return;
        }
        st.restart_gen = new_gen;
        for entry in st.watched.values_mut() {
            entry.refreshed_at = None;
            entry.needs_retry = true;
        }
        let now = Instant::now();
        st.next_retry_at = match st.last_restart_at {
            Some(prev) if now.saturating_duration_since(prev) < MIN_VERSION_RETRY_AFTER => {
                Some(prev + MIN_VERSION_RETRY_AFTER)
            }
            _ => {
                st.last_restart_at = Some(now);
                None
            }
        };
        shared.cv.notify_all();
        if st.active_poll.is_some() {
            st.request_poll_restart()
        } else {
            None
        }
    };
    if let Some(stream) = stream_to_abort {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

/// One per-process long-poller on `GET /v1/internal/ingress/version` paired with an
/// [`ApiIngressDirectory`].
///
/// While at least one service is watched, a single background thread long-polls the version
/// endpoint and refreshes every watched service when the directory version advances (or after a
/// bounded `Retry-After` delay when the long-poll fails). When no services are watched the thread
/// stays parked and sends no requests. Dropping the watcher shuts down any in-flight poll and
/// joins the background thread.
pub struct DirectoryVersionWatcher {
    pub(super) shared: Arc<WatcherShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl DirectoryVersionWatcher {
    pub fn new(config: ApiClientConfig, directory: Arc<ApiIngressDirectory>) -> Self {
        let shared = Arc::new(WatcherShared {
            config,
            directory,
            state: Mutex::new(WatcherState {
                watched: HashMap::new(),
                stopped: false,
                active_stream: None,
                active_poll: None,
                restart_poll: false,
                next_retry_at: None,
                restart_gen: 0,
                last_restart_at: None,
                on_refresh: None,
            }),
            cv: Condvar::new(),
        });
        let restart_gen = shared
            .directory
            .register_restart_listener(Arc::downgrade(&shared));
        {
            let mut st = shared.state.lock().unwrap();
            st.restart_gen = st.restart_gen.max(restart_gen);
        }
        Self {
            shared,
            thread: Mutex::new(None),
        }
    }

    pub fn with_on_refresh(self, cb: DirectoryRefreshCallback) -> Self {
        self.set_on_refresh(cb);
        self
    }

    pub fn set_on_refresh(&self, cb: DirectoryRefreshCallback) {
        self.shared.state.lock().unwrap().on_refresh = Some(cb);
    }

    /// Register interest in `service_id` until `deadline`. If `service_id` is already actively
    /// watched, extends its deadline while preserving its recorded `refreshed_at`.
    ///
    /// A newly watched service is polled for only after its first [`Self::refresh_service`]
    /// records a baseline `refreshed_at` (or marks it for retry on transient lookup failure);
    /// [`ApiReplicaWakeup::ensure_replica`] is the caller that pairs `watch` with
    /// `refresh_service`.
    pub fn watch(&self, service_id: &str, deadline: Instant) {
        let stream_to_abort = {
            let mut st = self.shared.state.lock().unwrap();
            if st.stopped {
                return;
            }
            let now = Instant::now();
            let mut reset_entry = false;
            st.watched
                .entry(service_id.to_owned())
                .and_modify(|entry| {
                    if entry.deadline <= now {
                        entry.deadline = deadline;
                        entry.refreshed_at = None;
                        entry.needs_retry = false;
                        reset_entry = true;
                    } else if deadline > entry.deadline {
                        entry.deadline = deadline;
                    }
                })
                .or_insert(WatchedService {
                    deadline,
                    refreshed_at: None,
                    needs_retry: false,
                });
            if reset_entry {
                st.clear_retry_if_idle();
            }
            self.shared.cv.notify_all();
            if reset_entry && st.active_poll.is_some() {
                st.request_poll_restart()
            } else {
                None
            }
        };
        if let Some(stream) = stream_to_abort {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.ensure_thread_started();
    }

    /// Number of currently watched services with unexpired deadlines.
    pub fn watched_count(&self) -> usize {
        let now = Instant::now();
        let st = self.shared.state.lock().unwrap();
        st.watched.values().filter(|e| e.deadline > now).count()
    }

    /// Return `true` if `service_id` is currently watched and its deadline has not elapsed.
    pub fn is_watching(&self, service_id: &str) -> bool {
        let now = Instant::now();
        let st = self.shared.state.lock().unwrap();
        st.watched.get(service_id).is_some_and(|e| e.deadline > now)
    }

    /// Re-resolve known hostnames for `service_id` bypassing the lookup cache, updating its
    /// per-service `refreshed_at` (or removing it from the watch set if a ready replica is now
    /// present, or marking it for retry on transient lookup failure), then invoke the refresh
    /// callback outside every lock.
    pub fn refresh_service(&self, service_id: &str) {
        refresh_one_service(&self.shared, service_id);
    }

    /// Stop the watcher thread, aborting any in-flight long-poll, and join it.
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

    fn ensure_thread_started(&self) {
        let mut slot = self.thread.lock().unwrap();
        if slot.is_some() || self.shared.state.lock().unwrap().stopped {
            return;
        }
        let shared = Arc::clone(&self.shared);
        if let Ok(handle) = thread::Builder::new()
            .name("rvisor-dir-version-watch".into())
            .spawn(move || watcher_loop(shared))
        {
            *slot = Some(handle);
        }
    }
}

impl Drop for DirectoryVersionWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

enum VersionPollOutcome {
    Stamp { epoch: u64, version: u64 },
    Restart,
    Stopped,
    Error { retry_after: Option<u64> },
}

enum BackoffResult {
    Ready,
    Restart,
    NoWatchesLeft,
    Stopped,
}

enum WatcherStep {
    Stopped,
    RetryNeedingRefresh(Vec<String>),
    Poll {
        after: u64,
        poll_timeout: Duration,
        poll_gen: u64,
    },
}

struct ActivePollGuard<'a>(&'a WatcherShared);

impl Drop for ActivePollGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap();
        st.active_stream = None;
        st.active_poll = None;
    }
}

fn watcher_loop(shared: Arc<WatcherShared>) {
    let client = HttpApiClient::new(shared.config.clone());
    loop {
        let step = {
            let mut st = shared.state.lock().unwrap();
            loop {
                if st.stopped {
                    break WatcherStep::Stopped;
                }
                let now = Instant::now();
                st.watched.retain(|_, entry| entry.deadline > now);
                let any_needs_retry = st.watched.values().any(|entry| entry.needs_retry);
                if !any_needs_retry {
                    st.next_retry_at = None;
                }
                if any_needs_retry && st.next_retry_at.is_none_or(|retry_at| now >= retry_at) {
                    st.next_retry_at = None;
                    let to_retry: Vec<String> = st
                        .watched
                        .iter()
                        .filter(|(_, entry)| entry.needs_retry)
                        .map(|(service_id, _)| service_id.clone())
                        .collect();
                    break WatcherStep::RetryNeedingRefresh(to_retry);
                }
                let mut min_after: Option<u64> = None;
                let mut max_deadline: Option<Instant> = None;
                for entry in st.watched.values() {
                    if !entry.needs_retry
                        && let Some(ver) = entry.refreshed_at
                    {
                        min_after = Some(min_after.map_or(ver, |m| m.min(ver)));
                        max_deadline =
                            Some(max_deadline.map_or(entry.deadline, |m| m.max(entry.deadline)));
                    }
                }
                if let (Some(after), Some(latest_deadline)) = (min_after, max_deadline) {
                    let mut poll_timeout = latest_deadline
                        .saturating_duration_since(now)
                        .min(MAX_VERSION_POLL_TIMEOUT);
                    if let Some(retry_at) = st.next_retry_at {
                        let until_retry = retry_at
                            .saturating_duration_since(now)
                            .max(Duration::from_millis(1));
                        poll_timeout = poll_timeout.min(until_retry);
                    }
                    st.active_poll = Some((after, now + poll_timeout));
                    st.restart_poll = false;
                    break WatcherStep::Poll {
                        after,
                        poll_timeout,
                        poll_gen: st.restart_gen,
                    };
                }
                let earliest_deadline = st.watched.values().map(|e| e.deadline).min();
                let wake_at = match (st.next_retry_at, earliest_deadline) {
                    (Some(r), Some(d)) => Some(r.min(d)),
                    (r, d) => r.or(d),
                };
                if let Some(wake_at) = wake_at {
                    let wait_for = wake_at.saturating_duration_since(now);
                    let (next, _) = shared.cv.wait_timeout(st, wait_for).unwrap();
                    st = next;
                } else {
                    st = shared.cv.wait(st).unwrap();
                }
            }
        };

        match step {
            WatcherStep::Stopped => return,
            WatcherStep::RetryNeedingRefresh(to_retry) => {
                for service_id in to_retry {
                    if shared.state.lock().unwrap().stopped {
                        return;
                    }
                    refresh_one_service(&shared, &service_id);
                }
            }
            WatcherStep::Poll {
                after,
                poll_timeout,
                poll_gen,
            } => {
                let (dir_gen, dir_epoch, _) = shared.directory.directory_state_snapshot();
                let timeout_ms = duration_to_poll_timeout_ms(poll_timeout);
                let poll_started = Instant::now();
                let outcome = {
                    let _poll_guard = ActivePollGuard(&shared);
                    if dir_gen != poll_gen {
                        thread::yield_now();
                        continue;
                    }
                    poll_directory_version(&client, &shared, dir_epoch, after, timeout_ms)
                };

                match outcome {
                    VersionPollOutcome::Stamp { epoch, version } => {
                        let epoch_changed =
                            shared.directory.observe_directory_version(epoch, version);
                        if epoch_changed {
                            refresh_watched(&shared, None);
                        } else if version > after {
                            refresh_watched(&shared, Some(version));
                        }
                        if epoch_changed || version <= after {
                            let min_wait = poll_timeout.min(MIN_VERSION_RETRY_AFTER);
                            let remaining = min_wait.saturating_sub(poll_started.elapsed());
                            if !remaining.is_zero()
                                && matches!(
                                    wait_backoff(&shared, remaining, None),
                                    BackoffResult::Stopped
                                )
                            {
                                return;
                            }
                        }
                    }
                    VersionPollOutcome::Restart => continue,
                    VersionPollOutcome::Stopped => return,
                    VersionPollOutcome::Error { retry_after } => {
                        let backoff = clamp_retry_after(retry_after);
                        match wait_backoff(&shared, backoff, Some(poll_gen)) {
                            BackoffResult::Stopped => return,
                            BackoffResult::Restart | BackoffResult::NoWatchesLeft => continue,
                            BackoffResult::Ready => refresh_watched(&shared, None),
                        }
                    }
                }
            }
        }
    }
}

fn duration_to_poll_timeout_ms(d: Duration) -> u64 {
    let max_ms = MAX_VERSION_POLL_TIMEOUT.as_millis() as u64;
    let ms = d.as_nanos().div_ceil(1_000_000) as u64;
    ms.clamp(1, max_ms)
}

pub(super) fn clamp_retry_after(retry_after_secs: Option<u64>) -> Duration {
    match retry_after_secs {
        Some(0) => MIN_VERSION_RETRY_AFTER,
        Some(secs) => Duration::from_secs(secs).min(MAX_VERSION_RETRY_AFTER),
        None => DEFAULT_VERSION_RETRY_AFTER,
    }
}

fn wait_backoff(
    shared: &WatcherShared,
    backoff: Duration,
    break_on_gen: Option<u64>,
) -> BackoffResult {
    let retry_until = Instant::now() + backoff;
    let mut st = shared.state.lock().unwrap();
    loop {
        if st.stopped {
            return BackoffResult::Stopped;
        }
        if break_on_gen.is_some_and(|g| st.restart_gen != g) {
            return BackoffResult::Restart;
        }
        let now = Instant::now();
        st.watched.retain(|_, entry| entry.deadline > now);
        let Some(latest_deadline) = st.watched.values().map(|e| e.deadline).max() else {
            return BackoffResult::NoWatchesLeft;
        };
        if now >= retry_until {
            return BackoffResult::Ready;
        }
        let wait_for = retry_until
            .saturating_duration_since(now)
            .min(latest_deadline.saturating_duration_since(now));
        let (next, _) = shared.cv.wait_timeout(st, wait_for).unwrap();
        st = next;
    }
}

fn poll_directory_version(
    client: &HttpApiClient,
    shared: &WatcherShared,
    epoch: Option<u64>,
    after: u64,
    timeout_ms: u64,
) -> VersionPollOutcome {
    let path = match epoch {
        Some(e) => {
            format!("{INGRESS_VERSION_PATH}?after={after}&timeout_ms={timeout_ms}&epoch={e:016x}")
        }
        None => format!("{INGRESS_VERSION_PATH}?after={after}&timeout_ms={timeout_ms}"),
    };
    let token = shared
        .config
        .signer_token
        .as_deref()
        .or(shared.config.bearer_token.as_deref());
    let io_timeout = shared
        .config
        .io_timeout
        .max(Duration::from_millis(timeout_ms).saturating_add(Duration::from_secs(2)));

    let outcome = match client.request_cancellable("GET", &path, None, token, io_timeout, shared) {
        Some(resp) if resp.status == 200 => match parse_directory_version_response(&resp.body) {
            Ok((epoch, version)) => VersionPollOutcome::Stamp { epoch, version },
            Err(_) => VersionPollOutcome::Error { retry_after: None },
        },
        Some(resp) => VersionPollOutcome::Error {
            retry_after: resp.retry_after_secs,
        },
        None => VersionPollOutcome::Error { retry_after: None },
    };

    let st = shared.state.lock().unwrap();
    if st.stopped {
        VersionPollOutcome::Stopped
    } else if st.restart_poll {
        VersionPollOutcome::Restart
    } else {
        outcome
    }
}

pub(super) fn parse_directory_version_response(body: &[u8]) -> Result<(u64, u64), ApiClientError> {
    let val = json::parse_bytes(body)?;
    let map = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("version response is not a JSON object".into())
    })?;
    required_directory_stamp(map)
}

fn refresh_watched(shared: &WatcherShared, older_than: Option<u64>) {
    let snapshot: Vec<String> = {
        let mut st = shared.state.lock().unwrap();
        if st.stopped {
            return;
        }
        let now = Instant::now();
        st.watched.retain(|_, entry| entry.deadline > now);
        if older_than.is_none() {
            st.next_retry_at = None;
        }
        st.watched
            .iter()
            .filter(|(_, entry)| match older_than {
                None => true,
                Some(v) => !entry.needs_retry && entry.refreshed_at.is_none_or(|r| r < v),
            })
            .map(|(service_id, _)| service_id.clone())
            .collect()
    };

    for service_id in snapshot {
        if shared.state.lock().unwrap().stopped {
            return;
        }
        refresh_one_service(shared, &service_id);
    }
}

fn refresh_one_service(shared: &WatcherShared, service_id: &str) {
    if shared.state.lock().unwrap().stopped {
        return;
    }
    let (gen_before, _, ver_before) = shared.directory.directory_state_snapshot();
    let hosts = shared.directory.hostnames_for_service(service_id);
    let mut all_definitive = true;
    for host in &hosts {
        if shared.state.lock().unwrap().stopped {
            return;
        }
        if matches!(
            shared.directory.refresh_hostname(host),
            Err(IngressResolveError::Unavailable)
        ) {
            all_definitive = false;
        }
    }
    let ready = service_has_ready_replica(&shared.directory, service_id);
    let (cb, stream_to_abort) = {
        let mut st = shared.state.lock().unwrap();
        if st.stopped {
            return;
        }
        let mut stream_to_abort = None;
        let restarted = st.restart_gen > gen_before;
        if ready {
            st.watched.remove(service_id);
            st.clear_retry_if_idle();
            shared.cv.notify_all();
        } else if let Some(entry) = st.watched.get_mut(service_id) {
            if restarted {
                // Epoch changed while refreshing and brought no ready replica; discard old-epoch
                // `ver_before` and schedule a bounded retry in the new epoch.
                entry.refreshed_at = None;
                entry.needs_retry = true;
                let retry_at = Instant::now() + MIN_VERSION_RETRY_AFTER;
                st.next_retry_at = Some(st.next_retry_at.map_or(retry_at, |cur| cur.min(retry_at)));
                if st.active_poll.is_some() {
                    stream_to_abort = st.request_poll_restart();
                }
            } else if all_definitive {
                entry.needs_retry = false;
                let new_ver = entry
                    .refreshed_at
                    .map_or(ver_before, |prev| prev.max(ver_before));
                entry.refreshed_at = Some(new_ver);
                st.clear_retry_if_idle();
                if st.active_poll.is_some_and(|(active, _)| new_ver < active) {
                    stream_to_abort = st.request_poll_restart();
                }
            } else {
                entry.needs_retry = true;
                let first_retry = st.next_retry_at.is_none();
                let retry_at = *st
                    .next_retry_at
                    .get_or_insert_with(|| Instant::now() + DEFAULT_VERSION_RETRY_AFTER);
                if first_retry
                    && st
                        .active_poll
                        .is_some_and(|(_, poll_deadline)| poll_deadline > retry_at)
                {
                    stream_to_abort = st.request_poll_restart();
                }
            }
            shared.cv.notify_all();
        }
        (st.on_refresh.clone(), stream_to_abort)
    };
    if let Some(stream) = stream_to_abort {
        let _ = stream.shutdown(Shutdown::Both);
    }
    if let Some(cb) = cb {
        cb(service_id);
    }
}

fn service_has_ready_replica(directory: &ApiIngressDirectory, service_id: &str) -> bool {
    directory
        .get_service_pool(service_id)
        .is_some_and(|pool| pool.eligible_replica_count() > 0)
}

fn unwatch_service(shared: &WatcherShared, service_id: &str) {
    let stream_to_abort = {
        let mut st = shared.state.lock().unwrap();
        if st.watched.remove(service_id).is_none() {
            return;
        }
        st.clear_retry_if_idle();
        shared.cv.notify_all();
        if st.watched.is_empty() && st.active_poll.is_some() {
            st.request_poll_restart()
        } else {
            None
        }
    };
    if let Some(stream) = stream_to_abort {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

pub(crate) fn duration_to_ms_ceil(d: Duration) -> u64 {
    if d.is_zero() {
        0
    } else {
        d.as_nanos().div_ceil(1_000_000) as u64
    }
}

/// Build the canonical JSON body for `POST /v1/internal/ingress/wakeup` shared by
/// [`ApiReplicaWakeup::wakeup_service`] and [`crate::load_report::LoadReporter`].
pub(crate) fn build_wakeup_body(
    service_id: &str,
    timeout_ms: u64,
    queued: u64,
    in_flight: u64,
) -> String {
    let mut obj = json::Map::new();
    obj.insert(
        "service_id".to_owned(),
        json::Value::String(service_id.to_owned()),
    );
    obj.insert("timeout_ms".to_owned(), json::Value::from(timeout_ms));
    obj.insert("queued".to_owned(), json::Value::from(queued));
    obj.insert("in_flight".to_owned(), json::Value::from(in_flight));
    obj.insert("wait".to_owned(), json::Value::Bool(false));
    json::to_string(&json::Value::Object(obj))
}

pub(crate) fn parse_wakeup_response(
    resp: &HttpResponse,
    directory: &ApiIngressDirectory,
) -> Result<u64, ApiClientError> {
    if resp.status != 202 {
        if (200..300).contains(&resp.status) {
            return Err(ApiClientError::InvalidResponse(format!(
                "expected 202 Accepted from wakeup, got HTTP {}",
                resp.status
            )));
        }
        let (code, stamp) = parse_error_envelope(&resp.body)?;
        directory.observe_stamp(stamp);
        return Err(api_error(resp.status, code, stamp));
    }

    let val = json::parse_bytes(&resp.body)?;
    let map = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("wakeup response is not a JSON object".into())
    })?;
    let (directory_epoch, directory_version) = required_directory_stamp(map)?;
    directory.observe_directory_version(directory_epoch, directory_version);
    Ok(directory_version)
}

/// [`ReplicaWakeup`] implementation posting non-blocking `POST /v1/internal/ingress/wakeup`
/// (`"wait": false`) for replica-pool services — or `POST /v1/sandboxes/<job_id>/resume?wait=false`
/// for single-sandbox `auto_resume` job tunnels — and watching the paired
/// [`DirectoryVersionWatcher`] so held requests are woken as soon as a ready replica appears in
/// the directory.
pub struct ApiReplicaWakeup {
    config: ApiClientConfig,
    client: HttpApiClient,
    directory: Arc<ApiIngressDirectory>,
    watcher: Arc<DirectoryVersionWatcher>,
    auto_resume_locks: Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

impl ApiReplicaWakeup {
    pub fn new(config: ApiClientConfig, directory: Arc<ApiIngressDirectory>) -> Self {
        let watcher = Arc::new(DirectoryVersionWatcher::new(
            config.clone(),
            Arc::clone(&directory),
        ));
        Self::with_watcher(config, directory, watcher)
    }

    pub fn with_watcher(
        config: ApiClientConfig,
        directory: Arc<ApiIngressDirectory>,
        watcher: Arc<DirectoryVersionWatcher>,
    ) -> Self {
        let client = HttpApiClient::new(config.clone());
        Self {
            config,
            client,
            directory,
            watcher,
            auto_resume_locks: Mutex::new(HashMap::new()),
        }
    }

    fn auto_resume_lock(&self, service_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.auto_resume_locks.lock().unwrap();
        if let Some(existing) = locks.get(service_id).and_then(Weak::upgrade) {
            return existing;
        }
        locks.retain(|_, weak| weak.strong_count() > 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(service_id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    fn auth_token(&self) -> Option<&str> {
        self.config
            .bearer_token
            .as_deref()
            .or(self.config.signer_token.as_deref())
    }

    pub fn watcher(&self) -> &Arc<DirectoryVersionWatcher> {
        &self.watcher
    }

    /// Wire both the watcher's refresh callback and the directory's ready-member activation
    /// listener to notify `coordinator` whenever a service gains a ready replica (either via
    /// version long-poll refresh, inline `/resume` activation, or pushed `/ingress/activate`).
    /// Holds weak references to avoid a coordinator -> wakeup -> watcher/directory reference cycle.
    pub fn attach_coordinator(&self, coordinator: Arc<ScaleFromZeroCoordinator>) {
        let weak = Arc::downgrade(&coordinator);
        let dir = Arc::clone(&self.directory);
        self.watcher.set_on_refresh(Arc::new(move |service_id| {
            if service_has_ready_replica(&dir, service_id)
                && let Some(coord) = weak.upgrade()
            {
                coord.notify_replica_ready(service_id);
            }
        }));

        let weak_coord = Arc::downgrade(&coordinator);
        let weak_watcher = Arc::downgrade(&self.watcher.shared);
        self.directory
            .register_activation_listener(Arc::new(move |service_id| {
                if let Some(watcher) = weak_watcher.upgrade() {
                    unwatch_service(&watcher, service_id);
                }
                if let Some(coord) = weak_coord.upgrade() {
                    coord.notify_replica_ready(service_id);
                }
            }));
    }

    /// Post a non-blocking `POST /v1/internal/ingress/wakeup` (`"wait": false`) for `service_id`
    /// and return the `directory_version` carried by the `202 Accepted` response.
    pub fn wakeup_service(
        &self,
        service_id: &str,
        demand: WakeDemand,
    ) -> Result<u64, ApiClientError> {
        if service_id.trim().is_empty() {
            return Err(ApiClientError::InvalidInput("empty service_id".into()));
        }
        let wait = demand.wait.min(MAX_WAKE_DEMAND_TTL);
        let timeout_ms = duration_to_ms_ceil(wait);
        let in_flight = self
            .directory
            .get_service_pool(service_id)
            .map_or(0, |pool| pool.total_in_flight());
        let body = build_wakeup_body(service_id, timeout_ms, demand.queued as u64, in_flight);

        let resp = self.client.request(
            "POST",
            INGRESS_WAKEUP_PATH,
            Some(body.as_bytes()),
            self.auth_token(),
            self.config.io_timeout,
        )?;

        parse_wakeup_response(&resp, &self.directory)
    }

    /// Post a non-blocking `POST /internal/v1/sandboxes/{job_id}/resume?wait=false` to wake a
    /// paused sandbox backing an `auto_resume` job tunnel.
    ///
    /// When `service_id` is `Some`, includes `"service_id"` in the JSON request body so
    /// `rvisor-infra-api` can validate a scoped router token (`rvrt_*`) against
    /// `(tenant_id, service_id)`. If the response carries an inline [`ReadyMemberActivation`],
    /// immediately applies it to the paired [`ApiIngressDirectory`].
    pub fn resume_sandbox_for_service(
        &self,
        job_id: JobId,
        service_id: Option<&str>,
    ) -> Result<Option<ReadyMemberActivation>, ApiClientError> {
        let path = sandbox_resume_path(job_id);
        let body = build_sandbox_resume_body(service_id);
        let resp = self.client.request(
            "POST",
            &path,
            Some(body.as_bytes()),
            self.auth_token(),
            self.config.io_timeout,
        )?;
        let activation =
            parse_sandbox_resume_response(&resp, &self.directory, service_id, Some(job_id))?;
        if let Some(ref act) = activation {
            let _ = self.directory.activate_ready_member(act.clone());
        }
        Ok(activation)
    }

    /// Post a non-blocking `POST /internal/v1/sandboxes/{job_id}/resume?wait=false`
    /// (`{"wait":false}`) to wake a paused sandbox backing an `auto_resume` job tunnel.
    pub fn resume_sandbox(&self, job_id: JobId) -> Result<(), ApiClientError> {
        self.resume_sandbox_for_service(job_id, None).map(|_| ())
    }
}

impl ReplicaWakeup for ApiReplicaWakeup {
    fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
        if let Some(target) = self.directory.auto_resume_target(service_id) {
            let svc_lock = self.auto_resume_lock(service_id);
            {
                let _guard = svc_lock.lock().unwrap();
                if service_has_ready_replica(&self.directory, service_id) {
                    return Ok(());
                }
                if self.watcher.is_watching(service_id) {
                    self.watcher.watch(service_id, Instant::now() + demand.wait);
                    return Ok(());
                }
                let _ = self
                    .resume_sandbox_for_service(target.job_id, Some(service_id))
                    .map_err(|e| WakeupError(e.to_string()))?;
                if service_has_ready_replica(&self.directory, service_id) {
                    return Ok(());
                }
                self.watcher.watch(service_id, Instant::now() + demand.wait);
            }
            self.watcher.refresh_service(service_id);
            return Ok(());
        }

        let _ = self
            .wakeup_service(service_id, demand)
            .map_err(|e| WakeupError(e.to_string()))?;

        self.watcher.watch(service_id, Instant::now() + demand.wait);
        self.watcher.refresh_service(service_id);
        Ok(())
    }
}
