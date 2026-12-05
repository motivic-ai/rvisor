use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use super::MAX_WAKEUP_TIMEOUT_MS;
use crate::directory::{
    IngressDirectory, IngressServiceLookup, IngressTarget, ReplicaEndpoint, ReplicaState,
};
use crate::functions::{DEFAULT_MAX_REPLICAS, DEFAULT_TARGET_CONCURRENCY};

const MAX_WAKE_DEMAND_ENTRIES: usize = 16_384;
use crate::routes::ApiState;

/// Bounded concurrent waiter counter for `GET /v1/internal/ingress/version`,
/// kept below `max_connections` so parked long-pollers cannot starve normal requests.
#[derive(Debug)]
pub(crate) struct VersionWaiterSlots {
    used: Arc<AtomicUsize>,
    max: usize,
}

impl VersionWaiterSlots {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            used: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    pub(crate) fn active(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    pub(super) fn try_acquire(&self) -> Option<VersionWaiterGuard> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()?;
        Some(VersionWaiterGuard(Arc::clone(&self.used)))
    }
}

pub(super) struct VersionWaiterGuard(Arc<AtomicUsize>);

impl Drop for VersionWaiterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

// ============================================================================
// 1. Scale-From-Zero Wakeup Trait & Default Implementation
// ============================================================================

/// Parameters parsed from `POST /v1/internal/ingress/wakeup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressWakeupRequest {
    pub service_id: String,
    pub hostname: Option<String>,
    pub timeout: Duration,
    /// Held/queued request count reported by the edge (`1` when omitted).
    pub queued: u64,
    /// In-flight request count reported by the caller (`0` when omitted).
    pub in_flight: u64,
    /// Wait for a ready replica (`true`, default) or return `202 Accepted` at once (`false`).
    pub wait: bool,
}

/// Active wake demand recorded for one replica-pool service.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceWakeDemand {
    /// Bounded desired replica count (`min(ceil((queued + in_flight) / target), max_replicas)`).
    pub desired_replicas: u32,
    /// Replicas requested to start that are not yet ready in the directory.
    pub starting_replicas: u32,
    /// Largest `queued` count observed during the active demand window.
    pub peak_queued: u64,
    /// Largest `in_flight` count observed during the active demand window.
    pub peak_in_flight: u64,
    /// Monotonic instant after which the desired count expires if not refreshed.
    pub expires_at: Instant,
    /// Monotonic instant after which `starting_replicas` stop counting as capacity.
    /// Set by posts that raise what the pool was asked to start (`delta_to_start > 0`)
    /// and never extended by posts with `delta_to_start == 0`.
    pub starting_expires_at: Option<Instant>,
}

struct WakeDemandEntry {
    entry_id: u64,
    starting_epoch: u64,
    generation: u64,
    desired_replicas: u32,
    starting_target: u32,
    starting_replicas: u32,
    peak_queued: u64,
    peak_in_flight: u64,
    expires_at: Instant,
    starting_expires_at: Option<Instant>,
}

impl WakeDemandEntry {
    fn snapshot(&self, now: Instant) -> ServiceWakeDemand {
        let starting_active = self.starting_expires_at.is_some_and(|exp| exp > now);
        ServiceWakeDemand {
            desired_replicas: self.desired_replicas,
            starting_replicas: if starting_active {
                self.starting_replicas
            } else {
                0
            },
            peak_queued: self.peak_queued,
            peak_in_flight: self.peak_in_flight,
            expires_at: self.expires_at,
            starting_expires_at: if starting_active {
                self.starting_expires_at
            } else {
                None
            },
        }
    }
}

struct WakeDemandSnapshot {
    starting_epoch: u64,
    generation: u64,
    desired_replicas: u32,
    starting_target: u32,
    starting_replicas: u32,
    peak_queued: u64,
    peak_in_flight: u64,
    expires_at: Instant,
    starting_expires_at: Option<Instant>,
}

pub(crate) struct WakeDemandUndo {
    service_id: String,
    entry_id: u64,
    starting_epoch: u64,
    generation: u64,
    created_entry: bool,
    delta_to_start: u32,
    prev: Option<WakeDemandSnapshot>,
}

pub(crate) struct WakeDemandOutcome {
    pub(crate) desired_replicas: u32,
    pub(crate) delta_to_start: u32,
    pub(crate) undo: Option<WakeDemandUndo>,
}

#[derive(Default)]
struct WakeDemandState {
    next_id: u64,
    entries: HashMap<String, WakeDemandEntry>,
}

/// Idempotent per-service demand tracker shared by blocking and non-blocking wake posts.
#[derive(Default)]
pub(crate) struct WakeDemandTracker {
    state: Mutex<WakeDemandState>,
}

impl WakeDemandTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self, service_id: &str, now: Instant) -> Option<ServiceWakeDemand> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entries
            .get(service_id)
            .filter(|entry| entry.expires_at > now)
            .map(|entry| entry.snapshot(now))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &self,
        service_id: &str,
        queued: u64,
        in_flight: u64,
        ready_replicas: u32,
        target_concurrency: u32,
        max_replicas: u32,
        timeout: Duration,
        now: Instant,
    ) -> WakeDemandOutcome {
        if timeout.is_zero() || max_replicas == 0 {
            return WakeDemandOutcome {
                desired_replicas: 0,
                delta_to_start: 0,
                undo: None,
            };
        }
        let total_demand = queued.saturating_add(in_flight);
        if total_demand == 0 {
            return WakeDemandOutcome {
                desired_replicas: 0,
                delta_to_start: 0,
                undo: None,
            };
        }
        let target = u64::from(target_concurrency.max(1));
        let needed = u32::try_from(total_demand.div_ceil(target))
            .unwrap_or(u32::MAX)
            .min(max_replicas);
        let new_expires_at = now + timeout;

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .entries
            .get(service_id)
            .is_some_and(|entry| entry.expires_at <= now)
        {
            state.entries.remove(service_id);
        }

        if state.entries.contains_key(service_id) {
            state.next_id = state.next_id.wrapping_add(1);
            let next_gen = state.next_id;
            let entry = state.entries.get_mut(service_id).expect("checked above");
            let prev = WakeDemandSnapshot {
                starting_epoch: entry.starting_epoch,
                generation: entry.generation,
                desired_replicas: entry.desired_replicas,
                starting_target: entry.starting_target,
                starting_replicas: entry.starting_replicas,
                peak_queued: entry.peak_queued,
                peak_in_flight: entry.peak_in_flight,
                expires_at: entry.expires_at,
                starting_expires_at: entry.starting_expires_at,
            };

            let starting_active = entry.starting_expires_at.is_some_and(|exp| exp > now);
            let still_starting = if starting_active {
                entry
                    .starting_target
                    .saturating_sub(ready_replicas)
                    .min(entry.starting_replicas)
            } else {
                0
            };

            let effective_capacity = ready_replicas.saturating_add(still_starting);
            entry.generation = next_gen;
            entry.peak_queued = entry.peak_queued.max(queued);
            entry.peak_in_flight = entry.peak_in_flight.max(in_flight);
            entry.expires_at = entry.expires_at.max(new_expires_at);

            if needed <= effective_capacity {
                if still_starting == 0 {
                    entry.starting_target = 0;
                    entry.starting_replicas = 0;
                    entry.starting_expires_at = None;
                    entry.desired_replicas = needed;
                } else {
                    entry.starting_replicas = still_starting;
                    entry.desired_replicas = entry.desired_replicas.max(needed);
                }
                return WakeDemandOutcome {
                    desired_replicas: entry.desired_replicas,
                    delta_to_start: 0,
                    undo: None,
                };
            }

            let delta_to_start = needed - effective_capacity;
            let new_starting = still_starting.saturating_add(delta_to_start);
            if still_starting == 0 {
                entry.starting_epoch = next_gen;
                entry.starting_expires_at = Some(new_expires_at);
            } else {
                entry.starting_expires_at = Some(
                    entry
                        .starting_expires_at
                        .map_or(new_expires_at, |exp| exp.max(new_expires_at)),
                );
            }
            entry.starting_target = needed;
            entry.starting_replicas = new_starting;
            entry.desired_replicas = needed;

            let undo = WakeDemandUndo {
                service_id: service_id.to_owned(),
                entry_id: entry.entry_id,
                starting_epoch: entry.starting_epoch,
                generation: entry.generation,
                created_entry: false,
                delta_to_start,
                prev: Some(prev),
            };
            return WakeDemandOutcome {
                desired_replicas: needed,
                delta_to_start,
                undo: Some(undo),
            };
        }

        if state.entries.len() >= MAX_WAKE_DEMAND_ENTRIES {
            state.entries.retain(|_, entry| entry.expires_at > now);
            while state.entries.len() >= MAX_WAKE_DEMAND_ENTRIES {
                let oldest = state
                    .entries
                    .iter()
                    .min_by_key(|(sid, entry)| (entry.expires_at, sid.as_str()))
                    .map(|(sid, _)| sid.clone());
                match oldest {
                    Some(sid) => {
                        state.entries.remove(&sid);
                    }
                    None => break,
                }
            }
        }

        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        let delta_to_start = needed.saturating_sub(ready_replicas);
        let (starting_target, starting_expires_at) = if delta_to_start > 0 {
            (needed, Some(new_expires_at))
        } else {
            (0, None)
        };
        state.entries.insert(
            service_id.to_owned(),
            WakeDemandEntry {
                entry_id: id,
                starting_epoch: id,
                generation: id,
                desired_replicas: needed,
                starting_target,
                starting_replicas: delta_to_start,
                peak_queued: queued,
                peak_in_flight: in_flight,
                expires_at: new_expires_at,
                starting_expires_at,
            },
        );
        let undo = (delta_to_start > 0).then(|| WakeDemandUndo {
            service_id: service_id.to_owned(),
            entry_id: id,
            starting_epoch: id,
            generation: id,
            created_entry: true,
            delta_to_start,
            prev: None,
        });
        WakeDemandOutcome {
            desired_replicas: needed,
            delta_to_start,
            undo,
        }
    }

    pub(crate) fn rollback(&self, undo: WakeDemandUndo) {
        if undo.delta_to_start == 0 {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.entries.get_mut(&undo.service_id) else {
            return;
        };
        if entry.entry_id != undo.entry_id {
            return;
        }
        if entry.generation == undo.generation {
            if undo.created_entry {
                state.entries.remove(&undo.service_id);
            } else if let Some(prev) = undo.prev {
                entry.starting_epoch = prev.starting_epoch;
                entry.generation = prev.generation;
                entry.desired_replicas = prev.desired_replicas;
                entry.starting_target = prev.starting_target;
                entry.starting_replicas = prev.starting_replicas;
                entry.peak_queued = prev.peak_queued;
                entry.peak_in_flight = prev.peak_in_flight;
                entry.expires_at = prev.expires_at;
                entry.starting_expires_at = prev.starting_expires_at;
            }
            return;
        }
        // Another call updated this entry concurrently; undo only this call's delta
        // if the same starting wave is still active, and bump generation so an earlier
        // call cannot restore a snapshot that included our rolled-back delta.
        if entry.starting_epoch == undo.starting_epoch {
            state.next_id = state.next_id.wrapping_add(1);
            let next_gen = state.next_id;
            let entry = state
                .entries
                .get_mut(&undo.service_id)
                .expect("checked above");
            entry.generation = next_gen;
            entry.starting_replicas = entry.starting_replicas.saturating_sub(undo.delta_to_start);
            entry.starting_target = entry.starting_target.saturating_sub(undo.delta_to_start);
            if entry.starting_replicas == 0 {
                entry.starting_target = 0;
                entry.starting_expires_at = None;
            }
        }
    }
}

/// Successful scale-from-zero wakeup response returned on `200 OK`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressWakeupResult {
    pub ready: bool,
    pub endpoint: SocketAddr,
    pub job_id: JobId,
    pub directory_version: u64,
}

/// Error returned by [`IngressWakeupHandler::wakeup_service`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IngressWakeupError {
    /// Service is not registered on any currently routable ingress route (`404`).
    ServiceNotFound {
        service_id: String,
        directory_version: u64,
    },
    /// Replica did not become ready before `timeout` elapsed (`504`).
    Timeout {
        service_id: String,
        directory_version: u64,
        retry_after_secs: Option<u64>,
    },
    /// Service has no ready replica and cannot be woken right now (`503`).
    Unavailable {
        message: String,
        directory_version: u64,
        retry_after_secs: Option<u64>,
    },
    /// Request parameters were rejected (`400`).
    InvalidRequest(String),
}

impl fmt::Display for IngressWakeupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServiceNotFound { service_id, .. } => {
                write!(f, "service `{service_id}` not found in ingress directory")
            }
            Self::Timeout { service_id, .. } => {
                write!(
                    f,
                    "timed out waiting for ready replica for service `{service_id}`"
                )
            }
            Self::Unavailable { message, .. } => f.write_str(message),
            Self::InvalidRequest(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for IngressWakeupError {}

/// Pluggable scale-from-zero wakeup handler backing `POST /v1/internal/ingress/wakeup`.
pub trait IngressWakeupHandler: Send + Sync {
    fn wakeup_service(
        &self,
        request: &IngressWakeupRequest,
        ingress: &IngressDirectory,
    ) -> Result<IngressWakeupResult, IngressWakeupError>;

    /// Start scaling for `request` without waiting for replicas to become ready (`"wait": false`).
    ///
    /// Called only when idempotent demand accounting determines `delta > 0` additional replicas
    /// need to be started to reach the bounded `desired` count.
    fn scale_service(
        &self,
        _request: &IngressWakeupRequest,
        _desired: u32,
        _delta: u32,
        ingress: &IngressDirectory,
    ) -> Result<u64, IngressWakeupError> {
        Ok(ingress.directory_version())
    }
}

/// Default [`IngressWakeupHandler`] backed directly by [`IngressDirectory`].
///
/// - If a routable `ReplicaPool` route for `service_id` already has a `Ready` replica
///   with a valid `SocketAddr`, returns `Ok(IngressWakeupResult)` immediately.
/// - If `service_id` is unknown (or only bound to an unverified/revoked custom domain),
///   returns [`IngressWakeupError::ServiceNotFound`].
/// - If the service exists with `scale_from_zero == false` and zero ready replicas,
///   returns [`IngressWakeupError::Unavailable`].
/// - If `scale_from_zero == true` and zero ready replicas exist, waits up to `timeout`
///   for an external updater to register a ready replica in `ingress`, returning
///   [`IngressWakeupError::Timeout`] if the deadline expires.
#[derive(Copy, Clone, Debug, Default)]
pub struct DefaultIngressWakeupHandler;

impl IngressWakeupHandler for DefaultIngressWakeupHandler {
    fn wakeup_service(
        &self,
        request: &IngressWakeupRequest,
        ingress: &IngressDirectory,
    ) -> Result<IngressWakeupResult, IngressWakeupError> {
        default_wakeup_service(request, ingress, None)
    }
}

pub(super) fn default_wakeup_service(
    request: &IngressWakeupRequest,
    ingress: &IngressDirectory,
    stop: Option<&AtomicBool>,
) -> Result<IngressWakeupResult, IngressWakeupError> {
    let clamped_timeout = request
        .timeout
        .min(Duration::from_millis(MAX_WAKEUP_TIMEOUT_MS));
    let deadline = Instant::now() + clamped_timeout;

    loop {
        match ingress.lookup_service(&request.service_id, request.hostname.as_deref()) {
            IngressServiceLookup::NotFound { directory_version } => {
                return Err(IngressWakeupError::ServiceNotFound {
                    service_id: request.service_id.clone(),
                    directory_version,
                });
            }
            IngressServiceLookup::Found {
                route,
                directory_version,
            } => {
                let IngressTarget::ReplicaPool {
                    scale_from_zero,
                    replicas,
                    ..
                } = route.target
                else {
                    return Err(IngressWakeupError::ServiceNotFound {
                        service_id: request.service_id.clone(),
                        directory_version,
                    });
                };

                if let Some((job_id, endpoint)) = select_ready_replica(&replicas) {
                    return Ok(IngressWakeupResult {
                        ready: true,
                        endpoint,
                        job_id,
                        directory_version,
                    });
                }

                if !scale_from_zero {
                    return Err(IngressWakeupError::Unavailable {
                        message: format!(
                            "service `{}` has no ready replicas and scale_from_zero is disabled",
                            request.service_id
                        ),
                        directory_version,
                        retry_after_secs: Some(1),
                    });
                }

                if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
                    return Err(IngressWakeupError::Unavailable {
                        message: "API server is shutting down".to_owned(),
                        directory_version,
                        retry_after_secs: Some(1),
                    });
                }

                let now = Instant::now();
                if now >= deadline {
                    return Err(IngressWakeupError::Timeout {
                        service_id: request.service_id.clone(),
                        directory_version,
                        retry_after_secs: Some(1),
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                let _ = ingress.wait_for_version_gt(directory_version, remaining, stop);
            }
        }
    }
}

fn count_ready_replicas(replicas: &[ReplicaEndpoint]) -> u32 {
    let mut count = 0u32;
    for rep in replicas {
        if rep.state == ReplicaState::Ready
            && rep
                .address
                .as_endpoint()
                .is_some_and(|ep| ep.parse::<SocketAddr>().is_ok())
        {
            count = count.saturating_add(1);
        }
    }
    count
}

pub(super) fn apply_wake_demand(
    request: &IngressWakeupRequest,
    state: &ApiState,
) -> Result<(u64, WakeDemandOutcome), IngressWakeupError> {
    match state
        .ingress
        .lookup_service(&request.service_id, request.hostname.as_deref())
    {
        IngressServiceLookup::NotFound { directory_version } => {
            Err(IngressWakeupError::ServiceNotFound {
                service_id: request.service_id.clone(),
                directory_version,
            })
        }
        IngressServiceLookup::Found {
            route,
            directory_version,
        } => {
            let IngressTarget::ReplicaPool {
                tenant_id,
                scale_from_zero,
                replicas,
                ..
            } = route.target
            else {
                return Err(IngressWakeupError::ServiceNotFound {
                    service_id: request.service_id.clone(),
                    directory_version,
                });
            };
            let ready = count_ready_replicas(&replicas);
            if ready == 0 && !scale_from_zero {
                return Err(IngressWakeupError::Unavailable {
                    message: format!(
                        "service `{}` has no ready replicas and scale_from_zero is disabled",
                        request.service_id
                    ),
                    directory_version,
                    retry_after_secs: Some(1),
                });
            }
            let (target_concurrency, max_replicas) = state
                .functions
                .get(tenant_id, &request.service_id)
                .map_or((DEFAULT_TARGET_CONCURRENCY, DEFAULT_MAX_REPLICAS), |pool| {
                    (pool.target_concurrency.max(1), pool.max_replicas)
                });
            let outcome = state.wake_demand.record(
                &request.service_id,
                request.queued,
                request.in_flight,
                ready,
                target_concurrency,
                max_replicas,
                request.timeout,
                Instant::now(),
            );
            let final_ver = if outcome.delta_to_start > 0 {
                let scale_res = if let Some(ref handler) = state.ingress_wakeup_handler {
                    handler.scale_service(
                        request,
                        outcome.desired_replicas,
                        outcome.delta_to_start,
                        &state.ingress,
                    )
                } else {
                    crate::functions::scale_function_pool_for_wakeup(
                        state,
                        tenant_id,
                        &request.service_id,
                        outcome.desired_replicas,
                    )
                };
                match scale_res {
                    Ok(v) => v,
                    Err(err) => {
                        if let Some(undo) = outcome.undo {
                            state.wake_demand.rollback(undo);
                        }
                        return Err(err);
                    }
                }
            } else {
                directory_version
            };
            Ok((final_ver, outcome))
        }
    }
}

fn select_ready_replica(replicas: &[ReplicaEndpoint]) -> Option<(JobId, SocketAddr)> {
    let mut best: Option<(u32, JobId, SocketAddr)> = None;
    for rep in replicas {
        if rep.state != ReplicaState::Ready {
            continue;
        }
        let Some(addr) = rep
            .address
            .as_endpoint()
            .and_then(|ep| ep.parse::<SocketAddr>().ok())
        else {
            continue;
        };
        match best {
            None => best = Some((rep.reported_load_score, rep.job_id, addr)),
            Some((best_score, _, _)) if rep.reported_load_score < best_score => {
                best = Some((rep.reported_load_score, rep.job_id, addr));
            }
            _ => {}
        }
    }
    best.map(|(_, job_id, addr)| (job_id, addr))
}

// ============================================================================
// 2. Remote TLS 1.3 Signer Trait, RFC 8446 §4.4.3 Validator & Rate Limiter
// ============================================================================
