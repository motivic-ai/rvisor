//! Distributed singleton lease gate (`#1555`, `#1636`) backed by `rvisor-lease` /
//! `rvisor-infra-data` exclusive locks in `rvisor.control`, with an always-leader
//! local mode for single-front / in-memory deployments.
//!
//! Ensures multi-front API clusters elect at most one active `idle_pause` sweeper
//! and at most one active `tunnel_watcher` at a time, with automatic renewal and
//! prompt failover when the leader front shuts down or loses connectivity.

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_lease::FencingToken;

use super::client::ControlStore;

/// Default lease TTL (ms) for singleton background workers (`idle_pause`, `tunnel_watcher`).
pub const DEFAULT_SINGLETON_LEASE_TTL_MS: u64 = 5_000;

const MIN_LEASE_TTL_MS: u64 = 200;
const MIN_TICK_INTERVAL: Duration = Duration::from_millis(25);

/// Configuration for a distributed [`SingletonLeaseGate`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SingletonLeaseConfig {
    /// Lock object name inside `rvisor.control` (e.g. `lease.idle_pause`).
    pub lease_name: String,
    /// Unique identifier for this API front instance.
    pub holder_id: String,
    /// Lease TTL in milliseconds (clamped to >= 200 ms).
    pub ttl_ms: u64,
    /// Renewal cadence while holding leadership (defaults to `ttl_ms / 3`).
    pub renew_interval: Duration,
    /// Retry cadence while standby (defaults to `ttl_ms / 4`).
    pub retry_interval: Duration,
}

impl SingletonLeaseConfig {
    /// Construct a [`SingletonLeaseConfig`] with balanced renewal and retry intervals derived
    /// from `ttl_ms`.
    pub fn new(lease_name: impl Into<String>, holder_id: impl Into<String>, ttl_ms: u64) -> Self {
        let ttl_ms = ttl_ms.max(MIN_LEASE_TTL_MS);
        let renew_interval = Duration::from_millis(ttl_ms / 3).max(MIN_TICK_INTERVAL);
        let retry_interval = Duration::from_millis(ttl_ms / 4).max(MIN_TICK_INTERVAL);
        Self {
            lease_name: lease_name.into(),
            holder_id: holder_id.into(),
            ttl_ms,
            renew_interval,
            retry_interval,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct HeldLease {
    token: FencingToken,
    local_deadline: Instant,
}

struct GateInner {
    lease_name: String,
    holder_id: String,
    always_leader: bool,
    held: Mutex<Option<HeldLease>>,
    stop: AtomicBool,
    wake: (Mutex<bool>, Condvar),
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Singleton leadership gate for background API workers (`idle_pause`, `tunnel_watcher`).
///
/// Cheaply cloneable via internal `Arc`. Calling [`Self::shutdown`] (or dropping the last
/// handle) releases the distributed lock immediately so standby fronts take over without
/// waiting for TTL expiry.
pub struct SingletonLeaseGate {
    inner: Arc<GateInner>,
}

impl fmt::Debug for SingletonLeaseGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SingletonLeaseGate")
            .field("lease_name", &self.inner.lease_name)
            .field("holder_id", &self.inner.holder_id)
            .field("always_leader", &self.inner.always_leader)
            .field("is_leader", &self.is_leader())
            .field("fencing_token", &self.fencing_token())
            .finish()
    }
}

impl SingletonLeaseGate {
    /// Construct an always-leader local gate (zero background threads) for single-front or
    /// in-memory API servers where no `ControlStore` is configured.
    pub fn always_leader(lease_name: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(GateInner {
                lease_name: lease_name.into(),
                holder_id: "local".to_owned(),
                always_leader: true,
                held: Mutex::new(None),
                stop: AtomicBool::new(false),
                wake: (Mutex::new(false), Condvar::new()),
                thread: Mutex::new(None),
            }),
        }
    }

    /// Start a distributed singleton lease gate backed by `rvisor-infra-data` locks in
    /// `rvisor.control`.
    ///
    /// Performs an immediate non-blocking acquisition attempt before spawning the background
    /// renewal/failover thread so the first front to start typically acquires leadership
    /// synchronously.
    pub fn start(store: ControlStore, config: SingletonLeaseConfig) -> io::Result<Self> {
        let ttl_ms = config.ttl_ms.max(MIN_LEASE_TTL_MS);
        let initial_held =
            match store.lock_acquire(&config.lease_name, &config.holder_id, ttl_ms, 0) {
                Ok(resp) => Some(HeldLease {
                    token: FencingToken(resp.fencing_token),
                    local_deadline: Instant::now() + Duration::from_millis(ttl_ms),
                }),
                Err(_) => None,
            };

        let inner = Arc::new(GateInner {
            lease_name: config.lease_name.clone(),
            holder_id: config.holder_id.clone(),
            always_leader: false,
            held: Mutex::new(initial_held),
            stop: AtomicBool::new(false),
            wake: (Mutex::new(false), Condvar::new()),
            thread: Mutex::new(None),
        });

        let bg_inner = Arc::clone(&inner);
        let thread_name = format!("rvisor-lease-{}", config.lease_name);
        let handle = thread::Builder::new().name(thread_name).spawn(move || {
            lease_loop(store, config, bg_inner);
        })?;
        *inner.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);

        Ok(Self { inner })
    }

    /// Returns `true` iff this front currently holds a valid (non-expired) lease for
    /// [`Self::lease_name`].
    pub fn is_leader(&self) -> bool {
        if self.inner.stop.load(Ordering::Acquire) {
            return false;
        }
        if self.inner.always_leader {
            return true;
        }
        let guard = self.inner.held.lock().unwrap_or_else(|e| e.into_inner());
        guard.is_some_and(|h| Instant::now() < h.local_deadline)
    }

    /// Return the current monotonic [`FencingToken`] iff this front is the active leader.
    pub fn fencing_token(&self) -> Option<FencingToken> {
        if self.inner.stop.load(Ordering::Acquire) {
            return None;
        }
        if self.inner.always_leader {
            return Some(FencingToken(1));
        }
        let guard = self.inner.held.lock().unwrap_or_else(|e| e.into_inner());
        guard.and_then(|h| (Instant::now() < h.local_deadline).then_some(h.token))
    }

    /// Return the lock resource name governed by this gate.
    pub fn lease_name(&self) -> &str {
        &self.inner.lease_name
    }

    /// Return this front's holder identifier.
    pub fn holder_id(&self) -> &str {
        &self.inner.holder_id
    }

    /// Relinquish leadership (if held) and join the background renewal thread. Idempotent.
    pub fn shutdown(&self) {
        self.inner.stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &self.inner.wake;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        let handle = self
            .inner
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

impl Drop for SingletonLeaseGate {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lease_loop(store: ControlStore, config: SingletonLeaseConfig, inner: Arc<GateInner>) {
    let ttl_ms = config.ttl_ms.max(MIN_LEASE_TTL_MS);
    let renew_interval = config.renew_interval.max(MIN_TICK_INTERVAL);
    let retry_interval = config.retry_interval.max(MIN_TICK_INTERVAL);

    loop {
        let is_currently_leader = inner
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let wait_dur = if is_currently_leader {
            renew_interval
        } else {
            retry_interval
        };

        {
            let (lock, cv) = &inner.wake;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *guard || inner.stop.load(Ordering::Acquire) {
                break;
            }
            let (guard, _) = cv
                .wait_timeout_while(guard, wait_dur, |stopped| !*stopped)
                .unwrap_or_else(|e| e.into_inner());
            if *guard || inner.stop.load(Ordering::Acquire) {
                break;
            }
        }

        let current = *inner.held.lock().unwrap_or_else(|e| e.into_inner());
        match current {
            Some(held) => {
                match store.lock_renew(&config.lease_name, &config.holder_id, held.token.0, ttl_ms)
                {
                    Ok(resp) => {
                        let mut guard = inner.held.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = Some(HeldLease {
                            token: FencingToken(resp.fencing_token),
                            local_deadline: Instant::now() + Duration::from_millis(ttl_ms),
                        });
                    }
                    Err(_) => {
                        let mut guard = inner.held.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = None;
                    }
                }
            }
            None => {
                if let Ok(resp) =
                    store.lock_acquire(&config.lease_name, &config.holder_id, ttl_ms, 0)
                {
                    let mut guard = inner.held.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(HeldLease {
                        token: FencingToken(resp.fencing_token),
                        local_deadline: Instant::now() + Duration::from_millis(ttl_ms),
                    });
                }
            }
        }
    }

    // Best-effort prompt release on shutdown so standby fronts fail over immediately.
    let to_release = inner.held.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(held) = to_release {
        let _ = store.lock_release(&config.lease_name, &config.holder_id, held.token.0);
    }
}

#[cfg(test)]
#[path = "singleton_test.rs"]
mod tests;
