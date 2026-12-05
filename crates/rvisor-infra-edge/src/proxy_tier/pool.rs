use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{JobId, ProjectId};

use crate::crypto::sha256;

// ===========================================================================
// 2. Named Balancing Policies & Replica Pool (Zero Tenant Code in Proxy!)
// ===========================================================================

/// Source of the hash key for [`BalancingPolicy::BoundedConsistentHash`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HashKeySource {
    /// Hash the external client IP address.
    ClientAddr,
    /// Hash the value of an HTTP request header (case-insensitive name).
    Header(String),
    /// Hash the value of a named cookie inside the HTTP `Cookie` header.
    Cookie(String),
}

/// Named set of first-party balancing policies. Zero tenant code runs in the proxy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BalancingPolicy {
    /// Strict round robin across eligible healthy active replicas.
    RoundRobin,
    /// Select the eligible replica with the fewest active in-flight connections/requests.
    LeastInFlight,
    /// Mirrokni/Google Bounded-Load Consistent Hashing: pins keys to their hash-ring primary
    /// until that replica reaches `ceil(load_bound_pct/100 * average_load)`, then spills
    /// clockwise to the next healthy replica with headroom.
    BoundedConsistentHash {
        key_source: HashKeySource,
        /// Percentage of mean load allowed per replica (clamped `>= 100`, e.g., `125` = `1.25x`).
        load_bound_pct: u32,
    },
    /// Select the eligible replica reporting the lowest guest-published load score
    /// (written by the workload via `/run/rvisor`), breaking ties by least in-flight and
    /// falling back cleanly to `LeastInFlight` if scores are stale or absent.
    LeastLoadedReported { max_staleness_ms: u64 },
}

/// Per-connection or per-request context supplied to [`ServicePool::acquire_replica`].
#[derive(Clone, Debug)]
pub struct RequestContext {
    pub client_addr: SocketAddr,
    pub headers: Vec<(String, String)>,
    pub now_ms: u64,
}

impl RequestContext {
    pub fn from_client_addr(client_addr: SocketAddr) -> Self {
        Self {
            client_addr,
            headers: Vec::new(),
            now_ms: current_unix_ms(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_now_ms(mut self, now_ms: u64) -> Self {
        self.now_ms = now_ms;
        self
    }

    /// Extract the hash key bytes for `source`, falling back deterministically to client IP.
    pub fn extract_hash_key(&self, source: &HashKeySource) -> Vec<u8> {
        match source {
            HashKeySource::ClientAddr => ip_key_bytes(self.client_addr.ip()),
            HashKeySource::Header(target_name) => {
                for (k, v) in &self.headers {
                    if k.eq_ignore_ascii_case(target_name) && !v.trim().is_empty() {
                        return v.trim().as_bytes().to_vec();
                    }
                }
                ip_key_bytes(self.client_addr.ip())
            }
            HashKeySource::Cookie(cookie_name) => {
                for (k, v) in &self.headers {
                    if k.eq_ignore_ascii_case("cookie") {
                        for pair in v.split(';') {
                            if let Some((ck, cv)) = pair.split_once('=')
                                && ck.trim() == cookie_name
                                && !cv.trim().is_empty()
                            {
                                return cv.trim().as_bytes().to_vec();
                            }
                        }
                    }
                }
                ip_key_bytes(self.client_addr.ip())
            }
        }
    }
}

pub(super) fn ip_key_bytes(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    }
}

/// Lifecycle state of a replica inside a [`ServicePool`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReplicaState {
    Active,
    Draining { deadline: Instant },
    Removed,
}

/// Health status of a replica.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReplicaHealth {
    Healthy,
    Unhealthy,
}

const STATE_ACTIVE: u8 = 0;
const STATE_DRAINING: u8 = 1;
const STATE_REMOVED: u8 = 2;

/// Runtime descriptor for one replica inside a [`ServicePool`].
pub struct ReplicaRuntime {
    pub replica_id: JobId,
    pub addr: SocketAddr,
    state: Mutex<ReplicaState>,
    state_tag: AtomicU8,
    healthy: AtomicBool,
    in_flight: AtomicU64,
    reset_gen: AtomicU64,
    reported_load_score: AtomicU64,
    reported_load_updated_ms: AtomicU64,
    reported_load_mono_ns: AtomicU64,
    has_reported_load: AtomicBool,
    has_mono_load: AtomicBool,
}

impl ReplicaRuntime {
    fn new(replica_id: JobId, addr: SocketAddr) -> Self {
        Self {
            replica_id,
            addr,
            state: Mutex::new(ReplicaState::Active),
            state_tag: AtomicU8::new(STATE_ACTIVE),
            healthy: AtomicBool::new(true),
            in_flight: AtomicU64::new(0),
            reset_gen: AtomicU64::new(0),
            reported_load_score: AtomicU64::new(0),
            reported_load_updated_ms: AtomicU64::new(0),
            reported_load_mono_ns: AtomicU64::new(0),
            has_reported_load: AtomicBool::new(false),
            has_mono_load: AtomicBool::new(false),
        }
    }

    fn set_state_locked(st: &mut ReplicaState, tag: &AtomicU8, next: ReplicaState) {
        *st = next;
        let encoded = match next {
            ReplicaState::Active => STATE_ACTIVE,
            ReplicaState::Draining { .. } => STATE_DRAINING,
            ReplicaState::Removed => STATE_REMOVED,
        };
        tag.store(encoded, Ordering::Release);
    }

    pub fn state(&self) -> ReplicaState {
        *self.state.lock().unwrap()
    }

    pub fn is_eligible(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
            && self.state_tag.load(Ordering::Acquire) == STATE_ACTIVE
    }

    pub fn is_draining(&self) -> bool {
        self.state_tag.load(Ordering::Acquire) == STATE_DRAINING
    }

    pub fn in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn reset_gen(&self) -> u64 {
        self.reset_gen.load(Ordering::Acquire)
    }

    pub fn reported_load(&self) -> Option<(u32, u64)> {
        if self.has_reported_load.load(Ordering::Acquire) {
            let raw = self.reported_load_score.load(Ordering::Acquire);
            Some((
                raw.min(u64::from(u32::MAX)) as u32,
                self.reported_load_updated_ms.load(Ordering::Acquire),
            ))
        } else {
            None
        }
    }

    pub fn reported_load_u64(&self) -> Option<(u64, u64)> {
        if self.has_reported_load.load(Ordering::Acquire) {
            Some((
                self.reported_load_score.load(Ordering::Acquire),
                self.reported_load_updated_ms.load(Ordering::Acquire),
            ))
        } else {
            None
        }
    }
}

/// RAII lease representing one active connection/request assigned to a replica.
/// Automatically decrements the replica's atomic `in_flight` counter on Drop.
pub struct InFlightLease {
    replica: Arc<ReplicaRuntime>,
}

impl InFlightLease {
    pub fn replica_id(&self) -> JobId {
        self.replica.replica_id
    }

    pub fn addr(&self) -> SocketAddr {
        self.replica.addr
    }

    pub fn current_in_flight(&self) -> u64 {
        self.replica.in_flight()
    }

    pub fn reset_gen(&self) -> u64 {
        self.replica.reset_gen()
    }
}

impl Drop for InFlightLease {
    fn drop(&mut self) {
        self.replica.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CachedHashRing {
    generation: u64,
    eligible: Vec<Arc<ReplicaRuntime>>,
    ring: Vec<(u64, usize)>,
}

/// Thread-safe replica pool for one service implementing all four named balancing policies
/// and atomic draining/health filtering.
pub struct ServicePool {
    service_id: String,
    tenant_id: ProjectId,
    created_at: Instant,
    policy: RwLock<BalancingPolicy>,
    scale_from_zero: AtomicBool,
    hold_timeout_ms: AtomicU64,
    max_held: AtomicUsize,
    replicas: RwLock<Vec<Arc<ReplicaRuntime>>>,
    topology_gen: AtomicU64,
    hash_ring: RwLock<CachedHashRing>,
    rr_cursor: AtomicUsize,
}

impl ServicePool {
    pub fn new(
        service_id: String,
        tenant_id: ProjectId,
        policy: BalancingPolicy,
        scale_from_zero: bool,
    ) -> Self {
        Self {
            service_id,
            tenant_id,
            created_at: Instant::now(),
            policy: RwLock::new(policy),
            scale_from_zero: AtomicBool::new(scale_from_zero),
            hold_timeout_ms: AtomicU64::new(0),
            max_held: AtomicUsize::new(0),
            replicas: RwLock::new(Vec::new()),
            topology_gen: AtomicU64::new(1),
            hash_ring: RwLock::new(CachedHashRing {
                generation: 0,
                eligible: Vec::new(),
                ring: Vec::new(),
            }),
            rr_cursor: AtomicUsize::new(0),
        }
    }

    pub fn service_id(&self) -> &str {
        &self.service_id
    }

    pub const fn tenant_id(&self) -> ProjectId {
        self.tenant_id
    }

    pub fn policy(&self) -> BalancingPolicy {
        self.policy.read().unwrap().clone()
    }

    pub fn set_policy(&self, policy: BalancingPolicy) {
        *self.policy.write().unwrap() = policy;
    }

    pub fn scale_from_zero(&self) -> bool {
        self.scale_from_zero.load(Ordering::Acquire)
    }

    pub fn set_scale_from_zero(&self, enabled: bool) {
        self.scale_from_zero.store(enabled, Ordering::Release);
    }

    pub fn hold_timeout(&self) -> Option<Duration> {
        match self.hold_timeout_ms.load(Ordering::Acquire) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }

    pub fn max_held(&self) -> Option<usize> {
        match self.max_held.load(Ordering::Acquire) {
            0 => None,
            n => Some(n),
        }
    }

    /// Set or clear per-service scale-from-zero hold overrides (`hold_timeout` and `max_held`).
    ///
    /// `None` clears the corresponding override back to the edge-wide default. Because `0` is the
    /// internal sentinel for unset, passing `Some(Duration::ZERO)` or `Some(0)` also clears the
    /// override (and triggers a `debug_assert!` in debug builds).
    pub fn set_hold_settings(&self, hold_timeout: Option<Duration>, max_held: Option<usize>) {
        debug_assert!(
            hold_timeout.is_none_or(|d| !d.is_zero()),
            "hold_timeout must be non-zero; pass None to clear"
        );
        debug_assert!(
            max_held.is_none_or(|n| n > 0),
            "max_held must be non-zero; pass None to clear"
        );
        // 0 encodes unset; non-zero sub-millisecond durations clamp to 1 ms.
        let timeout_ms = match hold_timeout {
            Some(d) if !d.is_zero() => u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1),
            _ => 0,
        };
        let max_held = max_held.unwrap_or(0);
        // Called per request by the router: leave the cache line clean when nothing changed.
        if self.hold_timeout_ms.load(Ordering::Relaxed) != timeout_ms {
            self.hold_timeout_ms.store(timeout_ms, Ordering::Release);
        }
        if self.max_held.load(Ordering::Relaxed) != max_held {
            self.max_held.store(max_held, Ordering::Release);
        }
    }

    /// Add or update an active healthy replica in the pool.
    /// Preserves the existing [`ReplicaRuntime`] (and its atomic `in_flight` counter)
    /// when `replica_id` already exists at the same `addr`.
    pub fn add_replica(&self, replica_id: JobId, addr: SocketAddr) {
        self.upsert_replica_state(replica_id, addr, true, None);
    }

    /// Atomically add or reconcile a replica with explicit health and optional draining state.
    ///
    /// Preserves the existing `Arc<ReplicaRuntime>` (including any active [`InFlightLease`]
    /// counters) when `replica_id` already exists at `addr`, and avoids any transient
    /// `Active`/`Healthy` window when inserting a replica that starts out draining or unhealthy.
    pub fn upsert_replica_state(
        &self,
        replica_id: JobId,
        addr: SocketAddr,
        healthy: bool,
        draining_timeout: Option<Duration>,
    ) {
        let mut list = self.replicas.write().unwrap();
        if let Some(pos) = list.iter().position(|r| r.replica_id == replica_id) {
            if list[pos].addr == addr {
                let existing = &list[pos];
                existing.healthy.store(healthy, Ordering::Release);
                let mut st = existing.state.lock().unwrap();
                match draining_timeout {
                    Some(timeout) => {
                        if !matches!(*st, ReplicaState::Draining { .. }) {
                            ReplicaRuntime::set_state_locked(
                                &mut st,
                                &existing.state_tag,
                                ReplicaState::Draining {
                                    deadline: Instant::now() + timeout,
                                },
                            );
                        }
                    }
                    None => {
                        ReplicaRuntime::set_state_locked(
                            &mut st,
                            &existing.state_tag,
                            ReplicaState::Active,
                        );
                    }
                }
                self.topology_gen.fetch_add(1, Ordering::Release);
                return;
            }
            {
                let mut st = list[pos].state.lock().unwrap();
                ReplicaRuntime::set_state_locked(
                    &mut st,
                    &list[pos].state_tag,
                    ReplicaState::Removed,
                );
            }
            list.remove(pos);
        }

        let runtime = ReplicaRuntime::new(replica_id, addr);
        runtime.healthy.store(healthy, Ordering::Release);
        if let Some(timeout) = draining_timeout {
            let mut st = runtime.state.lock().unwrap();
            ReplicaRuntime::set_state_locked(
                &mut st,
                &runtime.state_tag,
                ReplicaState::Draining {
                    deadline: Instant::now() + timeout,
                },
            );
        }
        list.push(Arc::new(runtime));
        list.sort_by_key(|r| (r.replica_id.shard, r.replica_id.sequence));
        self.topology_gen.fetch_add(1, Ordering::Release);
    }

    /// Mark a replica healthy or unhealthy.
    pub fn set_replica_health(&self, replica_id: JobId, health: ReplicaHealth) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            r.healthy
                .store(health == ReplicaHealth::Healthy, Ordering::Release);
            self.topology_gen.fetch_add(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Publish a replica's self-reported load score (written by the guest via `/run/rvisor`)
    /// with an explicit wall-clock timestamp `now_ms`.
    pub fn update_reported_load(&self, replica_id: JobId, score: u32, now_ms: u64) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            r.reported_load_score
                .store(u64::from(score), Ordering::Release);
            r.reported_load_updated_ms.store(now_ms, Ordering::Release);
            r.has_mono_load.store(false, Ordering::Release);
            r.has_reported_load.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Publish a replica's self-reported `u64` load score (modeling `/run/rvisor/load` ingestion),
    /// timestamped monotonically via `Instant::now()` for TTL expiration checks.
    pub fn update_replica_load(&self, replica_id: JobId, score: u64) -> bool {
        let now_ms = current_unix_ms();
        let mono_ns = Instant::now()
            .saturating_duration_since(self.created_at)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            r.reported_load_score.store(score, Ordering::Release);
            r.reported_load_updated_ms.store(now_ms, Ordering::Release);
            r.reported_load_mono_ns.store(mono_ns, Ordering::Release);
            r.has_mono_load.store(true, Ordering::Release);
            r.has_reported_load.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Inspect a replica's last reported `(score, updated_ms)`, if any.
    pub fn replica_reported_load(&self, replica_id: JobId) -> Option<(u32, u64)> {
        let list = self.replicas.read().unwrap();
        list.iter()
            .find(|r| r.replica_id == replica_id)
            .and_then(|r| r.reported_load())
    }

    /// Inspect a replica's last monotonically timestamped `(score, Instant)`, if reported via
    /// [`Self::update_replica_load`].
    pub fn replica_reported_load_instant(&self, replica_id: JobId) -> Option<(u64, Instant)> {
        let list = self.replicas.read().unwrap();
        list.iter()
            .find(|r| r.replica_id == replica_id)
            .and_then(|r| {
                if r.has_mono_load.load(Ordering::Acquire) {
                    let score = r.reported_load_score.load(Ordering::Acquire);
                    let ns = r.reported_load_mono_ns.load(Ordering::Acquire);
                    Some((score, self.created_at + Duration::from_nanos(ns)))
                } else {
                    None
                }
            })
    }

    /// Mark a replica `Draining { deadline }`: immediately excluded from new balancing choices.
    pub fn mark_replica_draining(&self, replica_id: JobId, deadline: Instant) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            let mut st = r.state.lock().unwrap();
            ReplicaRuntime::set_state_locked(
                &mut st,
                &r.state_tag,
                ReplicaState::Draining { deadline },
            );
            self.topology_gen.fetch_add(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Begin draining a replica for `drain_timeout` without resetting an already-active drain
    /// deadline or disturbing existing [`InFlightLease`] counters.
    pub fn begin_replica_drain(&self, replica_id: JobId, drain_timeout: Duration) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            let mut st = r.state.lock().unwrap();
            if !matches!(*st, ReplicaState::Draining { .. }) {
                ReplicaRuntime::set_state_locked(
                    &mut st,
                    &r.state_tag,
                    ReplicaState::Draining {
                        deadline: Instant::now() + drain_timeout,
                    },
                );
                self.topology_gen.fetch_add(1, Ordering::Release);
            }
            true
        } else {
            false
        }
    }

    /// Mark a replica as having rolled back in-place under the exact same `replica_id`:
    /// increments its per-replica `reset_gen` and the pool's `topology_gen` without removing
    /// the replica, changing its health, or dropping `eligible_replica_count()` to 0.
    ///
    /// Returns the new `reset_gen`, or `None` if `replica_id` is not in the pool.
    pub fn mark_replica_reset(&self, replica_id: JobId) -> Option<u64> {
        let list = self.replicas.read().unwrap();
        let replica = list.iter().find(|r| r.replica_id == replica_id)?;
        let next = replica.reset_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.topology_gen.fetch_add(1, Ordering::Release);
        Some(next)
    }

    /// Mark a replica `Removed` and remove it from the pool table.
    pub fn remove_replica(&self, replica_id: JobId) -> bool {
        let mut list = self.replicas.write().unwrap();
        if let Some(pos) = list.iter().position(|r| r.replica_id == replica_id) {
            {
                let mut st = list[pos].state.lock().unwrap();
                ReplicaRuntime::set_state_locked(
                    &mut st,
                    &list[pos].state_tag,
                    ReplicaState::Removed,
                );
            }
            list.remove(pos);
            self.topology_gen.fetch_add(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Count currently eligible (Active & Healthy) replicas.
    pub fn eligible_replica_count(&self) -> usize {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .filter(|r| r.is_eligible())
            .count()
    }

    /// Count currently draining replicas.
    pub fn draining_replica_count(&self) -> usize {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .filter(|r| r.is_draining())
            .count()
    }

    /// Sum active in-flight leases across all replicas currently tracked by the pool.
    pub fn total_in_flight(&self) -> u64 {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .map(|r| r.in_flight())
            .sum()
    }

    /// Snapshot `(replica_id, in_flight, state)` for observability/tests.
    pub fn replica_snapshot(&self) -> Vec<(JobId, u64, ReplicaState)> {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .map(|r| (r.replica_id, r.in_flight(), r.state()))
            .collect()
    }

    /// Monotonic topology generation incremented on every replica add, remove, drain, or health update.
    pub fn topology_generation(&self) -> u64 {
        self.topology_gen.load(Ordering::Acquire)
    }

    /// Snapshot `(replica_id, addr)` for every replica currently tracked by the pool.
    pub fn replica_addrs(&self) -> Vec<(JobId, SocketAddr)> {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .map(|r| (r.replica_id, r.addr))
            .collect()
    }

    /// Snapshot `(replica_id, addr, reset_gen)` for every replica currently tracked by the pool.
    pub fn replica_reset_generations(&self) -> Vec<(JobId, SocketAddr, u64)> {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .map(|r| (r.replica_id, r.addr, r.reset_gen()))
            .collect()
    }

    /// Snapshot `(replica_id, addr)` for every currently eligible (Active & Healthy) replica.
    pub fn eligible_replicas(&self) -> Vec<(JobId, SocketAddr)> {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .filter(|r| r.is_eligible())
            .map(|r| (r.replica_id, r.addr))
            .collect()
    }

    /// Select one eligible replica according to the pool's [`BalancingPolicy`] and
    /// atomically acquire an [`InFlightLease`] (incrementing `in_flight` until dropped).
    pub fn acquire_replica(&self, ctx: &RequestContext) -> Option<InFlightLease> {
        self.acquire_replica_with_load_ttl(ctx, None)
    }

    /// Select one eligible replica, optionally enforcing an upper-bound `load_ttl` override
    /// for [`BalancingPolicy::LeastLoadedReported`].
    pub fn acquire_replica_with_load_ttl(
        &self,
        ctx: &RequestContext,
        load_ttl: Option<Duration>,
    ) -> Option<InFlightLease> {
        let list = self.replicas.read().unwrap();
        let eligible_count = list.iter().filter(|r| r.is_eligible()).count();
        if eligible_count == 0 {
            return None;
        }

        let policy = self.policy.read().unwrap().clone();
        let chosen = match policy {
            BalancingPolicy::RoundRobin => {
                let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % eligible_count;
                if eligible_count == list.len() {
                    Arc::clone(&list[idx])
                } else {
                    Arc::clone(list.iter().filter(|r| r.is_eligible()).nth(idx)?)
                }
            }
            BalancingPolicy::LeastInFlight => self.pick_least_in_flight_from_list(&list)?,
            BalancingPolicy::BoundedConsistentHash {
                key_source,
                load_bound_pct,
            } => {
                let key = ctx.extract_hash_key(&key_source);
                self.pick_bounded_consistent_hash_cached(&list, &key, load_bound_pct)?
            }
            BalancingPolicy::LeastLoadedReported { max_staleness_ms } => self
                .pick_least_loaded_reported_from_list(
                    &list,
                    ctx.now_ms,
                    max_staleness_ms,
                    load_ttl,
                )?,
        };

        chosen.in_flight.fetch_add(1, Ordering::AcqRel);
        Some(InFlightLease { replica: chosen })
    }

    fn pick_least_in_flight_from_list(
        &self,
        list: &[Arc<ReplicaRuntime>],
    ) -> Option<Arc<ReplicaRuntime>> {
        let n = list.len();
        if n == 0 {
            return None;
        }
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % n;
        let mut best: Option<(usize, u64)> = None;
        for offset in 0..n {
            let idx = (start + offset) % n;
            let r = &list[idx];
            if !r.is_eligible() {
                continue;
            }
            let load = r.in_flight();
            match best {
                None => best = Some((idx, load)),
                Some((_, best_load)) if load < best_load => best = Some((idx, load)),
                _ => {}
            }
        }
        best.map(|(idx, _)| Arc::clone(&list[idx]))
    }

    fn pick_least_in_flight(&self, eligible: &[Arc<ReplicaRuntime>]) -> Arc<ReplicaRuntime> {
        let n = eligible.len();
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % n;
        let mut best_idx = start;
        let mut best_load = eligible[start].in_flight();
        for offset in 1..n {
            let idx = (start + offset) % n;
            let load = eligible[idx].in_flight();
            if load < best_load {
                best_load = load;
                best_idx = idx;
            }
        }
        Arc::clone(&eligible[best_idx])
    }

    fn pick_bounded_consistent_hash_cached(
        &self,
        list: &[Arc<ReplicaRuntime>],
        key: &[u8],
        load_bound_pct: u32,
    ) -> Option<Arc<ReplicaRuntime>> {
        let cur_gen = self.topology_gen.load(Ordering::Acquire);
        {
            let cached = self.hash_ring.read().unwrap();
            if cached.generation == cur_gen && !cached.eligible.is_empty() {
                return Some(self.walk_bounded_ring(
                    &cached.eligible,
                    &cached.ring,
                    key,
                    load_bound_pct,
                ));
            }
        }

        // Rebuild cached deterministic SHA-256 virtual-node ring once per topology change.
        let eligible: Vec<Arc<ReplicaRuntime>> =
            list.iter().filter(|r| r.is_eligible()).cloned().collect();
        if eligible.is_empty() {
            return None;
        }
        const VNODES: u32 = 64;
        let mut ring: Vec<(u64, usize)> = Vec::with_capacity(eligible.len() * (VNODES as usize));
        for (idx, r) in eligible.iter().enumerate() {
            let id_bytes = r.replica_id.to_le_bytes();
            for v in 0..VNODES {
                let mut vkey = [0u8; 14];
                vkey[..10].copy_from_slice(&id_bytes);
                vkey[10..14].copy_from_slice(&v.to_le_bytes());
                let digest = sha256(&vkey);
                let pt = u64::from_le_bytes(digest[0..8].try_into().unwrap());
                ring.push((pt, idx));
            }
        }
        ring.sort_unstable_by_key(|&(pt, _)| pt);

        let chosen = self.walk_bounded_ring(&eligible, &ring, key, load_bound_pct);
        let mut cache = self.hash_ring.write().unwrap();
        cache.generation = cur_gen;
        cache.eligible = eligible;
        cache.ring = ring;
        Some(chosen)
    }

    fn walk_bounded_ring(
        &self,
        eligible: &[Arc<ReplicaRuntime>],
        ring: &[(u64, usize)],
        key: &[u8],
        load_bound_pct: u32,
    ) -> Arc<ReplicaRuntime> {
        let n = eligible.len();
        if n == 1 || ring.is_empty() {
            return Arc::clone(&eligible[0]);
        }

        let total_load: u64 = eligible.iter().map(|r| r.in_flight()).sum();
        let factor = (load_bound_pct.max(100) as f64) / 100.0;
        let cap = (((total_load + 1) as f64 / (n as f64)) * factor)
            .ceil()
            .max(1.0) as u64;

        let key_digest = sha256(key);
        let target = u64::from_le_bytes(key_digest[0..8].try_into().unwrap());
        let start = match ring.binary_search_by_key(&target, |&(pt, _)| pt) {
            Ok(i) | Err(i) => i % ring.len(),
        };

        let mut seen = vec![false; n];
        let mut seen_count = 0usize;
        for step in 0..ring.len() {
            let idx = ring[(start + step) % ring.len()].1;
            if seen[idx] {
                continue;
            }
            seen[idx] = true;
            seen_count += 1;
            if eligible[idx].in_flight() < cap {
                return Arc::clone(&eligible[idx]);
            }
            if seen_count == n {
                break;
            }
        }

        // Rounding fallback: select least in-flight replica.
        self.pick_least_in_flight(eligible)
    }

    fn pick_least_loaded_reported_from_list(
        &self,
        list: &[Arc<ReplicaRuntime>],
        now_ms: u64,
        max_staleness_ms: u64,
        load_ttl: Option<Duration>,
    ) -> Option<Arc<ReplicaRuntime>> {
        let n = list.len();
        if n == 0 {
            return None;
        }
        let mono_now_ns = Instant::now()
            .saturating_duration_since(self.created_at)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;

        let (eff_ms, eff_ns) = match load_ttl {
            Some(ttl) => {
                let ttl_ms = ttl.as_millis().min(u128::from(u64::MAX)) as u64;
                let ttl_ns = ttl.as_nanos().min(u128::from(u64::MAX)) as u64;
                if max_staleness_ms == 0 {
                    (ttl_ms, ttl_ns)
                } else {
                    (
                        max_staleness_ms.min(ttl_ms),
                        max_staleness_ms.saturating_mul(1_000_000).min(ttl_ns),
                    )
                }
            }
            None => (max_staleness_ms, max_staleness_ms.saturating_mul(1_000_000)),
        };

        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % n;
        let mut best: Option<(u64, u64, usize)> = None;
        let mut any_missing_or_stale = false;

        for offset in 0..n {
            let idx = (start + offset) % n;
            let r = &list[idx];
            if !r.is_eligible() {
                continue;
            }
            let fresh_score = if r.has_mono_load.load(Ordering::Acquire) {
                let updated_ns = r.reported_load_mono_ns.load(Ordering::Acquire);
                if mono_now_ns.saturating_sub(updated_ns) <= eff_ns {
                    Some(r.reported_load_score.load(Ordering::Acquire))
                } else {
                    None
                }
            } else if r.has_reported_load.load(Ordering::Acquire) {
                let updated_ms = r.reported_load_updated_ms.load(Ordering::Acquire);
                if now_ms.saturating_sub(updated_ms) <= eff_ms {
                    Some(r.reported_load_score.load(Ordering::Acquire))
                } else {
                    None
                }
            } else {
                None
            };

            let Some(score) = fresh_score else {
                any_missing_or_stale = true;
                break;
            };

            let in_flight = r.in_flight();
            let candidate = (score, in_flight, idx);
            let is_better = match best {
                None => true,
                Some((b_score, b_inflight, _)) => {
                    score < b_score || (score == b_score && in_flight < b_inflight)
                }
            };
            if is_better {
                best = Some(candidate);
            }
        }

        if any_missing_or_stale {
            return self.pick_least_in_flight_from_list(list);
        }

        match best {
            Some((_, _, idx)) => Some(Arc::clone(&list[idx])),
            None => self.pick_least_in_flight_from_list(list),
        }
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
