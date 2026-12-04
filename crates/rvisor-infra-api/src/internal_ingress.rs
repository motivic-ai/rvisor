//! Internal ingress, wakeup, certificate fetch, remote TLS 1.3 signing, and network
//! alias lookup endpoints consumed by `rvisor-infra-edge` and `rvisor-worker-switch`
//! (Issues #12 & #105).
//!
//! Wire contract aligns byte-for-byte with `rvisor-infra-edge::api_client`:
//! - `GET /v1/internal/aliases?network_id=<u64>&alias=<name>` (Admin-only)
//! - `POST /v1/internal/ingress/wakeup` (Admin or scoped service router token, pluggable
//!   [`IngressWakeupHandler`])
//! - `POST /v1/internal/ingress/certs/fetch` (Admin or dedicated `ingress_signer_token`,
//!   backed by [`CertificateKeySource::fetch_for_sni_signer`] with strict tenant &
//!   hostname ownership verification)
//! - `POST /v1/internal/ingress/sign` (Admin or dedicated `ingress_signer_token`,
//!   strict RFC 8446 §4.4.3 98-byte server `CertificateVerify` prefix validation,
//!   per-tenant token-bucket rate limiting, pluggable [`IngressRemoteSigner`], in-process
//!   [`RingIngressRemoteSigner`] by default in the binary)
//! - `GET /v1/internal/ingress/service-auth?service_id=<id>` and
//!   `POST /v1/internal/ingress/service-auth/verify` (Admin or `ingress_signer_token`;
//!   see [`crate::service_auth`])
//! - `GET /v1/internal/ingress/version?after=<u64>&timeout_ms=<u64>[&epoch=<16-hex>]`
//!   (Admin, `ingress_signer_token`, or scoped service router token)
//!
//! Every JSON response under `/v1/internal/ingress/` (and the edge's two lookups,
//! `GET /v1/ingress/lookup` and `GET /v1/ingress/acme/<host>/<token>`) that carries
//! `directory_version` also carries `directory_epoch` (16 lower-case hex digits).
//! Versions compare only within one epoch; passing `epoch` on `/version` answers at once
//! without parking when the epoch differs. Each API process holds its own in-memory
//! directory, counter, and epoch.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair,
};
use rvisor_protocol::{JobId, TenantId};

use crate::directory::{
    CertificateMaterial, DirectoryError, DomainKind, IngressDirectory, IngressLookupOutcome,
    IngressLookupRecord, IngressServiceLookup, IngressTarget, PLATFORM_WILDCARD_TENANT_ID,
    ReplicaEndpoint, ReplicaState, normalize_dns_label, parse_directory_epoch,
};
use crate::functions::{DEFAULT_MAX_REPLICAS, DEFAULT_TARGET_CONCURRENCY};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::locations::LOCATIONS_PREFIX;
use crate::router_tokens::{
    RouterTokenScope, dispatch_internal_router_tokens, router_scope_forbidden,
};
use crate::routes::{ApiState, extract_bearer_token, get_non_null};
use crate::routes_m5::{parse_json_body_object, require_admin};
use crate::service_auth::{
    SERVICE_AUTH_SNAPSHOT_PATH, SERVICE_AUTH_VERIFY_PATH, handle_internal_service_auth_snapshot,
    handle_internal_service_auth_verify,
};
use crate::tenancy::{AuthIdentity, TokenBucket};

/// Default wakeup wait timeout (ms) when the caller omits `timeout_ms`.
pub const DEFAULT_WAKEUP_TIMEOUT_MS: u64 = 5_000;

/// Upper bound on wakeup wait timeout (ms) enforced by [`DefaultIngressWakeupHandler`].
pub const MAX_WAKEUP_TIMEOUT_MS: u64 = 60_000;

/// Path of the directory version long-poll endpoint.
pub const INGRESS_VERSION_PATH: &str = "/v1/internal/ingress/version";

/// Upper bound on `timeout_ms` for `GET /v1/internal/ingress/version` (30 s).
pub const MAX_VERSION_WAIT_TIMEOUT_MS: u64 = 30_000;

/// Default cap on concurrently parked `GET /v1/internal/ingress/version` waiters.
pub const DEFAULT_MAX_VERSION_WAITERS: usize = 64;

/// Default sustained per-tenant remote TLS signing rate (requests/sec).
pub const DEFAULT_INGRESS_SIGN_RATE_PER_SEC: u32 = 100;

/// Default per-tenant remote TLS signing burst capacity.
pub const DEFAULT_INGRESS_SIGN_BURST: u32 = 20;

/// Hard upper bound on concurrently tracked per-tenant buckets inside the remote sign rate limiter.
pub const MAX_SIGN_RATE_LIMITER_BUCKETS: usize = 16_384;

/// Hard upper bound on concurrently tracked services inside [`WakeDemandTracker`].
const MAX_WAKE_DEMAND_ENTRIES: usize = 16_384;

/// 64 ASCII space bytes (`0x20`) leading every TLS 1.3 `CertificateVerify` signing input
/// (RFC 8446 §4.4.3).
pub const TLS13_CERT_VERIFY_SPACES: [u8; 64] = [0x20; 64];

/// Exact 34-byte context string + NUL separator for TLS 1.3 server `CertificateVerify`
/// (RFC 8446 §4.4.3).
pub const TLS13_SERVER_CERT_VERIFY_CONTEXT: &[u8; 34] = b"TLS 1.3, server CertificateVerify\0";

/// Total RFC 8446 §4.4.3 fixed prefix length (`64 + 34 = 98` bytes).
pub const TLS13_SERVER_CERT_VERIFY_PREFIX_LEN: usize = 98;

/// Expected signing payload length for SHA-256 handshake transcript hashes (`98 + 32 = 130` bytes).
pub const TLS13_SERVER_CERT_VERIFY_SHA256_LEN: usize = 130;

/// Expected signing payload length for SHA-384 handshake transcript hashes (`98 + 48 = 146` bytes).
pub const TLS13_SERVER_CERT_VERIFY_SHA384_LEN: usize = 146;

/// Exact RFC 4648 padded Base64 length for a 130-byte SHA-256 signing payload (`ceil(130 / 3) * 4`).
const TLS13_SERVER_CERT_VERIFY_SHA256_B64_LEN: usize = 176;

/// Exact RFC 4648 padded Base64 length for a 146-byte SHA-384 signing payload (`ceil(146 / 3) * 4`).
const TLS13_SERVER_CERT_VERIFY_SHA384_B64_LEN: usize = 196;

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

    fn try_acquire(&self) -> Option<VersionWaiterGuard> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()?;
        Some(VersionWaiterGuard(Arc::clone(&self.used)))
    }
}

struct VersionWaiterGuard(Arc<AtomicUsize>);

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

fn default_wakeup_service(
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

fn apply_wake_demand(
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
            let final_ver = if outcome.delta_to_start > 0
                && let Some(ref handler) = state.ingress_wakeup_handler
            {
                match handler.scale_service(
                    request,
                    outcome.desired_replicas,
                    outcome.delta_to_start,
                    &state.ingress,
                ) {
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

/// Supported TLS 1.3 `CertificateVerify` signature schemes on `POST /v1/internal/ingress/sign`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum IngressSignScheme {
    EcdsaP256Sha256,
    EcdsaP384Sha384,
    Ed25519,
}

impl IngressSignScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EcdsaP256Sha256 => "ecdsa_p256_sha256",
            Self::EcdsaP384Sha384 => "ecdsa_p384_sha384",
            Self::Ed25519 => "ed25519",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "ecdsa_p256_sha256" => Ok(Self::EcdsaP256Sha256),
            "ecdsa_p384_sha384" => Ok(Self::EcdsaP384Sha384),
            "ed25519" => Ok(Self::Ed25519),
            other => Err(format!(
                "unsupported signature scheme `{other}`: expected `ecdsa_p256_sha256`, `ecdsa_p384_sha384` or `ed25519`"
            )),
        }
    }
}

/// Validated RFC 8446 §4.4.3 TLS 1.3 server `CertificateVerify` signing request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressSignRequest {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub cert_id: u64,
    pub scheme: IngressSignScheme,
    /// Full RFC 8446 §4.4.3 signing input: 98-byte server context prefix + 32/48-byte hash.
    pub payload: Vec<u8>,
}

/// Error returned by [`IngressRemoteSigner::sign`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IngressSignError {
    /// Signer backend is unconfigured or temporarily unavailable (`503`).
    Unavailable(String),
    /// Signer key cannot sign using the requested signature scheme (`400`).
    UnsupportedScheme(String),
    /// Signer backend failed to produce a signature (`502`).
    BackendFailed(String),
}

impl fmt::Display for IngressSignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => f.write_str(msg),
            Self::UnsupportedScheme(msg) => f.write_str(msg),
            Self::BackendFailed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for IngressSignError {}

/// Pluggable remote TLS 1.3 `CertificateVerify` signer backing `POST /v1/internal/ingress/sign`.
///
/// The API server enforces authentication, RFC 8446 §4.4.3 prefix validation, fail-closed
/// custom-domain ownership & tenant isolation, and per-tenant token-bucket rate limiting
/// BEFORE invoking [`Self::sign`].
pub trait IngressRemoteSigner: Send + Sync {
    fn sign(
        &self,
        request: &IngressSignRequest,
        material: &CertificateMaterial,
    ) -> Result<Vec<u8>, IngressSignError>;
}

/// In-process signer over `ring`. The stored key is PKCS#8: a `PRIVATE KEY` PEM block, base64
/// DER text (what the edge stores), or raw DER. ECDSA signatures are ASN.1 DER as TLS 1.3 sends
/// them. The key is parsed per call; nothing is cached.
pub struct RingIngressRemoteSigner {
    rng: SystemRandom,
}

impl Default for RingIngressRemoteSigner {
    fn default() -> Self {
        Self::new()
    }
}

impl RingIngressRemoteSigner {
    pub fn new() -> Self {
        Self {
            rng: SystemRandom::new(),
        }
    }
}

impl IngressRemoteSigner for RingIngressRemoteSigner {
    fn sign(
        &self,
        request: &IngressSignRequest,
        material: &CertificateMaterial,
    ) -> Result<Vec<u8>, IngressSignError> {
        let der = pkcs8_der(material.private_key.as_bytes())?;
        let mismatch = |e: ring::error::KeyRejected| {
            IngressSignError::UnsupportedScheme(format!(
                "certificate key is not a {} PKCS#8 key: {e}",
                request.scheme.as_str()
            ))
        };
        let ecdsa = |alg| {
            EcdsaKeyPair::from_pkcs8(alg, &der, &self.rng)
                .map_err(mismatch)?
                .sign(&self.rng, &request.payload)
                .map(|s| s.as_ref().to_vec())
                .map_err(|_| IngressSignError::BackendFailed("ECDSA signing failed".to_owned()))
        };
        match request.scheme {
            IngressSignScheme::EcdsaP256Sha256 => ecdsa(&ECDSA_P256_SHA256_ASN1_SIGNING),
            IngressSignScheme::EcdsaP384Sha384 => ecdsa(&ECDSA_P384_SHA384_ASN1_SIGNING),
            IngressSignScheme::Ed25519 => Ok(Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
                .map_err(mismatch)?
                .sign(&request.payload)
                .as_ref()
                .to_vec()),
        }
    }
}

fn pkcs8_der(key: &[u8]) -> Result<Vec<u8>, IngressSignError> {
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    let unsupported = |msg: &str| IngressSignError::UnsupportedScheme(msg.to_owned());
    let Ok(text) = std::str::from_utf8(key) else {
        return Ok(key.to_vec());
    };
    let text = text.trim();
    if !text.starts_with("-----BEGIN") {
        return Ok(base64_decode(text).unwrap_or_else(|_| key.to_vec()));
    }
    let body = text
        .strip_prefix(BEGIN)
        .and_then(|rest| rest.split_once(END))
        .map(|(b, _)| b)
        .ok_or_else(|| unsupported("certificate key must be a PKCS#8 `PRIVATE KEY` PEM block"))?;
    let b64: String = body.split_ascii_whitespace().collect();
    base64_decode(&b64).map_err(|e| unsupported(&format!("invalid PEM base64: {e}")))
}

/// Per-tenant token-bucket rate limit configuration for `POST /v1/internal/ingress/sign`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IngressSignRateLimit {
    /// Sustained signing rate in requests/sec per tenant (`0` rejects all signing calls).
    pub rate_per_sec: u32,
    /// Maximum burst tokens per tenant when `rate_per_sec > 0` (clamped `>= 1`).
    pub burst: u32,
}

impl IngressSignRateLimit {
    /// Construct a per-tenant signing rate limit.
    pub const fn new(rate_per_sec: u32, burst: u32) -> Self {
        Self {
            rate_per_sec,
            burst,
        }
    }

    /// Effectively unbounded signing rate limit (convenient for throughput benchmarks).
    pub const fn unlimited() -> Self {
        Self {
            rate_per_sec: u32::MAX,
            burst: u32::MAX,
        }
    }
}

impl Default for IngressSignRateLimit {
    fn default() -> Self {
        Self {
            rate_per_sec: DEFAULT_INGRESS_SIGN_RATE_PER_SEC,
            burst: DEFAULT_INGRESS_SIGN_BURST,
        }
    }
}

struct SignBucketEntry {
    bucket: TokenBucket,
    last_seen: Instant,
}

/// Bounded, thread-safe per-tenant token-bucket limiter for `POST /v1/internal/ingress/sign`.
///
/// Enforces a hard upper bound on tracked buckets (`max_buckets`), pruning fully refilled
/// idle buckets first and falling back to evicting the oldest-accessed entry when saturated.
pub(crate) struct SignRateLimiter {
    config: IngressSignRateLimit,
    max_buckets: usize,
    buckets: Mutex<HashMap<TenantId, SignBucketEntry>>,
}

impl SignRateLimiter {
    pub(crate) fn new(config: IngressSignRateLimit) -> Self {
        Self::new_with_max_buckets(config, MAX_SIGN_RATE_LIMITER_BUCKETS)
    }

    pub(crate) fn new_with_max_buckets(config: IngressSignRateLimit, max_buckets: usize) -> Self {
        Self {
            config,
            max_buckets: max_buckets.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn try_acquire(&self, tenant_id: TenantId, now: Instant) -> Result<(), (u64, u64)> {
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&tenant_id) {
            entry.last_seen = now;
            return entry.bucket.try_acquire(now);
        }

        if guard.len() >= self.max_buckets {
            // 1. First prune buckets that have fully refilled back to burst capacity.
            guard.retain(|_, entry| !entry.bucket.is_idle_full(now));

            // 2. If still at capacity, evict the oldest-accessed entry deterministically.
            while guard.len() >= self.max_buckets {
                let oldest = guard
                    .iter()
                    .min_by_key(|(tid, entry)| (entry.last_seen, **tid))
                    .map(|(&tid, _)| tid);
                match oldest {
                    Some(tid) => {
                        guard.remove(&tid);
                    }
                    None => break,
                }
            }
        }

        let entry = guard.entry(tenant_id).or_insert_with(|| SignBucketEntry {
            bucket: TokenBucket::new(self.config.rate_per_sec, self.config.burst, now),
            last_seen: now,
        });
        entry.last_seen = now;
        entry.bucket.try_acquire(now)
    }

    #[cfg(test)]
    pub(crate) fn bucket_count(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Strictly validate that `payload` is a compliant RFC 8446 §4.4.3 TLS 1.3 server
/// `CertificateVerify` signing input:
/// - Total length MUST be `130` (SHA-256 transcript hash) or `146` (SHA-384 transcript hash),
/// - Bytes `0..64` MUST all be `0x20`,
/// - Bytes `64..98` MUST equal `b"TLS 1.3, server CertificateVerify\0"`.
pub fn validate_tls13_server_cert_verify_payload(payload: &[u8]) -> Result<(), String> {
    if payload.len() != TLS13_SERVER_CERT_VERIFY_SHA256_LEN
        && payload.len() != TLS13_SERVER_CERT_VERIFY_SHA384_LEN
    {
        return Err(format!(
            "invalid RFC 8446 server CertificateVerify payload length: expected 130 (SHA-256) or 146 (SHA-384), got {}",
            payload.len()
        ));
    }
    if payload[..64] != TLS13_CERT_VERIFY_SPACES
        || &payload[64..TLS13_SERVER_CERT_VERIFY_PREFIX_LEN] != TLS13_SERVER_CERT_VERIFY_CONTEXT
    {
        return Err(
            "payload missing RFC 8446 §4.4.3 98-byte server CertificateVerify context prefix"
                .to_owned(),
        );
    }
    Ok(())
}

/// Construct a compliant RFC 8446 §4.4.3 TLS 1.3 server `CertificateVerify` signing payload
/// from a 32-byte (SHA-256) or 48-byte (SHA-384) handshake transcript hash.
pub fn build_tls13_server_cert_verify_payload(transcript_hash: &[u8]) -> Result<Vec<u8>, String> {
    if transcript_hash.len() != 32 && transcript_hash.len() != 48 {
        return Err(format!(
            "transcript hash must be 32 or 48 bytes, got {}",
            transcript_hash.len()
        ));
    }
    let mut out = Vec::with_capacity(TLS13_SERVER_CERT_VERIFY_PREFIX_LEN + transcript_hash.len());
    out.extend_from_slice(&TLS13_CERT_VERIFY_SPACES);
    out.extend_from_slice(TLS13_SERVER_CERT_VERIFY_CONTEXT);
    out.extend_from_slice(transcript_hash);
    Ok(out)
}

// ============================================================================
// 3. HTTP Route Dispatchers & Handlers
// ============================================================================

/// Returns `true` for internal signer-token-capable endpoints (`/certs/fetch`, `/sign`,
/// `/service-auth*`, `/version`, and `/v1/internal/locations/<job_id>`).
pub(crate) fn is_internal_signer_path(path: &str) -> bool {
    path.starts_with(LOCATIONS_PREFIX)
        || matches!(
            path,
            "/v1/internal/ingress/certs/fetch"
                | "/v1/internal/ingress/sign"
                | SERVICE_AUTH_SNAPSHOT_PATH
                | SERVICE_AUTH_VERIFY_PATH
                | INGRESS_VERSION_PATH
        )
}

/// Dispatch internal admin-only endpoints (`/v1/internal/aliases`, `/v1/internal/ingress/wakeup`).
pub(crate) fn dispatch_internal_admin(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_admin(
        auth,
        true,
        "tenant API keys cannot access internal ingress or alias endpoints",
    ) {
        return resp;
    }

    if req.path == "/v1/internal/aliases" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            )
            .with_header("Allow", "GET, HEAD");
        }
        return handle_internal_alias_lookup(req, state);
    }

    if req.path == "/v1/internal/triggers/cron" {
        return crate::cron::dispatch_internal_cron_triggers(req, state);
    }

    if req.path == "/v1/internal/ingress/wakeup" {
        if req.method != "POST" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST");
        }
        return handle_internal_ingress_wakeup(req, state, None);
    }

    if req.path.starts_with("/v1/internal/services/") {
        return dispatch_internal_router_tokens(req, auth, state);
    }

    if req.path == "/v1/internal/functions" {
        return crate::functions::handle_internal_list_functions(req, state);
    }

    if req.path == "/v1/internal/functions/scale" {
        return crate::functions::handle_internal_scale_function(req, state);
    }

    if req.path == "/v1/internal/workflows" {
        return crate::workflows::dispatch_internal_workflows(req, state);
    }

    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        "unknown internal route",
    )
}

/// Dispatch `POST /v1/internal/ingress/wakeup` for an authenticated scoped router token.
pub(crate) fn dispatch_scoped_ingress_wakeup(
    req: &HttpRequest,
    scope: &RouterTokenScope,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "POST" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }
    handle_internal_ingress_wakeup(req, state, Some(scope))
}

enum InternalSignerAuth {
    Unscoped,
    ScopedRouter(RouterTokenScope),
}

impl InternalSignerAuth {
    fn router_scope(&self) -> Option<&RouterTokenScope> {
        match self {
            Self::Unscoped => None,
            Self::ScopedRouter(scope) => Some(scope),
        }
    }
}

/// Dispatch internal signer endpoints (`/v1/internal/ingress/certs/fetch`, `/v1/internal/ingress/sign`,
/// `/v1/internal/ingress/service-auth`, `/v1/internal/ingress/service-auth/verify`,
/// `/v1/internal/ingress/version`, `/v1/internal/locations/<job_id>`).
///
/// Strictly requires EITHER a constant-time match against `ingress_signer_token` (when
/// configured), `AuthIdentity::Admin`, or (for `service-auth` snapshot, `sign`, `version`, and
/// the location of a job in its own pool only) a scoped service router credential. Never permits
/// tenant API keys (`403`) or unauthenticated callers (`401`).
pub(crate) fn dispatch_internal_signer(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let signer_auth = match authenticate_ingress_signer(req, state) {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };

    if let Some(job_id) = req.path.strip_prefix(LOCATIONS_PREFIX) {
        return crate::locations::handle_internal_location(
            req,
            job_id,
            state,
            signer_auth.router_scope(),
        );
    }

    if req.path == SERVICE_AUTH_SNAPSHOT_PATH {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            )
            .with_header("Allow", "GET, HEAD");
        }
        return handle_internal_service_auth_snapshot(req, state, signer_auth.router_scope());
    }

    if req.path == INGRESS_VERSION_PATH {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            )
            .with_header("Allow", "GET, HEAD");
        }
        return handle_internal_ingress_version(req, state);
    }

    if (req.path == "/v1/internal/ingress/certs/fetch" || req.path == SERVICE_AUTH_VERIFY_PATH)
        && signer_auth.router_scope().is_some()
    {
        let dir_epoch = state.ingress.directory_epoch_hex();
        return router_scope_forbidden(Some((state.ingress.directory_version(), &dir_epoch)));
    }

    if req.method != "POST" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }

    if req.path == "/v1/internal/ingress/certs/fetch" {
        return handle_internal_cert_fetch(req, state);
    }
    if req.path == "/v1/internal/ingress/sign" {
        return handle_internal_ingress_sign(req, state, signer_auth.router_scope());
    }
    if req.path == SERVICE_AUTH_VERIFY_PATH {
        return handle_internal_service_auth_verify(req, state);
    }

    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        "unknown internal signer route",
    )
}

fn authenticate_ingress_signer(
    req: &HttpRequest,
    state: &ApiState,
) -> Result<InternalSignerAuth, HttpResponse> {
    let unauthorized = || {
        HttpResponse::error(
            true,
            401,
            "Unauthorized",
            "unauthorized",
            "admin or ingress signer Authorization: Bearer <token> required",
        )
        .with_header("WWW-Authenticate", "Bearer")
    };

    let Some(token) = extract_bearer_token(req) else {
        return Err(unauthorized());
    };

    if let Some(ref signer_key) = state.ingress_signer_key
        && signer_key.verify(token)
    {
        return Ok(InternalSignerAuth::Unscoped);
    }

    if let Some(ref admin_key) = state.admin_key
        && admin_key.verify(token)
    {
        return Ok(InternalSignerAuth::Unscoped);
    }

    if let Some(scope) = state.router_tokens.authenticate(token) {
        return Ok(InternalSignerAuth::ScopedRouter(scope));
    }

    if state.tenants.authenticate_token(token).is_some() {
        return Err(HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "tenant API keys cannot access internal ingress signer endpoints",
        ));
    }

    Err(unauthorized())
}

// ----------------------------------------------------------------------------
// Endpoint 1: `GET /v1/internal/aliases?network_id=<u64>&alias=<name>`
// ----------------------------------------------------------------------------

fn handle_internal_alias_lookup(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let Some(raw_net) = req.query_param("network_id") else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "missing required `network_id` query parameter",
        );
    };
    if raw_net.is_empty() || !raw_net.bytes().all(|b| b.is_ascii_digit()) {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("invalid `network_id` query parameter `{raw_net}`"),
        );
    }
    let Ok(network_id) = raw_net.parse::<u64>() else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("invalid `network_id` query parameter `{raw_net}`"),
        );
    };

    let Some(raw_alias) = req.query_param("alias") else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "missing required `alias` query parameter",
        );
    };
    let decoded_alias = match percent_decode_query(raw_alias) {
        Ok(s) => s,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    let trimmed_alias = decoded_alias.trim();
    if trimmed_alias.is_empty() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`alias` query parameter must not be empty",
        );
    }

    let Some((tenant_id, job_id)) = state
        .aliases
        .lookup_by_network_owner(network_id, trimmed_alias)
    else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "alias_not_found",
            &format!("alias `{trimmed_alias}` not found on network_id {network_id}"),
        );
    };

    let normalized_alias =
        normalize_dns_label(trimmed_alias).unwrap_or_else(|_| trimmed_alias.to_owned());
    let mut obj = JsonObject::new();
    obj.insert("network_id".into(), JsonValue::from(network_id));
    obj.insert("alias".into(), JsonValue::from(normalized_alias));
    obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
    obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

// ----------------------------------------------------------------------------
// Endpoint 2: `POST /v1/internal/ingress/wakeup`
// ----------------------------------------------------------------------------

fn handle_internal_ingress_wakeup(
    req: &HttpRequest,
    state: &ApiState,
    scope: Option<&RouterTokenScope>,
) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(service_id_raw) = get_non_null(&obj, "service_id").and_then(JsonValue::as_str) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`service_id` must be a non-empty string",
            dir_ver,
            &dir_epoch,
        );
    };
    let service_id = service_id_raw.trim();
    if service_id.is_empty() {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`service_id` must not be empty",
            dir_ver,
            &dir_epoch,
        );
    }

    let timeout_ms = match get_non_null(&obj, "timeout_ms") {
        Some(v) => match v.as_u64() {
            Some(ms) => ms.min(MAX_WAKEUP_TIMEOUT_MS),
            None => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`timeout_ms` must be an unsigned integer",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => DEFAULT_WAKEUP_TIMEOUT_MS,
    };

    let hostname = match get_non_null(&obj, "hostname") {
        Some(v) => match v.as_str() {
            Some(h) if !h.trim().is_empty() => Some(h.trim().to_owned()),
            _ => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`hostname` must be a non-empty string when provided",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => None,
    };

    let wait = match obj.get("wait") {
        None => true,
        Some(JsonValue::Bool(b)) => *b,
        Some(_) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                "`wait` must be a boolean",
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let queued = match get_non_null(&obj, "queued") {
        Some(v) => match v.as_u64() {
            Some(q) => q,
            None => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`queued` must be an unsigned integer",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => 1,
    };

    let in_flight = match get_non_null(&obj, "in_flight") {
        Some(v) => match v.as_u64() {
            Some(n) => n,
            None => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`in_flight` must be an unsigned integer",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => 0,
    };

    if let Some(scope) = scope {
        if service_id != scope.service_id {
            return router_scope_forbidden(Some((dir_ver, &dir_epoch)));
        }
        match state.ingress.service_auth(service_id) {
            Some((owner_tid, _, _)) if owner_tid == scope.tenant_id => {}
            Some((_, _, cur_ver)) => return router_scope_forbidden(Some((cur_ver, &dir_epoch))),
            None => {
                return router_scope_forbidden(Some((
                    state.ingress.directory_version(),
                    &dir_epoch,
                )));
            }
        }
        if let Some(ref host) = hostname {
            match state.ingress.lookup(host) {
                IngressLookupOutcome::Resolved(ref rec) if scope.allows_lookup(rec) => {}
                _ => {
                    return router_scope_forbidden(Some((
                        state.ingress.directory_version(),
                        &dir_epoch,
                    )));
                }
            }
        }
    }

    let wakeup_req = IngressWakeupRequest {
        service_id: service_id.to_owned(),
        hostname,
        timeout: Duration::from_millis(timeout_ms),
        queued,
        in_flight,
        wait,
    };

    if !wakeup_req.wait {
        return match apply_wake_demand(&wakeup_req, state) {
            Ok((final_ver, _)) => {
                let mut out = JsonObject::new();
                out.insert("directory_version".into(), JsonValue::from(final_ver));
                out.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
                HttpResponse::json(202, "Accepted", &JsonValue::Object(out))
            }
            Err(err) => map_wakeup_error(err, &state.ingress),
        };
    }

    let outcome = match state.ingress_wakeup_handler {
        Some(ref handler) => handler.wakeup_service(&wakeup_req, &state.ingress),
        None => match apply_wake_demand(&wakeup_req, state) {
            Ok(_) => default_wakeup_service(&wakeup_req, &state.ingress, Some(&state.stop)),
            Err(err) => Err(err),
        },
    };

    match outcome {
        Ok(res) => {
            if !res.ready {
                return error_with_dir_version(
                    503,
                    "Service Unavailable",
                    "wakeup_not_ready",
                    &format!("service `{service_id}` is not ready"),
                    res.directory_version,
                    &dir_epoch,
                )
                .with_header("Retry-After", "1");
            }
            let mut out = JsonObject::new();
            out.insert("ready".into(), JsonValue::from(true));
            out.insert("endpoint".into(), JsonValue::from(res.endpoint.to_string()));
            out.insert("job_id".into(), JsonValue::from(res.job_id.to_string()));
            out.insert(
                "directory_version".into(),
                JsonValue::from(res.directory_version),
            );
            out.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
            HttpResponse::json(200, "OK", &JsonValue::Object(out))
        }
        Err(err) => map_wakeup_error(err, &state.ingress),
    }
}

fn map_wakeup_error(err: IngressWakeupError, ingress: &IngressDirectory) -> HttpResponse {
    let dir_epoch = ingress.directory_epoch_hex();
    match err {
        IngressWakeupError::ServiceNotFound {
            service_id,
            directory_version,
        } => error_with_dir_version(
            404,
            "Not Found",
            "service_not_found",
            &format!("service `{service_id}` not found in ingress directory"),
            directory_version,
            &dir_epoch,
        ),
        IngressWakeupError::Timeout {
            service_id,
            directory_version,
            retry_after_secs,
        } => {
            let resp = error_with_dir_version(
                504,
                "Gateway Timeout",
                "wakeup_timeout",
                &format!("timed out waiting for ready replica for service `{service_id}`"),
                directory_version,
                &dir_epoch,
            );
            resp.with_header("Retry-After", retry_after_secs.unwrap_or(1).to_string())
        }
        IngressWakeupError::Unavailable {
            message,
            directory_version,
            retry_after_secs,
        } => {
            let resp = error_with_dir_version(
                503,
                "Service Unavailable",
                "wakeup_unavailable",
                &message,
                directory_version,
                &dir_epoch,
            );
            resp.with_header("Retry-After", retry_after_secs.unwrap_or(1).to_string())
        }
        IngressWakeupError::InvalidRequest(msg) => error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            &msg,
            ingress.directory_version(),
            &dir_epoch,
        ),
    }
}

// ----------------------------------------------------------------------------
// Endpoint 2B: `GET /v1/internal/ingress/version?after=<u64>&timeout_ms=<u64>[&epoch=<16-hex>]`
// ----------------------------------------------------------------------------

fn parse_required_u64_query(req: &HttpRequest, name: &str) -> Result<u64, String> {
    let Some(raw) = req.query_param(name) else {
        return Err(format!("missing required `{name}` query parameter"));
    };
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid `{name}` query parameter `{raw}`"));
    }
    raw.parse::<u64>()
        .map_err(|_| format!("invalid `{name}` query parameter `{raw}`"))
}

fn directory_version_response(version: u64, epoch_hex: &str) -> HttpResponse {
    let mut out = JsonObject::new();
    out.insert("directory_version".into(), JsonValue::from(version));
    out.insert("directory_epoch".into(), JsonValue::from(epoch_hex));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

fn handle_internal_ingress_version(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch();
    let dir_epoch_hex = state.ingress.directory_epoch_hex();
    let after = match parse_required_u64_query(req, "after") {
        Ok(v) => v,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch_hex,
            );
        }
    };
    let timeout_ms = match parse_required_u64_query(req, "timeout_ms") {
        Ok(v) => v.min(MAX_VERSION_WAIT_TIMEOUT_MS),
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch_hex,
            );
        }
    };
    let req_epoch = match req
        .query_param("epoch")
        .map(parse_directory_epoch)
        .transpose()
    {
        Ok(e) => e,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch_hex,
            );
        }
    };

    let cur_ver = state.ingress.directory_version();
    if req_epoch.is_some_and(|e| e != dir_epoch) || cur_ver > after || timeout_ms == 0 {
        return directory_version_response(cur_ver, &dir_epoch_hex);
    }

    let Some(_slot) = state.version_waiters.try_acquire() else {
        return error_with_dir_version(
            503,
            "Service Unavailable",
            "too_many_waiters",
            "maximum concurrent ingress version waiters reached",
            state.ingress.directory_version(),
            &dir_epoch_hex,
        )
        .with_header("Retry-After", "1");
    };

    let (ver, stopped) = state.ingress.wait_for_version_gt(
        after,
        Duration::from_millis(timeout_ms),
        Some(&state.stop),
    );
    if stopped && ver <= after {
        return error_with_dir_version(
            503,
            "Service Unavailable",
            "server_shutting_down",
            "API server is shutting down",
            ver,
            &dir_epoch_hex,
        )
        .with_header("Retry-After", "1");
    }
    directory_version_response(ver, &dir_epoch_hex)
}

// ----------------------------------------------------------------------------
// Endpoint 3A: `POST /v1/internal/ingress/certs/fetch`
// ----------------------------------------------------------------------------

fn handle_internal_cert_fetch(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(hostname) = get_non_null(&obj, "hostname")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`hostname` must be a non-empty string",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`tenant_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(cert_id) = get_non_null(&obj, "cert_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`cert_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let (lookup, material) = match resolve_verified_cert_for_internal_signer(
        state, hostname, tenant_id, cert_id, None,
    ) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let mut out = JsonObject::new();
    out.insert("hostname".into(), JsonValue::from(lookup.hostname));
    out.insert("tenant_id".into(), JsonValue::from(material.tenant_id));
    out.insert("cert_id".into(), JsonValue::from(material.cert_id));
    out.insert(
        "directory_version".into(),
        JsonValue::from(lookup.directory_version),
    );
    out.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
    out.insert(
        "cert_chain_pem".into(),
        JsonValue::from(material.cert_chain_pem),
    );
    out.insert(
        "private_key_b64".into(),
        JsonValue::from(base64_encode(material.private_key.as_bytes())),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

// ----------------------------------------------------------------------------
// Endpoint 3B: `POST /v1/internal/ingress/sign`
// ----------------------------------------------------------------------------

fn handle_internal_ingress_sign(
    req: &HttpRequest,
    state: &ApiState,
    scope: Option<&RouterTokenScope>,
) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(hostname) = get_non_null(&obj, "hostname")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`hostname` must be a non-empty string",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`tenant_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(cert_id) = get_non_null(&obj, "cert_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`cert_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(scheme_raw) = get_non_null(&obj, "scheme").and_then(JsonValue::as_str) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_scheme",
            "`scheme` must be `ecdsa_p256_sha256`, `ecdsa_p384_sha384` or `ed25519`",
            dir_ver,
            &dir_epoch,
        );
    };
    let scheme = match IngressSignScheme::parse(scheme_raw) {
        Ok(s) => s,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_scheme",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(payload_b64) = get_non_null(&obj, "payload_b64").and_then(JsonValue::as_str) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_signing_payload",
            "`payload_b64` must be a standard base64 string",
            dir_ver,
            &dir_epoch,
        );
    };
    // Pre-check exact Base64 length before allocating a decoded buffer so oversized
    // payloads are rejected immediately with zero heap allocation.
    if payload_b64.len() != TLS13_SERVER_CERT_VERIFY_SHA256_B64_LEN
        && payload_b64.len() != TLS13_SERVER_CERT_VERIFY_SHA384_B64_LEN
    {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_signing_payload",
            &format!(
                "invalid `payload_b64` length: expected {} (SHA-256) or {} (SHA-384), got {}",
                TLS13_SERVER_CERT_VERIFY_SHA256_B64_LEN,
                TLS13_SERVER_CERT_VERIFY_SHA384_B64_LEN,
                payload_b64.len()
            ),
            dir_ver,
            &dir_epoch,
        );
    }
    let payload = match base64_decode(payload_b64) {
        Ok(bytes) => bytes,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_signing_payload",
                &format!("invalid `payload_b64`: {msg}"),
                dir_ver,
                &dir_epoch,
            );
        }
    };

    // Enforce RFC 8446 §4.4.3 server CertificateVerify 98-byte prefix validation BEFORE
    // touching the rate limiter or signer backend so this endpoint can never be abused as
    // a generic signing oracle.
    if let Err(msg) = validate_tls13_server_cert_verify_payload(&payload) {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_signing_payload",
            &msg,
            dir_ver,
            &dir_epoch,
        );
    }

    // Fail-closed domain ownership & strict tenant/certificate verification.
    let (lookup, material) =
        match resolve_verified_cert_for_internal_signer(state, hostname, tenant_id, cert_id, scope)
        {
            Ok(pair) => pair,
            Err(resp) => return resp,
        };

    // Verify a remote signer backend is configured BEFORE consuming a rate-limit token
    // so `503 signer_not_configured` never drains tenant budget or inserts limiter buckets.
    let Some(ref signer) = state.ingress_remote_signer else {
        return error_with_dir_version(
            503,
            "Service Unavailable",
            "signer_not_configured",
            "no remote TLS signing backend is configured on this API server",
            lookup.directory_version,
            &dir_epoch,
        );
    };

    // Enforce per-tenant token-bucket rate limit scoped to the verified route owner so
    // one tenant's TLS handshake flood can never starve another tenant.
    let bucket_tenant = lookup.tenant_id;
    if let Err((retry_after_secs, retry_after_ms)) = state
        .ingress_sign_limiter
        .try_acquire(bucket_tenant, Instant::now())
    {
        let mut err_obj = JsonObject::new();
        err_obj.insert("error".into(), JsonValue::from("rate_limited"));
        err_obj.insert(
            "message".into(),
            JsonValue::from(format!(
                "remote signing rate limit exceeded for tenant {bucket_tenant}"
            )),
        );
        err_obj.insert("tenant_id".into(), JsonValue::from(bucket_tenant));
        err_obj.insert("retry_after_ms".into(), JsonValue::from(retry_after_ms));
        err_obj.insert(
            "directory_version".into(),
            JsonValue::from(lookup.directory_version),
        );
        err_obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
        return HttpResponse::json(429, "Too Many Requests", &JsonValue::Object(err_obj))
            .with_header("Retry-After", retry_after_secs.to_string());
    }

    let sign_req = IngressSignRequest {
        hostname: lookup.hostname.clone(),
        tenant_id: material.tenant_id,
        cert_id: material.cert_id,
        scheme,
        payload,
    };

    match signer.sign(&sign_req, &material) {
        Ok(signature) if signature.is_empty() => error_with_dir_version(
            500,
            "Internal Server Error",
            "empty_signature",
            "remote signer backend returned an empty signature",
            lookup.directory_version,
            &dir_epoch,
        ),
        Ok(signature) => {
            let mut out = JsonObject::new();
            out.insert("hostname".into(), JsonValue::from(lookup.hostname));
            out.insert("tenant_id".into(), JsonValue::from(material.tenant_id));
            out.insert("cert_id".into(), JsonValue::from(material.cert_id));
            out.insert("scheme".into(), JsonValue::from(scheme.as_str()));
            out.insert(
                "signature_b64".into(),
                JsonValue::from(base64_encode(&signature)),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(out))
        }
        Err(IngressSignError::Unavailable(msg)) => error_with_dir_version(
            503,
            "Service Unavailable",
            "signer_unavailable",
            &msg,
            lookup.directory_version,
            &dir_epoch,
        ),
        Err(IngressSignError::UnsupportedScheme(msg)) => error_with_dir_version(
            400,
            "Bad Request",
            "unsupported_scheme",
            &msg,
            lookup.directory_version,
            &dir_epoch,
        ),
        Err(IngressSignError::BackendFailed(msg)) => error_with_dir_version(
            502,
            "Bad Gateway",
            "signer_failed",
            &msg,
            lookup.directory_version,
            &dir_epoch,
        ),
    }
}

/// Fail-closed SNI lookup + strict tenant ownership + `CertificateKeySource::fetch_for_sni_signer`
/// resolution shared by `/v1/internal/ingress/certs/fetch` and `/v1/internal/ingress/sign`.
fn resolve_verified_cert_for_internal_signer(
    state: &ApiState,
    raw_host: &str,
    req_tenant_id: TenantId,
    req_cert_id: u64,
    scope: Option<&RouterTokenScope>,
) -> Result<(IngressLookupRecord, CertificateMaterial), HttpResponse> {
    let dir_epoch = state.ingress.directory_epoch_hex();
    let lookup = match state.ingress.lookup(raw_host) {
        IngressLookupOutcome::Resolved(rec) => {
            if let Some(scope) = scope
                && !scope.allows_lookup(&rec)
            {
                return Err(router_scope_forbidden(Some((
                    rec.directory_version,
                    &dir_epoch,
                ))));
            }
            rec
        }
        IngressLookupOutcome::InvalidHostname { directory_version } => {
            return Err(error_with_dir_version(
                400,
                "Bad Request",
                "invalid_hostname",
                &format!("invalid hostname `{raw_host}`"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::ReservedDomain {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                403,
                "Forbidden",
                "reserved_domain",
                &format!("hostname `{hostname}` is reserved for control-plane use"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::BlockedUnverified {
            hostname,
            directory_version,
            reason,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                403,
                "Forbidden",
                "domain_not_verified",
                &format!("custom domain `{hostname}` is not verified ({reason})"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::BlockedRevoked {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                403,
                "Forbidden",
                "domain_revoked",
                &format!("custom domain `{hostname}` has been revoked"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::NotFound {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                404,
                "Not Found",
                "not_found",
                &format!("ingress route for `{hostname}` not found"),
                directory_version,
                &dir_epoch,
            ));
        }
    };

    // Strict tenant ownership check BEFORE reading private key material:
    // - For custom domains and tenant-owned certificates, `req_tenant_id` MUST equal `lookup.tenant_id`.
    // - For platform wildcard routes using the shared wildcard certificate, `req_tenant_id` may be
    //   either the route's owning tenant (`lookup.tenant_id`) or `PLATFORM_WILDCARD_TENANT_ID` (`0`).
    let tenant_allowed = req_tenant_id == lookup.tenant_id
        || (lookup.domain_kind == DomainKind::PlatformWildcard
            && lookup.cert_tenant_id == PLATFORM_WILDCARD_TENANT_ID
            && req_tenant_id == PLATFORM_WILDCARD_TENANT_ID);
    if !tenant_allowed {
        if scope.is_some() {
            return Err(router_scope_forbidden(Some((
                lookup.directory_version,
                &dir_epoch,
            ))));
        }
        return Err(error_with_dir_version(
            403,
            "Forbidden",
            "tenant_mismatch",
            "requested tenant_id does not own this ingress hostname",
            lookup.directory_version,
            &dir_epoch,
        ));
    }

    let material = match state
        .certs
        .fetch_for_sni_signer(true, &state.ingress, &lookup.hostname)
    {
        Ok(mat) => mat,
        Err(err) => {
            let current_ver = state.ingress.directory_version();
            return Err(map_cert_fetch_error(&err, current_ver, &dir_epoch));
        }
    };

    // Defense-in-depth post-fetch tenant check preventing any concurrent domain-transfer race.
    let mat_tenant_allowed = material.tenant_id == lookup.cert_tenant_id
        && (material.tenant_id == req_tenant_id
            || (lookup.domain_kind == DomainKind::PlatformWildcard
                && material.is_wildcard
                && material.tenant_id == PLATFORM_WILDCARD_TENANT_ID
                && req_tenant_id == lookup.tenant_id));
    if !mat_tenant_allowed {
        if scope.is_some() {
            return Err(router_scope_forbidden(Some((
                state.ingress.directory_version(),
                &dir_epoch,
            ))));
        }
        return Err(error_with_dir_version(
            403,
            "Forbidden",
            "tenant_mismatch",
            "certificate tenant does not match requested tenant_id",
            state.ingress.directory_version(),
            &dir_epoch,
        ));
    }

    if let Some(scope) = scope {
        let still_owned = matches!(
            state.ingress.lookup(&lookup.hostname),
            IngressLookupOutcome::Resolved(ref cur) if scope.allows_lookup(cur)
        );
        if !still_owned {
            return Err(router_scope_forbidden(Some((
                state.ingress.directory_version(),
                &dir_epoch,
            ))));
        }
    }

    if req_cert_id != 0 && material.cert_id != req_cert_id {
        if scope.is_some() {
            return Err(router_scope_forbidden(Some((
                state.ingress.directory_version(),
                &dir_epoch,
            ))));
        }
        return Err(error_with_dir_version(
            404,
            "Not Found",
            "cert_not_found",
            &format!(
                "certificate ({}, {}) not active for hostname `{}`",
                req_tenant_id, req_cert_id, lookup.hostname
            ),
            state.ingress.directory_version(),
            &dir_epoch,
        ));
    }

    Ok((lookup, material))
}

fn map_cert_fetch_error(
    err: &DirectoryError,
    directory_version: u64,
    directory_epoch: &str,
) -> HttpResponse {
    match err {
        DirectoryError::CertificateNotFound { .. } => error_with_dir_version(
            404,
            "Not Found",
            "cert_not_found",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainNotFound(_) => error_with_dir_version(
            404,
            "Not Found",
            "not_found",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainRevoked(_) => error_with_dir_version(
            403,
            "Forbidden",
            "domain_revoked",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainNotVerified(_) => error_with_dir_version(
            403,
            "Forbidden",
            "domain_not_verified",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::ReservedControlPlaneDomain(_) => error_with_dir_version(
            403,
            "Forbidden",
            "reserved_domain",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::InvalidHostname(_)
        | DirectoryError::InvalidAlias(_)
        | DirectoryError::InvalidPlatformLabel(_)
        | DirectoryError::InvalidInput(_) => error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::Forbidden(_)
        | DirectoryError::UnauthorizedSigner
        | DirectoryError::InvalidVerificationToken => error_with_dir_version(
            403,
            "Forbidden",
            "forbidden",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainAlreadyClaimed(_) => error_with_dir_version(
            409,
            "Conflict",
            "domain_claimed",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::RouteOwnedBySandbox(_) => error_with_dir_version(
            409,
            "Conflict",
            "route_owned_by_sandbox",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::RngFailed(_) => error_with_dir_version(
            500,
            "Internal Server Error",
            "internal_error",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
    }
}

fn error_with_dir_version(
    status: u16,
    reason: &'static str,
    code: &str,
    message: &str,
    directory_version: u64,
    directory_epoch: &str,
) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from(code));
    obj.insert("message".into(), JsonValue::from(message));
    obj.insert(
        "directory_version".into(),
        JsonValue::from(directory_version),
    );
    obj.insert("directory_epoch".into(), JsonValue::from(directory_epoch));
    HttpResponse::json(status, reason, &JsonValue::Object(obj))
}

// ============================================================================
// 4. Strict Pure-Std RFC 3986 Percent-Decoder & RFC 4648 Base64 Codec
// ============================================================================

/// Strictly decode RFC 3986 `%XX` percent-encoding into valid UTF-8.
pub(crate) fn percent_decode_query(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let Some(&hi) = bytes.get(i + 1) else {
                return Err("truncated percent-encoding in query parameter".to_owned());
            };
            let Some(&lo) = bytes.get(i + 2) else {
                return Err("truncated percent-encoding in query parameter".to_owned());
            };
            let h = decode_hex_nibble(hi)
                .ok_or_else(|| "invalid hex digit in percent-encoded query parameter".to_owned())?;
            let l = decode_hex_nibble(lo)
                .ok_or_else(|| "invalid hex digit in percent-encoded query parameter".to_owned())?;
            out.push((h << 4) | l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| "percent-decoded query parameter is not valid UTF-8".to_owned())
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `input` into standard RFC 4648 padded Base64.
pub(crate) fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_ENC[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Strictly decode standard RFC 4648 padded Base64 (rejecting non-canonical trailing bits).
pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("base64 length is not a multiple of 4".to_owned());
    }

    let decode_val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let num_chunks = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == num_chunks;
        let v0 = decode_val(chunk[0]).ok_or_else(|| "invalid base64 character".to_owned())?;
        let v1 = decode_val(chunk[1]).ok_or_else(|| "invalid base64 character".to_owned())?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (v1 & 0x0f) != 0 {
                    return Err("non-canonical base64 padding bits".to_owned());
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
            }
            (c2, b'=') if is_last => {
                let v2 = decode_val(c2).ok_or_else(|| "invalid base64 character".to_owned())?;
                if (v2 & 0x03) != 0 {
                    return Err("non-canonical base64 padding bits".to_owned());
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            }
            (c2, c3) => {
                let v2 = decode_val(c2).ok_or_else(|| "invalid base64 character".to_owned())?;
                let v3 = decode_val(c3).ok_or_else(|| "invalid base64 character".to_owned())?;
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_rfc4648_vectors_and_strict_rejections() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        for &(raw, encoded) in vectors {
            assert_eq!(base64_encode(raw), encoded);
            assert_eq!(base64_decode(encoded).unwrap(), raw);
        }

        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        assert_eq!(
            base64_decode(&base64_encode(&all_bytes)).unwrap(),
            all_bytes
        );

        // Strict rejections: unpadded, invalid chars, non-canonical trailing bits, mid-stream padding.
        assert!(base64_decode("Zm8").is_err());
        assert!(base64_decode("Zm9$").is_err());
        assert!(base64_decode("Zh==").is_err());
        assert!(base64_decode("Zg==Zg==").is_err());
    }

    #[test]
    fn percent_decode_query_handles_valid_and_rejects_malformed() {
        assert_eq!(percent_decode_query("db-primary").unwrap(), "db-primary");
        assert_eq!(
            percent_decode_query("my%2Dservice%20v2%2fblue").unwrap(),
            "my-service v2/blue"
        );
        assert!(percent_decode_query("bad%2").is_err());
        assert!(percent_decode_query("bad%GG").is_err());
        assert!(percent_decode_query("bad%FF").is_err());
    }

    #[test]
    fn rfc8446_server_cert_verify_validation_strictly_rejects_oracles() {
        let sha256 = build_tls13_server_cert_verify_payload(&[0xaa; 32]).unwrap();
        assert_eq!(sha256.len(), 130);
        assert!(validate_tls13_server_cert_verify_payload(&sha256).is_ok());

        let sha384 = build_tls13_server_cert_verify_payload(&[0xbb; 48]).unwrap();
        assert_eq!(sha384.len(), 146);
        assert!(validate_tls13_server_cert_verify_payload(&sha384).is_ok());

        // Reject arbitrary lengths and non-TLS oracle payloads.
        assert!(build_tls13_server_cert_verify_payload(&[0x11; 16]).is_err());
        assert!(validate_tls13_server_cert_verify_payload(b"sign my arbitrary message").is_err());
        assert!(validate_tls13_server_cert_verify_payload(&sha256[..129]).is_err());

        // Reject mutated leading space.
        let mut bad_space = sha256.clone();
        bad_space[63] = b'_';
        assert!(validate_tls13_server_cert_verify_payload(&bad_space).is_err());

        // Reject client CertificateVerify context string.
        let mut client_ctx = Vec::with_capacity(130);
        client_ctx.extend_from_slice(&[0x20; 64]);
        client_ctx.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
        client_ctx.extend_from_slice(&[0xcc; 32]);
        assert!(validate_tls13_server_cert_verify_payload(&client_ctx).is_err());

        // Reject missing trailing NUL byte.
        let mut bad_nul = sha256;
        bad_nul[97] = b' ';
        assert!(validate_tls13_server_cert_verify_payload(&bad_nul).is_err());
    }

    #[test]
    fn sign_rate_limiter_isolates_tenants_and_refills() {
        let limiter = SignRateLimiter::new(IngressSignRateLimit::new(10, 2));
        let t0 = Instant::now();
        assert!(limiter.try_acquire(10, t0).is_ok());
        assert!(limiter.try_acquire(10, t0).is_ok());
        assert!(limiter.try_acquire(10, t0).is_err());

        // Independent tenant 20 is unaffected by tenant 10's exhaustion.
        assert!(limiter.try_acquire(20, t0).is_ok());

        // After 100ms at 10 req/s, tenant 10 refills 1 token.
        assert!(
            limiter
                .try_acquire(10, t0 + Duration::from_millis(100))
                .is_ok()
        );
        assert!(
            limiter
                .try_acquire(10, t0 + Duration::from_millis(100))
                .is_err()
        );
    }

    #[test]
    fn sign_rate_limiter_bounds_bucket_map_via_idle_prune_and_lru_eviction() {
        let limiter = SignRateLimiter::new_with_max_buckets(IngressSignRateLimit::new(10, 2), 4);
        let t0 = Instant::now();

        // Insert 4 distinct tenants at staggered timestamps, exhausting their burst tokens.
        for i in 1..=4u64 {
            let ts = t0 + Duration::from_millis(i);
            assert!(limiter.try_acquire(i, ts).is_ok());
            assert!(limiter.try_acquire(i, ts).is_ok());
            assert!(limiter.try_acquire(i, ts).is_err());
            assert!(limiter.bucket_count() <= 4);
        }
        assert_eq!(limiter.bucket_count(), 4);

        // Touch tenant 1 at t0 + 10ms so tenant 2 becomes the oldest-accessed active bucket.
        assert!(
            limiter
                .try_acquire(1, t0 + Duration::from_millis(10))
                .is_err()
        );

        // Churn 16 additional tenants without idle refill: map stays strictly <= 4 entries.
        for tid in 5..=20u64 {
            let ts = t0 + Duration::from_millis(10 + tid);
            assert!(limiter.try_acquire(tid, ts).is_ok());
            assert!(
                limiter.bucket_count() <= 4,
                "bucket_count {} exceeded cap 4 at tid={tid}",
                limiter.bucket_count()
            );
        }

        // Advance time well past full refill (2 tokens @ 10/s = 200ms) -> idle buckets prune cleanly.
        let t_idle = t0 + Duration::from_secs(2);
        assert!(limiter.try_acquire(999, t_idle).is_ok());
        assert_eq!(
            limiter.bucket_count(),
            1,
            "all idle full buckets should have been pruned before inserting tenant 999"
        );
    }

    #[test]
    fn wake_demand_tracker_counts_starting_as_capacity_and_expires() {
        let tracker = WakeDemandTracker::new();
        let t0 = Instant::now();

        // ceil((3 + 2) / 2) = 3, capped at max_replicas=4.
        let r1 = tracker.record("svc", 3, 2, 0, 2, 4, Duration::from_secs(5), t0);
        assert_eq!(r1.desired_replicas, 3);
        assert_eq!(r1.delta_to_start, 3);
        let d1 = tracker.get("svc", t0).unwrap();
        assert_eq!(d1.starting_expires_at, Some(t0 + Duration::from_secs(5)));

        // One replica becomes ready; 2 are still starting -> capacity is 1 + 2 = 3.
        let t1 = t0 + Duration::from_millis(100);
        let r2 = tracker.record("svc", 5, 0, 1, 2, 4, Duration::from_secs(5), t1);
        assert_eq!(r2.desired_replicas, 3);
        assert_eq!(r2.delta_to_start, 0);
        let d2 = tracker.get("svc", t1).unwrap();
        assert_eq!(d2.starting_replicas, 2);
        // Zero-delta post must NOT extend starting_expires_at, though it refreshes desired expiry.
        assert_eq!(d2.starting_expires_at, Some(t0 + Duration::from_secs(5)));
        assert_eq!(d2.expires_at, t1 + Duration::from_secs(5));

        // After timeout elapses, demand expires and a fresh post starts from ready capacity.
        let t_exp = t0 + Duration::from_secs(6);
        assert!(tracker.get("svc", t_exp).is_none());
        let r3 = tracker.record("svc", 4, 0, 1, 2, 4, Duration::from_secs(5), t_exp);
        assert_eq!(r3.desired_replicas, 2);
        assert_eq!(r3.delta_to_start, 1);
    }

    #[test]
    fn wake_demand_tracker_repeated_equal_posts_do_not_extend_starting_expiry() {
        let tracker = WakeDemandTracker::new();
        let t0 = Instant::now();
        let timeout = Duration::from_secs(5);

        // Initial post asks to start 2 replicas (ceil(3 / 2) = 2), expiring at t0 + 5s.
        let r1 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t0);
        assert_eq!(r1.desired_replicas, 2);
        assert_eq!(r1.delta_to_start, 2);

        // Repeated equal posts at t0+2s and t0+4s keep desired alive but must not extend
        // starting_expires_at beyond t0+5s.
        let t2 = t0 + Duration::from_secs(2);
        let r2 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t2);
        assert_eq!(r2.delta_to_start, 0);
        let d2 = tracker.get("svc", t2).unwrap();
        assert_eq!(d2.desired_replicas, 2);
        assert_eq!(d2.starting_replicas, 2);
        assert_eq!(d2.starting_expires_at, Some(t0 + timeout));
        assert_eq!(d2.expires_at, t2 + timeout);

        let t4 = t0 + Duration::from_secs(4);
        let r3 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t4);
        assert_eq!(r3.delta_to_start, 0);
        let d3 = tracker.get("svc", t4).unwrap();
        assert_eq!(d3.starting_expires_at, Some(t0 + timeout));
        assert_eq!(d3.expires_at, t4 + timeout);

        // At t0+5s: desired is still alive (expires at t0+9s), but starting expired ->
        // status sees starting_replicas == 0, and an equal post yields delta_to_start == 2 again.
        let t5 = t0 + Duration::from_secs(5);
        let d_at_exp = tracker.get("svc", t5).unwrap();
        assert_eq!(d_at_exp.desired_replicas, 2);
        assert_eq!(d_at_exp.starting_replicas, 0);
        assert_eq!(d_at_exp.starting_expires_at, None);

        let r4 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t5);
        assert_eq!(r4.desired_replicas, 2);
        assert_eq!(r4.delta_to_start, 2);
        let d4 = tracker.get("svc", t5).unwrap();
        assert_eq!(d4.starting_replicas, 2);
        assert_eq!(d4.starting_expires_at, Some(t5 + timeout));
    }

    #[test]
    fn wake_demand_tracker_larger_demand_raises_by_diff_and_ready_reduces_delta() {
        let tracker = WakeDemandTracker::new();
        let t0 = Instant::now();
        let timeout = Duration::from_secs(5);

        // Initial: ready=0, queued=3, target=2 -> needed=2, delta=2.
        let r1 = tracker.record("svc", 3, 0, 0, 2, 6, timeout, t0);
        assert_eq!(r1.desired_replicas, 2);
        assert_eq!(r1.delta_to_start, 2);

        // Larger demand: ready=0, queued=7 -> needed=4, already starting=2 -> delta=2.
        let t1 = t0 + Duration::from_secs(1);
        let r2 = tracker.record("svc", 7, 0, 0, 2, 6, timeout, t1);
        assert_eq!(r2.desired_replicas, 4);
        assert_eq!(r2.delta_to_start, 2);
        // Raising starting refreshes starting_expires_at to the raising post's timeout.
        assert_eq!(
            tracker.get("svc", t1).unwrap().starting_expires_at,
            Some(t1 + timeout)
        );

        // 2 replicas become ready (2 still starting); demand rises to queued=10 (needed=5) ->
        // effective capacity = 2 ready + 2 starting = 4 -> delta = 1.
        let t2 = t0 + Duration::from_secs(2);
        let r3 = tracker.record("svc", 10, 0, 2, 2, 6, timeout, t2);
        assert_eq!(r3.desired_replicas, 5);
        assert_eq!(r3.delta_to_start, 1);

        // Fresh service with ready=3, queued=10 (needed=5) -> ready reduces delta to 2.
        let r4 = tracker.record("svc-warm", 10, 0, 3, 2, 6, timeout, t2);
        assert_eq!(r4.desired_replicas, 5);
        assert_eq!(r4.delta_to_start, 2);
    }

    #[test]
    fn wake_demand_tracker_desired_stays_alive_under_periodic_reports_and_expires_without_them() {
        let tracker = WakeDemandTracker::new();
        let t0 = Instant::now();
        let timeout = Duration::from_secs(5);

        // Pool already has 2 ready replicas; periodic in-flight load reports keep desired=2 alive.
        for step in 0..4u64 {
            let ts = t0 + Duration::from_secs(step * 3);
            let r = tracker.record("svc", 0, 4, 2, 2, 4, timeout, ts);
            assert_eq!(r.desired_replicas, 2);
            assert_eq!(r.delta_to_start, 0);
            let d = tracker.get("svc", ts).unwrap();
            assert_eq!(d.desired_replicas, 2);
            assert_eq!(d.starting_replicas, 0);
            assert_eq!(d.starting_expires_at, None);
            assert_eq!(d.expires_at, ts + timeout);
        }

        // Last report was at t0 + 9s (expires at t0 + 14s). Alive at +13s, expired at +14s.
        assert_eq!(
            tracker
                .get("svc", t0 + Duration::from_secs(13))
                .unwrap()
                .desired_replicas,
            2
        );
        assert!(tracker.get("svc", t0 + Duration::from_secs(14)).is_none());
    }

    #[test]
    fn wake_demand_tracker_rollback_handles_single_and_concurrent_failures() {
        let tracker = WakeDemandTracker::new();
        let t0 = Instant::now();
        let timeout = Duration::from_secs(5);

        // 1. Single call creates entry and fails -> entry removed, retry sees full delta.
        let r1 = tracker.record("svc", 3, 0, 0, 2, 6, timeout, t0);
        assert_eq!(r1.delta_to_start, 2);
        tracker.rollback(r1.undo.unwrap());
        assert!(tracker.get("svc", t0).is_none());

        // 2. Concurrent A (delta=2) and B (delta=1); B succeeds, A fails ->
        //    B's 1 starting replica remains; next post for needed=3 asks for delta=2.
        let a = tracker.record("svc", 3, 0, 0, 2, 6, timeout, t0);
        assert_eq!(a.delta_to_start, 2);
        let b = tracker.record("svc", 5, 0, 0, 2, 6, timeout, t0);
        assert_eq!(b.delta_to_start, 1);

        tracker.rollback(a.undo.unwrap());
        let after_a = tracker.get("svc", t0).unwrap();
        assert_eq!(after_a.starting_replicas, 1);
        assert!(after_a.starting_expires_at.is_some());

        // If B also fails after A rolled back, starting drops to 0 (never resurrects A).
        tracker.rollback(b.undo.unwrap());
        let after_both = tracker.get("svc", t0).unwrap();
        assert_eq!(after_both.starting_replicas, 0);
        assert_eq!(after_both.starting_expires_at, None);

        let retry = tracker.record("svc", 5, 0, 0, 2, 6, timeout, t0);
        assert_eq!(retry.desired_replicas, 3);
        assert_eq!(retry.delta_to_start, 3);
    }
}
