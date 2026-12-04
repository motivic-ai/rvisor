use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::pool::{InFlightLease, RequestContext, ServicePool};

// ===========================================================================
// 3. Scale-From-Zero First-Bytes Hold Coordinator
// ===========================================================================

/// Error returned by [`ReplicaWakeup::ensure_replica`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WakeupError(pub String);

impl fmt::Display for WakeupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "replica wakeup error: {}", self.0)
    }
}

impl std::error::Error for WakeupError {}

/// Demand snapshot passed to [`ReplicaWakeup::ensure_replica`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WakeDemand {
    /// Requests held for the service, the one that triggered this call included.
    pub queued: usize,
    /// How long the triggering request can still be held; earlier holds have less.
    pub wait: Duration,
}

/// Pluggable control-plane hook invoked when traffic arrives for a service with 0 ready replicas.
pub trait ReplicaWakeup: Send + Sync {
    fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError>;
}

/// No-op wakeup hook returning an error (used when scale-from-zero is disabled).
#[derive(Default)]
pub struct NoopReplicaWakeup;

impl ReplicaWakeup for NoopReplicaWakeup {
    fn ensure_replica(&self, service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        Err(WakeupError(format!(
            "scale-from-zero wakeup not configured for service `{service_id}`"
        )))
    }
}

/// Default upper bound on a cold-start hold when no periodic load reporter is running
/// (the single wake post's demand entry at the control plane lives at most 60 s).
pub const DEFAULT_MAX_COLD_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Default upper bound on a cold-start hold when a periodic [`crate::load_report::LoadReporter`]
/// is running and refreshes demand every period.
pub const DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER: Duration = Duration::from_secs(600);

/// Bounds and timeouts protecting the proxy against DoS while holding scale-from-zero bytes.
#[derive(Clone, Debug)]
pub struct ScaleFromZeroConfig {
    pub cold_start_timeout: Duration,
    /// Upper bound on how long a request may be held waiting for a cold start. Defaults to 60 s
    /// without a periodic load reporter ([`DEFAULT_MAX_COLD_START_TIMEOUT`]) and 600 s with one
    /// ([`ScaleFromZeroConfig::with_load_reporter`], [`DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER`]).
    pub max_cold_start_timeout: Duration,
    pub max_held_connections_per_service: usize,
    pub max_held_per_service_cap: usize,
    pub max_held_connections_global: usize,
    pub max_held_bytes_global: usize,
    pub max_in_flight_demand_updates: usize,
}

impl ScaleFromZeroConfig {
    /// Default configuration when a periodic [`crate::load_report::LoadReporter`] is running to
    /// refresh demand while requests are held (`max_cold_start_timeout` = 600 s).
    pub fn with_load_reporter() -> Self {
        Self {
            max_cold_start_timeout: DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER,
            ..Self::default()
        }
    }
}

impl Default for ScaleFromZeroConfig {
    fn default() -> Self {
        Self {
            cold_start_timeout: Duration::from_secs(5),
            max_cold_start_timeout: DEFAULT_MAX_COLD_START_TIMEOUT,
            max_held_connections_per_service: 128,
            max_held_per_service_cap: 1024,
            max_held_connections_global: 4096,
            max_held_bytes_global: 64 * 1024 * 1024,
            max_in_flight_demand_updates: 64,
        }
    }
}

/// Error returned while waiting for a scale-from-zero replica.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScaleFromZeroError {
    NoReadyReplicas,
    HoldLimitExceeded,
    ColdStartTimeout,
    WakeupFailed(String),
}

pub(super) struct ServiceHoldState {
    pub(super) held: usize,
    pub(super) wake_gen: Option<u64>,
    reported_depth: usize,
    pub(super) wake_error: Option<String>,
}

pub(super) struct ScaleFromZeroState {
    global_held_conns: usize,
    global_held_bytes: usize,
    next_wake_gen: u64,
    pub(super) in_flight_demand_updates: usize,
    pub(super) services: HashMap<String, ServiceHoldState>,
}

struct DemandUpdateSlotGuard {
    pub(super) inner: Arc<ScaleFromZeroInner>,
}

impl Drop for DemandUpdateSlotGuard {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock().unwrap();
        st.in_flight_demand_updates = st.in_flight_demand_updates.saturating_sub(1);
    }
}

enum WakeAction {
    None,
    Initial {
        demand: WakeDemand,
        wake_gen: u64,
    },
    DemandUpdate {
        demand: WakeDemand,
        wake_gen: u64,
        slot: DemandUpdateSlotGuard,
    },
}

/// Snapshot of currently held scale-from-zero resources.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HoldStats {
    pub global_held_conns: usize,
    pub global_held_bytes: usize,
}

pub(super) struct ScaleFromZeroInner {
    pub(super) state: Mutex<ScaleFromZeroState>,
    cv: Condvar,
    async_notify: tokio::sync::Notify,
    demand_update_failures: AtomicU64,
    demand_updates_dropped: AtomicU64,
}

impl ScaleFromZeroInner {
    fn notify_replica_ready(&self, service_id: &str) {
        let mut st = self.state.lock().unwrap();
        let Some(entry) = st.services.get_mut(service_id) else {
            return;
        };
        entry.wake_gen = None;
        entry.wake_error = None;
        self.cv.notify_all();
        self.async_notify.notify_waiters();
    }

    fn notify_wakeup_failed(&self, service_id: &str, reason: impl Into<String>) {
        let mut st = self.state.lock().unwrap();
        let Some(entry) = st.services.get_mut(service_id) else {
            return;
        };
        entry.wake_gen = None;
        entry.wake_error = Some(reason.into());
        self.cv.notify_all();
        self.async_notify.notify_waiters();
    }

    fn notify_wakeup_failed_for_gen(
        &self,
        service_id: &str,
        wake_gen: u64,
        reason: impl Into<String>,
    ) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(entry) = st.services.get_mut(service_id) else {
            return false;
        };
        if entry.wake_gen != Some(wake_gen) {
            return false;
        }
        entry.wake_gen = None;
        entry.wake_error = Some(reason.into());
        self.cv.notify_all();
        self.async_notify.notify_waiters();
        true
    }

    fn is_wake_gen_active(&self, service_id: &str, wake_gen: u64) -> bool {
        let st = self.state.lock().unwrap();
        st.services
            .get(service_id)
            .is_some_and(|entry| entry.wake_gen == Some(wake_gen))
    }
}

/// Coordinates bounded first-bytes holding and coalesced clone wakeup for scale-from-zero services.
pub struct ScaleFromZeroCoordinator {
    config: ScaleFromZeroConfig,
    wakeup: Arc<dyn ReplicaWakeup>,
    pub(super) inner: Arc<ScaleFromZeroInner>,
}

impl ScaleFromZeroCoordinator {
    pub fn new(config: ScaleFromZeroConfig, wakeup: Arc<dyn ReplicaWakeup>) -> Self {
        Self {
            config,
            wakeup,
            inner: Arc::new(ScaleFromZeroInner {
                state: Mutex::new(ScaleFromZeroState {
                    global_held_conns: 0,
                    global_held_bytes: 0,
                    next_wake_gen: 1,
                    in_flight_demand_updates: 0,
                    services: HashMap::new(),
                }),
                cv: Condvar::new(),
                async_notify: tokio::sync::Notify::new(),
                demand_update_failures: AtomicU64::new(0),
                demand_updates_dropped: AtomicU64::new(0),
            }),
        }
    }

    pub fn config(&self) -> &ScaleFromZeroConfig {
        &self.config
    }

    pub fn hold_stats(&self) -> HoldStats {
        let st = self.inner.state.lock().unwrap();
        HoldStats {
            global_held_conns: st.global_held_conns,
            global_held_bytes: st.global_held_bytes,
        }
    }

    /// Return the number of requests currently held for `service_id`.
    pub fn held_count(&self, service_id: &str) -> usize {
        let st = self.inner.state.lock().unwrap();
        st.services.get(service_id).map_or(0, |s| s.held)
    }

    pub fn demand_update_failures(&self) -> u64 {
        self.inner.demand_update_failures.load(Ordering::Acquire)
    }

    pub fn demand_updates_dropped(&self) -> u64 {
        self.inner.demand_updates_dropped.load(Ordering::Acquire)
    }

    /// Notify waiters that at least one replica for `service_id` is now attached and ready.
    pub fn notify_replica_ready(&self, service_id: &str) {
        self.inner.notify_replica_ready(service_id);
    }

    /// Notify waiters that waking `service_id` failed so held clients fail fast.
    pub fn notify_wakeup_failed(&self, service_id: &str, reason: impl Into<String>) {
        self.inner.notify_wakeup_failed(service_id, reason);
    }

    fn effective_hold_timeout(&self, pool: &ServicePool) -> Duration {
        pool.hold_timeout()
            .unwrap_or(self.config.cold_start_timeout)
            .min(self.config.max_cold_start_timeout)
    }

    fn effective_max_held_per_service(&self, pool: &ServicePool) -> usize {
        pool.max_held()
            .unwrap_or(self.config.max_held_connections_per_service)
            .min(self.config.max_held_per_service_cap)
    }

    fn register_hold(
        &self,
        service_id: &str,
        held_bytes_len: usize,
        hold_timeout: Duration,
        max_held_per_service: usize,
    ) -> Result<WakeAction, ScaleFromZeroError> {
        let mut st = self.inner.state.lock().unwrap();
        let svc_held = st.services.get(service_id).map_or(0, |s| s.held);
        if st.global_held_conns >= self.config.max_held_connections_global
            || svc_held >= max_held_per_service
            || st.global_held_bytes.saturating_add(held_bytes_len)
                > self.config.max_held_bytes_global
        {
            return Err(ScaleFromZeroError::HoldLimitExceeded);
        }
        st.global_held_conns += 1;
        st.global_held_bytes += held_bytes_len;
        let new_held = svc_held + 1;
        let demand = WakeDemand {
            queued: new_held,
            wait: hold_timeout,
        };

        // A wake is due on the first hold or when an earlier one was satisfied/failed and holds remain.
        let need_initial = st
            .services
            .get(service_id)
            .is_none_or(|s| s.wake_gen.is_none());
        if need_initial {
            let wake_gen = st.next_wake_gen;
            st.next_wake_gen = st.next_wake_gen.wrapping_add(1);
            let entry = st
                .services
                .entry(service_id.to_owned())
                .or_insert(ServiceHoldState {
                    held: 0,
                    wake_gen: None,
                    reported_depth: 0,
                    wake_error: None,
                });
            entry.held = new_held;
            entry.wake_gen = Some(wake_gen);
            entry.reported_depth = new_held;
            entry.wake_error = None;
            return Ok(WakeAction::Initial { demand, wake_gen });
        }

        let (wake_gen, should_update) = {
            let entry = st.services.get_mut(service_id).unwrap();
            entry.held = new_held;
            let wake_gen = entry.wake_gen.unwrap();
            let should_update = new_held >= entry.reported_depth.saturating_mul(2);
            (wake_gen, should_update)
        };
        if should_update {
            if st.in_flight_demand_updates >= self.config.max_in_flight_demand_updates {
                self.inner
                    .demand_updates_dropped
                    .fetch_add(1, Ordering::AcqRel);
                return Ok(WakeAction::None);
            }
            st.services.get_mut(service_id).unwrap().reported_depth = new_held;
            st.in_flight_demand_updates += 1;
            Ok(WakeAction::DemandUpdate {
                demand,
                wake_gen,
                slot: DemandUpdateSlotGuard {
                    inner: Arc::clone(&self.inner),
                },
            })
        } else {
            Ok(WakeAction::None)
        }
    }

    /// Acquire a ready replica immediately, or if the service has 0 ready replicas and
    /// `scale_from_zero == true`, hold the client's first bytes up to `cold_start_timeout`
    /// while invoking [`ReplicaWakeup::ensure_replica`] (coalesced across concurrent arrivals).
    pub fn acquire_or_hold(
        &self,
        pool: &ServicePool,
        held_bytes_len: usize,
        ctx: &RequestContext,
    ) -> Result<InFlightLease, ScaleFromZeroError> {
        if let Some(lease) = pool.acquire_replica(ctx) {
            return Ok(lease);
        }
        if !pool.scale_from_zero() {
            return Err(ScaleFromZeroError::NoReadyReplicas);
        }

        let service_id = pool.service_id().to_owned();
        let hold_timeout = self.effective_hold_timeout(pool);
        let max_held_per_service = self.effective_max_held_per_service(pool);
        let wake_action = self.register_hold(
            &service_id,
            held_bytes_len,
            hold_timeout,
            max_held_per_service,
        )?;

        // RAII guard ensures held connection/byte budgets are ALWAYS released on every exit path.
        let _budget = HoldBudgetGuard {
            inner: Arc::clone(&self.inner),
            service_id: service_id.clone(),
            held_bytes_len,
        };
        let deadline = Instant::now() + hold_timeout;

        match wake_action {
            WakeAction::None => {}
            WakeAction::Initial { demand, wake_gen } => {
                if self.inner.is_wake_gen_active(&service_id, wake_gen)
                    && let Err(err) = self.wakeup.ensure_replica(&service_id, demand)
                    && self
                        .inner
                        .notify_wakeup_failed_for_gen(&service_id, wake_gen, err.0.clone())
                {
                    return Err(ScaleFromZeroError::WakeupFailed(err.0));
                }
            }
            WakeAction::DemandUpdate {
                demand,
                wake_gen,
                slot,
            } => {
                let _slot = slot;
                if self.inner.is_wake_gen_active(&service_id, wake_gen) {
                    if self.wakeup.ensure_replica(&service_id, demand).is_err() {
                        self.inner
                            .demand_update_failures
                            .fetch_add(1, Ordering::AcqRel);
                    } else {
                        self.inner.cv.notify_all();
                        self.inner.async_notify.notify_waiters();
                    }
                }
            }
        }

        let mut st = self.inner.state.lock().unwrap();
        loop {
            if let Some(lease) = pool.acquire_replica(ctx) {
                if let Some(entry) = st.services.get_mut(&service_id)
                    && entry.wake_gen.take().is_some()
                {
                    self.inner.cv.notify_all();
                    self.inner.async_notify.notify_waiters();
                }
                return Ok(lease);
            }
            if let Some(err) = st
                .services
                .get(&service_id)
                .and_then(|entry| entry.wake_error.as_ref())
            {
                return Err(ScaleFromZeroError::WakeupFailed(err.clone()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ScaleFromZeroError::ColdStartTimeout);
            }
            let wait_for = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(25));
            let (new_st, _) = self.inner.cv.wait_timeout(st, wait_for).unwrap();
            st = new_st;
        }
    }

    /// Non-blocking async variant of [`Self::acquire_or_hold`] for Tokio-based L7 routers.
    ///
    /// Runs [`ReplicaWakeup::ensure_replica`] on a blocking worker thread (coalesced across
    /// concurrent HTTP/1.1 requests and HTTP/2 streams) so single-core Tokio reactors never stall,
    /// and enforces the exact same hold budgets and `cold_start_timeout`.
    pub async fn acquire_or_hold_async(
        &self,
        pool: &ServicePool,
        held_bytes_len: usize,
        ctx: &RequestContext,
        load_ttl: Option<Duration>,
        wakeup_override: Option<&Arc<dyn ReplicaWakeup>>,
    ) -> Result<InFlightLease, ScaleFromZeroError> {
        if let Some(lease) = pool.acquire_replica_with_load_ttl(ctx, load_ttl) {
            return Ok(lease);
        }
        if !pool.scale_from_zero() {
            return Err(ScaleFromZeroError::NoReadyReplicas);
        }

        let service_id = pool.service_id().to_owned();
        let hold_timeout = self.effective_hold_timeout(pool);
        let max_held_per_service = self.effective_max_held_per_service(pool);
        let wake_action = self.register_hold(
            &service_id,
            held_bytes_len,
            hold_timeout,
            max_held_per_service,
        )?;

        let _budget = HoldBudgetGuard {
            inner: Arc::clone(&self.inner),
            service_id: service_id.clone(),
            held_bytes_len,
        };

        match wake_action {
            WakeAction::None => {}
            WakeAction::Initial { demand, wake_gen } => {
                let wakeup = wakeup_override
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::clone(&self.wakeup));
                let inner_bg = Arc::clone(&self.inner);
                let svc_bg = service_id.clone();
                tokio::task::spawn_blocking(move || {
                    if !inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                        return;
                    }
                    match wakeup.ensure_replica(&svc_bg, demand) {
                        Ok(()) => {
                            if inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                                inner_bg.cv.notify_all();
                                inner_bg.async_notify.notify_waiters();
                            }
                        }
                        Err(err) => {
                            inner_bg.notify_wakeup_failed_for_gen(&svc_bg, wake_gen, err.0);
                        }
                    }
                });
            }
            WakeAction::DemandUpdate {
                demand,
                wake_gen,
                slot,
            } => {
                let wakeup = wakeup_override
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::clone(&self.wakeup));
                let inner_bg = Arc::clone(&self.inner);
                let svc_bg = service_id.clone();
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    if !inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                        return;
                    }
                    match wakeup.ensure_replica(&svc_bg, demand) {
                        Ok(()) => {
                            if inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                                inner_bg.cv.notify_all();
                                inner_bg.async_notify.notify_waiters();
                            }
                        }
                        Err(_) => {
                            inner_bg
                                .demand_update_failures
                                .fetch_add(1, Ordering::AcqRel);
                        }
                    }
                });
            }
        }

        let deadline = Instant::now() + hold_timeout;
        loop {
            // Register waiter BEFORE checking pool/error state to avoid lost wakeups.
            let notified = self.inner.async_notify.notified();
            if let Some(lease) = pool.acquire_replica_with_load_ttl(ctx, load_ttl) {
                let mut st = self.inner.state.lock().unwrap();
                if let Some(entry) = st.services.get_mut(&service_id)
                    && entry.wake_gen.take().is_some()
                {
                    self.inner.cv.notify_all();
                    self.inner.async_notify.notify_waiters();
                }
                return Ok(lease);
            }
            {
                let st = self.inner.state.lock().unwrap();
                if let Some(err) = st
                    .services
                    .get(&service_id)
                    .and_then(|entry| entry.wake_error.as_ref())
                {
                    return Err(ScaleFromZeroError::WakeupFailed(err.clone()));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ScaleFromZeroError::ColdStartTimeout);
            }
            let wait_for = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(5));
            let _ = tokio::time::timeout(wait_for, notified).await;
        }
    }
}

struct HoldBudgetGuard {
    inner: Arc<ScaleFromZeroInner>,
    service_id: String,
    held_bytes_len: usize,
}

impl Drop for HoldBudgetGuard {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock().unwrap();
        st.global_held_conns = st.global_held_conns.saturating_sub(1);
        st.global_held_bytes = st.global_held_bytes.saturating_sub(self.held_bytes_len);
        if let Some(entry) = st.services.get_mut(&self.service_id) {
            entry.held = entry.held.saturating_sub(1);
            if entry.held == 0 {
                st.services.remove(&self.service_id);
            }
        }
    }
}

/// Format an explicit HTTP/1.1 `503 Service Unavailable` response with `Retry-After`.
pub fn format_http_503_retry_after(retry_after_secs: u64, reason: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 503 Service Unavailable\r\nRetry-After: {retry_after_secs}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        reason.len(),
        reason
    )
    .into_bytes()
}
