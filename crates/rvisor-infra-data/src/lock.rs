//! Distributed `Lock`, `RLock`, and `RWLock` primitives with TTL leases, strictly monotonic
//! [`FencingToken`]s, blocking `Condvar` wait, and exact `LockExpired` / `LockTaken` /
//! `LockNotHeld` diagnostics.
//!
//! Lock state is cleanly encapsulated inside [`LockEngineState`] so Wave 2 can swap it directly
//! onto `rvisor_lease::LeaseEngine` without changing wire or service code.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_lease::FencingToken;

use crate::error::DataError;
use crate::proto::{LockAcquireResp, LockCheckResp, LockMode, LockRenewResp, ObjectKind};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::util::{Clock, FastBuildHasher};

/// Default lock lease TTL when caller specifies `0` (30 seconds).
pub const DEFAULT_LOCK_TTL_MS: u64 = 30_000;
const MAX_HISTORY_ENTRIES: usize = 4096;

/// Planned lock grant validated without mutating active grants (for WAL-before-mutate).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockAcquirePlan {
    pub mode: LockMode,
    pub fencing_token: u64,
    pub expires_at_ms: u64,
    pub reentrant_depth: u32,
    is_reentrant_bump: bool,
}

/// Planned lock lease renewal validated without mutating active grants (for WAL-before-mutate).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockRenewPlan {
    pub fencing_token: u64,
    pub expires_at_ms: u64,
    mode: LockMode,
    depth: u32,
}

#[derive(Clone, Debug)]
struct ActiveGrant {
    holder_id: String,
    token: FencingToken,
    mode: LockMode,
    depth: u32,
    expires_at_ms: u64,
    recall_pending: bool,
}

#[derive(Clone, Debug)]
struct ExpiredGrant {
    holder_id: String,
    expired_at_ms: u64,
}

/// Self-contained state machine for a single `Lock`, `RLock`, or `RWLock`.
struct LockEngineState {
    kind: ObjectKind,
    default_ttl_ms: u64,
    next_token: u64,
    grants: Vec<ActiveGrant>,
    expired_grants: HashMap<u64, ExpiredGrant, FastBuildHasher>,
    expired_order: VecDeque<u64>,
    released_tokens: HashSet<u64, FastBuildHasher>,
    released_order: VecDeque<u64>,
    exclusive_waiters: usize,
    waiters: usize,
    closed: bool,
}

impl LockEngineState {
    fn new(kind: ObjectKind, default_ttl_ms: u64) -> Self {
        Self {
            kind,
            default_ttl_ms: if default_ttl_ms == 0 {
                DEFAULT_LOCK_TTL_MS
            } else {
                default_ttl_ms
            },
            next_token: 1,
            grants: Vec::new(),
            expired_grants: HashMap::with_hasher(FastBuildHasher::new()),
            expired_order: VecDeque::new(),
            released_tokens: HashSet::with_hasher(FastBuildHasher::new()),
            released_order: VecDeque::new(),
            exclusive_waiters: 0,
            waiters: 0,
            closed: false,
        }
    }

    fn record_expired(&mut self, token: u64, holder_id: String, expired_at_ms: u64) {
        self.expired_grants.insert(
            token,
            ExpiredGrant {
                holder_id,
                expired_at_ms,
            },
        );
        self.expired_order.push_back(token);
        while self.expired_order.len() > MAX_HISTORY_ENTRIES {
            if let Some(old) = self.expired_order.pop_front() {
                self.expired_grants.remove(&old);
            }
        }
    }

    fn record_released(&mut self, token: u64) {
        self.released_tokens.insert(token);
        self.released_order.push_back(token);
        while self.released_order.len() > MAX_HISTORY_ENTRIES {
            if let Some(old) = self.released_order.pop_front() {
                self.released_tokens.remove(&old);
            }
        }
    }

    fn reap_expired(&mut self, now_ms: u64) -> usize {
        let mut reaped = 0usize;
        let mut i = 0;
        while i < self.grants.len() {
            if self.grants[i].expires_at_ms <= now_ms {
                let g = self.grants.swap_remove(i);
                self.record_expired(g.token.0, g.holder_id, g.expires_at_ms);
                reaped += 1;
            } else {
                i += 1;
            }
        }
        reaped
    }

    fn soonest_expiry_ms(&self) -> Option<u64> {
        self.grants.iter().map(|g| g.expires_at_ms).min()
    }

    fn validate_mode(&self, mode: LockMode) -> Result<LockMode, DataError> {
        match self.kind {
            ObjectKind::Lock => match mode {
                LockMode::Exclusive => Ok(LockMode::Exclusive),
                _ => Err(DataError::InvalidArgument(format!(
                    "Lock only supports Exclusive mode, got {mode:?}"
                ))),
            },
            ObjectKind::RLock => match mode {
                LockMode::Exclusive | LockMode::Reentrant => Ok(LockMode::Reentrant),
                LockMode::Shared => Err(DataError::InvalidArgument(
                    "RLock does not support Shared mode".into(),
                )),
            },
            ObjectKind::RWLock => match mode {
                LockMode::Exclusive | LockMode::Shared => Ok(mode),
                LockMode::Reentrant => Err(DataError::InvalidArgument(
                    "RWLock only supports Exclusive or Shared mode".into(),
                )),
            },
            other => Err(DataError::KindMismatch(format!(
                "expected lock kind, got {other:?}"
            ))),
        }
    }

    /// Try to acquire immediately at `now_ms`. Returns `Ok(resp)` if granted or `Err(LockContended)`.
    fn try_acquire(
        &mut self,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        now_ms: u64,
        allow_shared_behind_writer: bool,
    ) -> Result<LockAcquireResp, DataError> {
        self.reap_expired(now_ms);
        let eff_ttl = if ttl_ms == 0 {
            self.default_ttl_ms
        } else {
            ttl_ms
        };
        let expires_at_ms = now_ms.saturating_add(eff_ttl);

        match mode {
            LockMode::Reentrant => {
                if let Some(existing) = self.grants.first_mut() {
                    if existing.holder_id == holder_id {
                        existing.depth = existing.depth.saturating_add(1);
                        // Never shrink an outer reentrant lease with a shorter inner TTL!
                        existing.expires_at_ms = existing.expires_at_ms.max(expires_at_ms);
                        return Ok(LockAcquireResp {
                            fencing_token: existing.token.0,
                            expires_at_ms: existing.expires_at_ms,
                            reentrant_depth: existing.depth,
                        });
                    }
                    return Err(DataError::LockContended {
                        current_token: existing.token.0,
                        expires_at_ms: existing.expires_at_ms,
                        msg: format!("RLock held by '{}'", existing.holder_id),
                    });
                }
                let tok = FencingToken(self.next_token);
                self.next_token += 1;
                self.grants.push(ActiveGrant {
                    holder_id: holder_id.to_owned(),
                    token: tok,
                    mode: LockMode::Reentrant,
                    depth: 1,
                    expires_at_ms,
                    recall_pending: false,
                });
                Ok(LockAcquireResp {
                    fencing_token: tok.0,
                    expires_at_ms,
                    reentrant_depth: 1,
                })
            }
            LockMode::Exclusive => {
                if let Some(existing) = self.grants.first() {
                    return Err(DataError::LockContended {
                        current_token: existing.token.0,
                        expires_at_ms: existing.expires_at_ms,
                        msg: format!("lock held by '{}'", existing.holder_id),
                    });
                }
                let tok = FencingToken(self.next_token);
                self.next_token += 1;
                self.grants.push(ActiveGrant {
                    holder_id: holder_id.to_owned(),
                    token: tok,
                    mode: LockMode::Exclusive,
                    depth: 1,
                    expires_at_ms,
                    recall_pending: false,
                });
                Ok(LockAcquireResp {
                    fencing_token: tok.0,
                    expires_at_ms,
                    reentrant_depth: 1,
                })
            }
            LockMode::Shared => {
                if let Some(excl) = self.grants.iter().find(|g| g.mode != LockMode::Shared) {
                    return Err(DataError::LockContended {
                        current_token: excl.token.0,
                        expires_at_ms: excl.expires_at_ms,
                        msg: format!("RWLock exclusively held by '{}'", excl.holder_id),
                    });
                }
                if !allow_shared_behind_writer && self.exclusive_waiters > 0 {
                    let (tok, exp) = self
                        .grants
                        .first()
                        .map_or((self.next_token.saturating_sub(1), now_ms), |g| {
                            (g.token.0, g.expires_at_ms)
                        });
                    return Err(DataError::LockContended {
                        current_token: tok,
                        expires_at_ms: exp,
                        msg: "RWLock has a pending exclusive writer".into(),
                    });
                }
                let tok = FencingToken(self.next_token);
                self.next_token += 1;
                self.grants.push(ActiveGrant {
                    holder_id: holder_id.to_owned(),
                    token: tok,
                    mode: LockMode::Shared,
                    depth: 1,
                    expires_at_ms,
                    recall_pending: false,
                });
                Ok(LockAcquireResp {
                    fencing_token: tok.0,
                    expires_at_ms,
                    reentrant_depth: 1,
                })
            }
        }
    }

    /// Check if `holder_id` could acquire `mode` right now (after `reap_expired`).
    fn can_acquire_now(&self, holder_id: &str, mode: LockMode) -> bool {
        match mode {
            LockMode::Reentrant => {
                self.grants.is_empty()
                    || self
                        .grants
                        .first()
                        .is_some_and(|gr| gr.holder_id == holder_id)
            }
            LockMode::Exclusive => self.grants.is_empty(),
            LockMode::Shared => {
                !self.grants.iter().any(|gr| gr.mode != LockMode::Shared)
                    && self.exclusive_waiters == 0
            }
        }
    }

    /// Compute the exact grant plan WITHOUT mutating `self.grants` or `self.next_token`.
    fn plan_acquire(
        &mut self,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<LockAcquirePlan, DataError> {
        self.reap_expired(now_ms);
        let eff_ttl = if ttl_ms == 0 {
            self.default_ttl_ms
        } else {
            ttl_ms
        };
        let expires_at_ms = now_ms.saturating_add(eff_ttl);

        match mode {
            LockMode::Reentrant => {
                if let Some(existing) = self.grants.first() {
                    if existing.holder_id == holder_id {
                        return Ok(LockAcquirePlan {
                            mode: LockMode::Reentrant,
                            fencing_token: existing.token.0,
                            expires_at_ms: existing.expires_at_ms.max(expires_at_ms),
                            reentrant_depth: existing.depth.saturating_add(1),
                            is_reentrant_bump: true,
                        });
                    }
                    return Err(DataError::LockContended {
                        current_token: existing.token.0,
                        expires_at_ms: existing.expires_at_ms,
                        msg: format!("RLock held by '{}'", existing.holder_id),
                    });
                }
                Ok(LockAcquirePlan {
                    mode: LockMode::Reentrant,
                    fencing_token: self.next_token,
                    expires_at_ms,
                    reentrant_depth: 1,
                    is_reentrant_bump: false,
                })
            }
            LockMode::Exclusive => {
                if let Some(existing) = self.grants.first() {
                    return Err(DataError::LockContended {
                        current_token: existing.token.0,
                        expires_at_ms: existing.expires_at_ms,
                        msg: format!("lock held by '{}'", existing.holder_id),
                    });
                }
                Ok(LockAcquirePlan {
                    mode: LockMode::Exclusive,
                    fencing_token: self.next_token,
                    expires_at_ms,
                    reentrant_depth: 1,
                    is_reentrant_bump: false,
                })
            }
            LockMode::Shared => {
                if let Some(excl) = self.grants.iter().find(|g| g.mode != LockMode::Shared) {
                    return Err(DataError::LockContended {
                        current_token: excl.token.0,
                        expires_at_ms: excl.expires_at_ms,
                        msg: format!("RWLock exclusively held by '{}'", excl.holder_id),
                    });
                }
                if self.exclusive_waiters > 0 {
                    let (tok, exp) = self
                        .grants
                        .first()
                        .map_or((self.next_token.saturating_sub(1), now_ms), |g| {
                            (g.token.0, g.expires_at_ms)
                        });
                    return Err(DataError::LockContended {
                        current_token: tok,
                        expires_at_ms: exp,
                        msg: "RWLock has a pending exclusive writer".into(),
                    });
                }
                Ok(LockAcquirePlan {
                    mode: LockMode::Shared,
                    fencing_token: self.next_token,
                    expires_at_ms,
                    reentrant_depth: 1,
                    is_reentrant_bump: false,
                })
            }
        }
    }

    /// Diagnose why `(holder_id, fencing_token)` is no longer valid: `LockTaken` vs `LockExpired`
    /// vs `LockNotHeld`.
    fn diagnose_invalid_holder(&self, holder_id: &str, fencing_token: u64) -> DataError {
        if self.released_tokens.contains(&fencing_token) {
            return DataError::LockNotHeld(format!(
                "lock token {fencing_token} for '{holder_id}' was already released"
            ));
        }

        if let Some(exp) = self.expired_grants.get(&fencing_token)
            && exp.holder_id == holder_id
        {
            if let Some(active) = self.grants.first() {
                return DataError::LockTaken {
                    current_token: active.token.0,
                    current_holder: active.holder_id.clone(),
                    msg: format!(
                        "lock token {fencing_token} expired and was taken by '{}'",
                        active.holder_id
                    ),
                };
            }
            return DataError::LockExpired {
                expired_at_ms: exp.expired_at_ms,
                last_token: self.next_token.saturating_sub(1),
                msg: format!(
                    "lock token {fencing_token} for '{holder_id}' expired at {}",
                    exp.expired_at_ms
                ),
            };
        }

        if let Some(active) = self.grants.first()
            && active.holder_id != holder_id
            && fencing_token != 0
            && fencing_token < active.token.0
        {
            return DataError::LockTaken {
                current_token: active.token.0,
                current_holder: active.holder_id.clone(),
                msg: format!(
                    "lock is currently held by '{}' (token {})",
                    active.holder_id, active.token.0
                ),
            };
        }

        DataError::LockNotHeld(format!(
            "holder '{holder_id}' does not hold token {fencing_token}"
        ))
    }
}

/// Thread-safe distributed lock (`Lock`, `RLock`, or `RWLock`) with TTL leases and blocking wait.
pub struct LockObject {
    inner: Mutex<LockEngineState>,
    cv: Condvar,
}

impl std::fmt::Debug for LockObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LockObject")
            .field("kind", &g.kind)
            .field("next_token", &g.next_token)
            .field("active_grants", &g.grants.len())
            .finish()
    }
}

impl LockObject {
    pub fn new(kind: ObjectKind, default_ttl_ms: u64) -> Self {
        Self {
            inner: Mutex::new(LockEngineState::new(kind, default_ttl_ms)),
            cv: Condvar::new(),
        }
    }

    pub fn close_and_wake(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        self.cv.notify_all();
    }

    pub fn wake_waiters(&self) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.waiters > 0 {
            self.cv.notify_all();
        }
    }

    /// Acquire the lock, optionally blocking up to `wait_ms` until free or lease expires.
    #[allow(clippy::too_many_arguments)]
    pub fn acquire(
        &self,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        wait_ms: u32,
        clock: &dyn Clock,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<LockAcquireResp, DataError> {
        if holder_id.is_empty() {
            return Err(DataError::InvalidArgument(
                "holder_id cannot be empty".into(),
            ));
        }
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let resolved_mode = g.validate_mode(mode)?;

        // Fast try before registering waiter counters.
        let now_ms = clock.now_ms();
        match g.try_acquire(holder_id, resolved_mode, ttl_ms, now_ms, false) {
            Ok(resp) => return Ok(resp),
            Err(err) if deadline.is_none() => return Err(err),
            Err(_) => {}
        }

        let dl = deadline.unwrap();
        let is_excl = resolved_mode == LockMode::Exclusive;
        g.waiters += 1;
        if is_excl {
            g.exclusive_waiters += 1;
        }

        let result = loop {
            if g.closed || shutdown.load(Ordering::Relaxed) {
                break Err(DataError::Draining(
                    "lock closed during acquire wait".into(),
                ));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(DataError::Cancelled("lock acquire cancelled".into()));
            }
            let now_inst = Instant::now();
            if now_inst >= dl {
                break Err(DataError::Timeout(format!(
                    "timed out waiting {clamped_wait}ms to acquire lock for '{holder_id}'"
                )));
            }
            let mut wait_dur = dl.saturating_duration_since(now_inst);
            if let Some(soonest) = g.soonest_expiry_ms() {
                let now_ms = clock.now_ms();
                let until_exp = Duration::from_millis(soonest.saturating_sub(now_ms).max(1));
                if until_exp < wait_dur {
                    wait_dur = until_exp;
                }
            }
            let (next_g, _) = self
                .cv
                .wait_timeout(g, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
            // Check closed, shutdown, and cancel BEFORE attempting try_acquire after wakeup!
            if g.closed || shutdown.load(Ordering::Relaxed) {
                break Err(DataError::Draining(
                    "lock closed during acquire wait".into(),
                ));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(DataError::Cancelled("lock acquire cancelled".into()));
            }
            let now_ms = clock.now_ms();
            if let Ok(resp) = g.try_acquire(holder_id, resolved_mode, ttl_ms, now_ms, false) {
                break Ok(resp);
            }
        };

        g.waiters -= 1;
        if is_excl {
            g.exclusive_waiters -= 1;
            if g.exclusive_waiters == 0 && g.waiters > 0 {
                self.cv.notify_all();
            }
        }
        result
    }

    /// Validate and plan a lock acquisition WITHOUT mutating grants or `next_token`
    /// (caller holds per-object `durable_gate`, commits WAL first, then calls
    /// [`Self::commit_acquire`]).
    #[allow(clippy::too_many_arguments)]
    pub fn preview_acquire(
        &self,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        now_ms: u64,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<LockAcquirePlan, DataError> {
        if holder_id.is_empty() {
            return Err(DataError::InvalidArgument(
                "holder_id cannot be empty".into(),
            ));
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || shutdown.load(Ordering::Relaxed) {
            return Err(DataError::Draining("lock closed".into()));
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(DataError::Cancelled("lock acquire cancelled".into()));
        }
        let resolved_mode = g.validate_mode(mode)?;
        g.plan_acquire(holder_id, resolved_mode, ttl_ms, now_ms)
    }

    /// Wait until the lock becomes potentially acquirable (or closed/shutdown/cancelled/timeout)
    /// WITHOUT mutating active grants (caller does NOT hold `durable_gate` while waiting).
    #[allow(clippy::too_many_arguments)]
    pub fn wait_until_retryable(
        &self,
        holder_id: &str,
        mode: LockMode,
        deadline: Instant,
        clamped_wait: u32,
        clock: &dyn Clock,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let resolved_mode = g.validate_mode(mode)?;
        let is_excl = resolved_mode == LockMode::Exclusive;
        g.waiters += 1;
        if is_excl {
            g.exclusive_waiters += 1;
        }

        let result = loop {
            if g.closed || shutdown.load(Ordering::Relaxed) {
                break Err(DataError::Draining(
                    "lock closed during acquire wait".into(),
                ));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(DataError::Cancelled("lock acquire cancelled".into()));
            }
            let now_ms = clock.now_ms();
            g.reap_expired(now_ms);
            if g.can_acquire_now(holder_id, resolved_mode) {
                break Ok(());
            }
            let now_inst = Instant::now();
            if now_inst >= deadline {
                break Err(DataError::Timeout(format!(
                    "timed out waiting {clamped_wait}ms to acquire lock for '{holder_id}'"
                )));
            }
            let mut wait_dur = deadline.saturating_duration_since(now_inst);
            if let Some(soonest) = g.soonest_expiry_ms() {
                let until_exp = Duration::from_millis(soonest.saturating_sub(now_ms).max(1));
                if until_exp < wait_dur {
                    wait_dur = until_exp;
                }
            }
            let (next_g, _) = self
                .cv
                .wait_timeout(g, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
            // Check closed, shutdown, and cancel IMMEDIATELY after wakeup before returning retryable!
            if g.closed || shutdown.load(Ordering::Relaxed) {
                break Err(DataError::Draining(
                    "lock closed during acquire wait".into(),
                ));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(DataError::Cancelled("lock acquire cancelled".into()));
            }
        };

        g.waiters -= 1;
        if is_excl {
            g.exclusive_waiters -= 1;
            if g.exclusive_waiters == 0 && g.waiters > 0 {
                self.cv.notify_all();
            }
        }
        result
    }

    /// Apply a WAL-committed [`LockAcquirePlan`] to in-memory state.
    pub fn commit_acquire(&self, holder_id: &str, plan: LockAcquirePlan) -> LockAcquireResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if plan.fencing_token >= g.next_token {
            g.next_token = plan.fencing_token + 1;
        }
        if plan.is_reentrant_bump
            && let Some(existing) = g
                .grants
                .iter_mut()
                .find(|gr| gr.holder_id == holder_id && gr.token.0 == plan.fencing_token)
        {
            existing.depth = plan.reentrant_depth;
            existing.expires_at_ms = existing.expires_at_ms.max(plan.expires_at_ms);
            return LockAcquireResp {
                fencing_token: existing.token.0,
                expires_at_ms: existing.expires_at_ms,
                reentrant_depth: existing.depth,
            };
        }
        // Remove any grant superseded by this newly committed grant (e.g., expired during fsync).
        if plan.mode != LockMode::Shared {
            let superseded = std::mem::take(&mut g.grants);
            for old in superseded {
                g.record_expired(old.token.0, old.holder_id, old.expires_at_ms);
            }
        } else {
            let mut i = 0;
            while i < g.grants.len() {
                if g.grants[i].mode != LockMode::Shared {
                    let old = g.grants.swap_remove(i);
                    g.record_expired(old.token.0, old.holder_id, old.expires_at_ms);
                } else {
                    i += 1;
                }
            }
        }
        g.grants.push(ActiveGrant {
            holder_id: holder_id.to_owned(),
            token: FencingToken(plan.fencing_token),
            mode: plan.mode,
            depth: plan.reentrant_depth,
            expires_at_ms: plan.expires_at_ms,
            recall_pending: false,
        });
        LockAcquireResp {
            fencing_token: plan.fencing_token,
            expires_at_ms: plan.expires_at_ms,
            reentrant_depth: plan.reentrant_depth,
        }
    }

    /// Validate a lock release WITHOUT removing or decrementing the grant (for WAL-before-mutate).
    pub fn preview_release(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<u32, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let reaped = g.reap_expired(now_ms);
        if reaped > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        if let Some(gr) = g
            .grants
            .iter()
            .find(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            return Ok(gr.depth.saturating_sub(1));
        }
        Err(g.diagnose_invalid_holder(holder_id, fencing_token))
    }

    /// Apply a WAL-committed lock release and wake waiting threads.
    pub fn commit_release(&self, holder_id: &str, fencing_token: u64, remaining_depth: u32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = g
            .grants
            .iter()
            .position(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            if remaining_depth > 0 {
                g.grants[pos].depth = remaining_depth;
                return;
            }
            g.grants.swap_remove(pos);
            g.record_released(fencing_token);
            if g.waiters > 0 {
                self.cv.notify_all();
            }
            return;
        }
        if remaining_depth == 0 {
            g.expired_grants.remove(&fencing_token);
            g.record_released(fencing_token);
            if g.waiters > 0 {
                self.cv.notify_all();
            }
        }
    }

    /// Validate and plan a lease renewal WITHOUT mutating `expires_at_ms` (for WAL-before-mutate).
    pub fn preview_renew(
        &self,
        holder_id: &str,
        fencing_token: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<LockRenewPlan, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let reaped = g.reap_expired(now_ms);
        if reaped > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        let eff_ttl = if ttl_ms == 0 {
            g.default_ttl_ms
        } else {
            ttl_ms
        };
        if let Some(gr) = g
            .grants
            .iter()
            .find(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            return Ok(LockRenewPlan {
                fencing_token: gr.token.0,
                expires_at_ms: now_ms.saturating_add(eff_ttl),
                mode: gr.mode,
                depth: gr.depth,
            });
        }
        Err(g.diagnose_invalid_holder(holder_id, fencing_token))
    }

    /// Apply a WAL-committed lease renewal.
    pub fn commit_renew(&self, holder_id: &str, plan: LockRenewPlan) -> LockRenewResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(gr) = g
            .grants
            .iter_mut()
            .find(|gr| gr.holder_id == holder_id && gr.token.0 == plan.fencing_token)
        {
            gr.expires_at_ms = plan.expires_at_ms;
        } else {
            // If background reaper expired this grant while `durable_gate` was held during WAL
            // fsync, restore it so memory strictly matches the committed renewal in the WAL.
            g.expired_grants.remove(&plan.fencing_token);
            g.grants.push(ActiveGrant {
                holder_id: holder_id.to_owned(),
                token: FencingToken(plan.fencing_token),
                mode: plan.mode,
                depth: plan.depth,
                expires_at_ms: plan.expires_at_ms,
                recall_pending: false,
            });
        }
        LockRenewResp {
            fencing_token: plan.fencing_token,
            expires_at_ms: plan.expires_at_ms,
        }
    }

    /// Release (or decrement reentrant depth on `RLock`) a held lock grant.
    pub fn release(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<u32, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let reaped = g.reap_expired(now_ms);
        if let Some(pos) = g
            .grants
            .iter()
            .position(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            if g.grants[pos].depth > 1 {
                g.grants[pos].depth -= 1;
                let rem = g.grants[pos].depth;
                if reaped > 0 && g.waiters > 0 {
                    self.cv.notify_all();
                }
                return Ok(rem);
            }
            g.grants.swap_remove(pos);
            g.record_released(fencing_token);
            if g.waiters > 0 {
                self.cv.notify_all();
            }
            return Ok(0);
        }
        if reaped > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        Err(g.diagnose_invalid_holder(holder_id, fencing_token))
    }

    /// Extend the TTL lease for an active lock grant.
    pub fn renew(
        &self,
        holder_id: &str,
        fencing_token: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<LockRenewResp, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let reaped = g.reap_expired(now_ms);
        if reaped > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        let eff_ttl = if ttl_ms == 0 {
            g.default_ttl_ms
        } else {
            ttl_ms
        };
        if let Some(gr) = g
            .grants
            .iter_mut()
            .find(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            gr.expires_at_ms = now_ms.saturating_add(eff_ttl);
            return Ok(LockRenewResp {
                fencing_token: gr.token.0,
                expires_at_ms: gr.expires_at_ms,
            });
        }
        Err(g.diagnose_invalid_holder(holder_id, fencing_token))
    }

    /// Validate whether `(holder_id, fencing_token)` is currently valid, distinguishing
    /// `LockExpired`, `LockTaken`, and `LockNotHeld`.
    pub fn check(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<LockCheckResp, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let reaped = g.reap_expired(now_ms);
        if reaped > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        if let Some(gr) = g
            .grants
            .iter()
            .find(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            return Ok(LockCheckResp {
                fencing_token: gr.token.0,
                expires_at_ms: gr.expires_at_ms,
                reentrant_depth: gr.depth,
                recall_pending: gr.recall_pending,
            });
        }
        Err(g.diagnose_invalid_holder(holder_id, fencing_token))
    }

    /// Reap expired grants at `now_ms` and wake waiting threads.
    pub fn tick(&self, now_ms: u64) -> usize {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = g.reap_expired(now_ms);
        if n > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        n
    }

    /// Apply a replayed durable grant record from WAL / quorum replication.
    pub fn replay_grant(
        &self,
        holder_id: String,
        mode: LockMode,
        fencing_token: u64,
        expires_at_ms: u64,
        reentrant_depth: u32,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if fencing_token >= g.next_token {
            g.next_token = fencing_token + 1;
        }
        if let Some(existing) = g
            .grants
            .iter_mut()
            .find(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            existing.depth = reentrant_depth;
            existing.expires_at_ms = expires_at_ms;
            return;
        }
        // Any superseded exclusive/reentrant grants had expired before this grant was committed.
        if mode != LockMode::Shared {
            let superseded = std::mem::take(&mut g.grants);
            for old in superseded {
                g.record_expired(old.token.0, old.holder_id, old.expires_at_ms);
            }
        } else {
            // Evict any superseded non-Shared grants when replaying Shared on an RWLock!
            let mut i = 0;
            while i < g.grants.len() {
                if g.grants[i].mode != LockMode::Shared {
                    let old = g.grants.swap_remove(i);
                    g.record_expired(old.token.0, old.holder_id, old.expires_at_ms);
                } else {
                    i += 1;
                }
            }
        }
        g.grants.push(ActiveGrant {
            holder_id,
            token: FencingToken(fencing_token),
            mode,
            depth: reentrant_depth,
            expires_at_ms,
            recall_pending: false,
        });
    }

    /// Apply a replayed durable renew record from WAL / quorum replication.
    pub fn replay_renew(&self, holder_id: &str, fencing_token: u64, expires_at_ms: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(gr) = g
            .grants
            .iter_mut()
            .find(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            gr.expires_at_ms = expires_at_ms;
        }
    }

    /// Apply a replayed durable release record from WAL / quorum replication.
    pub fn replay_release(&self, holder_id: &str, fencing_token: u64, remaining_depth: u32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = g
            .grants
            .iter()
            .position(|gr| gr.holder_id == holder_id && gr.token.0 == fencing_token)
        {
            if remaining_depth > 0 {
                g.grants[pos].depth = remaining_depth;
            } else {
                g.grants.swap_remove(pos);
                g.record_released(fencing_token);
            }
        }
    }
}
