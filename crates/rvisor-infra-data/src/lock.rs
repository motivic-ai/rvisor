//! Distributed `Lock`, `RLock`, and `RWLock` primitives with TTL leases, strictly monotonic
//! [`FencingToken`]s, blocking `Condvar` wait, and exact `LockExpired` / `LockTaken` /
//! `LockNotHeld` diagnostics.
//!
//! Core lease state transitions, fencing token monotonicity, TTL expiry, `check()` classification,
//! and canonical snapshot/replay are backed directly by [`rvisor_lease::LeaseEngine`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_lease::{
    AcquireOutcome, FencingToken, LeaseCheckError, LeaseCommand, LeaseConfig, LeaseEngine,
    LeaseError, LeaseEvent, LeaseMode, MAX_KEY_LEN,
};
use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::proto::{
    BinWriter, LockAcquireResp, LockCheckResp, LockMode, LockRenewResp, ObjectKind,
};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::util::Clock;

/// Default lock lease TTL when caller specifies `0` (30 seconds).
pub const DEFAULT_LOCK_TTL_MS: u64 = 30_000;

/// Single fixed resource key used inside each per-object [`LeaseEngine`].
const LOCK_RESOURCE: &str = "lock";

/// Why an acquire found the lock closed: `Draining` when the server is shutting down,
/// `Cancelled` when the lock itself went away (deleted, reaped, replaced by a snapshot).
fn closed_error(shutdown: &AtomicBool) -> DataError {
    if shutdown.load(Ordering::Relaxed) {
        DataError::Draining("server is shutting down".into())
    } else {
        DataError::Cancelled("lock closed during acquire wait".into())
    }
}

/// Sentinel holder identifier used exclusively for non-mutating contention probes.
const PROBE_HOLDER: &str = "__probe__";

/// Planned lock acquisition validated without mutating [`LeaseEngine`] (for WAL-before-mutate).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockAcquirePlan {
    pub mode: LockMode,
    pub ttl_ms: u64,
    pub now_ms: u64,
}

/// Planned lock lease renewal validated without mutating [`LeaseEngine`] (for WAL-before-mutate).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockRenewPlan {
    pub fencing_token: u64,
    pub ttl_ms: u64,
    pub now_ms: u64,
}

/// RAII guard suppressing background reaper ticks on a [`LockObject`] while a WAL-before-mutate
/// commit is in flight so in-memory state stays strictly synchronized with the committed WAL.
pub struct LockCommitGuard<'a> {
    lock: &'a LockObject,
}

impl Drop for LockCommitGuard<'_> {
    fn drop(&mut self) {
        let mut g = self.lock.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.commit_in_flight = false;
    }
}

#[inline]
const fn to_lease_mode(mode: LockMode) -> LeaseMode {
    match mode {
        LockMode::Exclusive => LeaseMode::Exclusive,
        LockMode::Reentrant => LeaseMode::Reentrant,
        LockMode::Shared => LeaseMode::Shared,
    }
}

fn map_lease_error(err: LeaseError) -> DataError {
    match err {
        LeaseError::TokenExhausted => DataError::InternalError(err.to_string()),
        other => DataError::InvalidArgument(other.to_string()),
    }
}

fn map_check_error(err: LeaseCheckError, holder_id: &str, fencing_token: u64) -> DataError {
    match err {
        LeaseCheckError::Expired {
            expired_at_ms,
            last_token,
        } => DataError::LockExpired {
            expired_at_ms,
            last_token: last_token.0,
            msg: format!("lock token {fencing_token} for '{holder_id}' expired at {expired_at_ms}"),
        },
        LeaseCheckError::Taken {
            current_token,
            current_holder,
        } => DataError::LockTaken {
            current_token: current_token.0,
            current_holder: current_holder.clone(),
            msg: format!(
                "lock token {fencing_token} superseded by '{current_holder}' (token {})",
                current_token.0
            ),
        },
        LeaseCheckError::NotHeld => DataError::LockNotHeld(format!(
            "holder '{holder_id}' does not hold token {fencing_token}"
        )),
    }
}

fn format_contended_msg(kind: ObjectKind, holders: &[String]) -> String {
    match holders.first() {
        Some(h) => match kind {
            ObjectKind::RLock => format!("RLock held by '{h}'"),
            ObjectKind::RWLock => format!("RWLock held by '{h}'"),
            _ => format!("lock held by '{h}'"),
        },
        None => "lock contended".into(),
    }
}

fn validate_holder(holder_id: &str) -> Result<(), DataError> {
    if holder_id.is_empty() {
        return Err(DataError::InvalidArgument(
            "holder_id cannot be empty".into(),
        ));
    }
    if holder_id.len() > MAX_KEY_LEN {
        return Err(DataError::InvalidArgument(format!(
            "holder_id length {} exceeds max {MAX_KEY_LEN}",
            holder_id.len()
        )));
    }
    Ok(())
}

/// Self-contained state machine for a single `Lock`, `RLock`, or `RWLock` backed by [`LeaseEngine`].
struct LockEngineState {
    kind: ObjectKind,
    engine: LeaseEngine,
    exclusive_waiters: usize,
    waiters: usize,
    closed: bool,
    commit_in_flight: bool,
}

impl LockEngineState {
    fn new(kind: ObjectKind, default_ttl_ms: u64) -> Self {
        let eff_default = if default_ttl_ms == 0 {
            DEFAULT_LOCK_TTL_MS
        } else {
            default_ttl_ms
        };
        let config = LeaseConfig {
            default_ttl_ms: eff_default,
            max_ttl_ms: 0, // No upper TTL clamp for data service locks.
            recall_silence_ms: 5_000,
            leader_grace_ms: 0,
            max_reentrant_depth: u32::MAX,
        };
        Self {
            kind,
            engine: LeaseEngine::new(config),
            exclusive_waiters: 0,
            waiters: 0,
            closed: false,
            commit_in_flight: false,
        }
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

    #[inline]
    fn resolve_ttl(&self, ttl_ms: u64) -> u64 {
        if ttl_ms == 0 {
            self.engine.config().default_ttl_ms
        } else {
            ttl_ms
        }
    }

    fn reap_expired(&mut self, now_ms: u64) -> usize {
        if self.engine.active_lease_count() == 0 {
            return 0;
        }
        self.engine.tick(now_ms).len()
    }

    /// Inspect currently contending active holders WITHOUT mutating active grants or fencing
    /// tokens. Returns `None` iff no active non-expired lease exists at `now_ms`.
    fn probe_active_contention(&mut self, now_ms: u64) -> Option<(FencingToken, u64, Vec<String>)> {
        if self.engine.active_lease_count() == 0 {
            return None;
        }
        self.engine.tick(now_ms);
        if self.engine.active_lease_count() == 0 {
            return None;
        }
        // With at least one non-expired active lease at `now_ms`, an `Exclusive` acquire is
        // guaranteed by `LeaseEngine` to return `AcquireOutcome::Contended` without mutating state.
        match self
            .engine
            .acquire(LOCK_RESOURCE, PROBE_HOLDER, LeaseMode::Exclusive, 1, now_ms)
        {
            Ok(AcquireOutcome::Contended {
                current_token,
                expires_at_ms,
                holders,
            }) => Some((current_token, expires_at_ms, holders)),
            other => {
                debug_assert!(
                    false,
                    "Exclusive probe with active_lease_count > 0 must contend, got {other:?}"
                );
                None
            }
        }
    }

    fn next_expiry_ms(&mut self, now_ms: u64) -> Option<u64> {
        self.probe_active_contention(now_ms)
            .map(|(_, expires_at_ms, _)| expires_at_ms)
    }

    /// Try to acquire immediately at `now_ms` directly against [`LeaseEngine`].
    fn try_acquire(
        &mut self,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        now_ms: u64,
        allow_shared_behind_writer: bool,
    ) -> Result<LockAcquireResp, DataError> {
        validate_holder(holder_id)?;
        let eff_ttl = self.resolve_ttl(ttl_ms);

        // Writer-priority check for RWLock Shared acquisitions.
        if mode == LockMode::Shared && !allow_shared_behind_writer && self.exclusive_waiters > 0 {
            let (tok, exp) = self
                .probe_active_contention(now_ms)
                .map_or((0, now_ms), |(t, e, _)| (t.0, e));
            return Err(DataError::LockContended {
                current_token: tok,
                expires_at_ms: exp,
                msg: "RWLock has a pending exclusive writer".into(),
            });
        }

        match self
            .engine
            .acquire(
                LOCK_RESOURCE,
                holder_id,
                to_lease_mode(mode),
                eff_ttl,
                now_ms,
            )
            .map_err(map_lease_error)?
        {
            AcquireOutcome::Granted(grant) => Ok(LockAcquireResp {
                fencing_token: grant.fencing_token.0,
                expires_at_ms: grant.expires_at_ms,
                reentrant_depth: grant.reentrant_depth,
            }),
            AcquireOutcome::Contended {
                current_token,
                expires_at_ms,
                holders,
            } => Err(DataError::LockContended {
                current_token: current_token.0,
                expires_at_ms,
                msg: format_contended_msg(self.kind, &holders),
            }),
        }
    }

    /// Validate whether `holder_id` can acquire `mode` at `now_ms` WITHOUT mutating active grants
    /// or advancing the fencing token counter.
    fn plan_acquire(
        &mut self,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<LockAcquirePlan, DataError> {
        validate_holder(holder_id)?;
        let eff_ttl = self.resolve_ttl(ttl_ms);

        // Fast path: no active lease -> guaranteed to succeed without probing or mutating!
        let active = self.probe_active_contention(now_ms);
        let Some((current_token, expires_at_ms, holders)) = active else {
            if mode == LockMode::Shared && self.exclusive_waiters > 0 {
                return Err(DataError::LockContended {
                    current_token: 0,
                    expires_at_ms: now_ms,
                    msg: "RWLock has a pending exclusive writer".into(),
                });
            }
            return Ok(LockAcquirePlan {
                mode,
                ttl_ms: eff_ttl,
                now_ms,
            });
        };

        match mode {
            LockMode::Exclusive => Err(DataError::LockContended {
                current_token: current_token.0,
                expires_at_ms,
                msg: format_contended_msg(self.kind, &holders),
            }),
            LockMode::Reentrant => {
                if holders.len() == 1
                    && holders[0] == holder_id
                    && let Ok(chk) =
                        self.engine
                            .check(LOCK_RESOURCE, holder_id, current_token, now_ms)
                    && chk.grant.mode == LeaseMode::Reentrant
                {
                    let max_depth = self.engine.config().max_reentrant_depth;
                    if chk.grant.reentrant_depth >= max_depth
                        || chk.grant.reentrant_depth == u32::MAX
                    {
                        return Err(map_lease_error(LeaseError::MaxReentrantDepthExceeded {
                            max: max_depth,
                        }));
                    }
                    return Ok(LockAcquirePlan {
                        mode,
                        ttl_ms: eff_ttl,
                        now_ms,
                    });
                }
                Err(DataError::LockContended {
                    current_token: current_token.0,
                    expires_at_ms,
                    msg: format_contended_msg(self.kind, &holders),
                })
            }
            LockMode::Shared => {
                // Determine whether current active grant(s) are Shared or Exclusive.
                let currently_shared = if holders.len() > 1 {
                    true
                } else {
                    holders.first().is_some_and(|h| {
                        self.engine
                            .check(LOCK_RESOURCE, h, current_token, now_ms)
                            .is_ok_and(|chk| chk.grant.mode == LeaseMode::Shared)
                    })
                };
                if !currently_shared {
                    return Err(DataError::LockContended {
                        current_token: current_token.0,
                        expires_at_ms,
                        msg: format_contended_msg(self.kind, &holders),
                    });
                }
                if self.exclusive_waiters > 0 {
                    return Err(DataError::LockContended {
                        current_token: current_token.0,
                        expires_at_ms,
                        msg: "RWLock has a pending exclusive writer".into(),
                    });
                }
                Ok(LockAcquirePlan {
                    mode,
                    ttl_ms: eff_ttl,
                    now_ms,
                })
            }
        }
    }
}

/// Thread-safe distributed lock (`Lock`, `RLock`, or `RWLock`) with TTL leases and blocking wait,
/// backed directly by [`rvisor_lease::LeaseEngine`].
pub struct LockObject {
    inner: Mutex<LockEngineState>,
    cv: Condvar,
}

impl std::fmt::Debug for LockObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LockObject")
            .field("kind", &g.kind)
            .field("active_leases", &g.engine.active_lease_count())
            .field("leader_term", &g.engine.leader_term())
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

    pub fn kind(&self) -> ObjectKind {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).kind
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

    /// Callers parked in [`Self::acquire`] or [`Self::wait_until_retryable`].
    pub fn waiters(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).waiters
    }

    /// Suppress background reaper ticks while a WAL-before-mutate commit is in flight.
    pub fn begin_commit_guard(&self) -> LockCommitGuard<'_> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.commit_in_flight = true;
        LockCommitGuard { lock: self }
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
        validate_holder(holder_id)?;
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let resolved_mode = g.validate_mode(mode)?;

        // Fast try before registering waiter counters.
        let now_ms = clock.now_unix_ms();
        let first = g.try_acquire(holder_id, resolved_mode, ttl_ms, now_ms, false);
        let (mut last_contended, dl) = match (first, deadline) {
            (Ok(resp), _) => return Ok(resp),
            (Err(err @ DataError::LockContended { .. }), Some(dl)) => (err, dl),
            (Err(err), _) => return Err(err),
        };

        let is_excl = resolved_mode == LockMode::Exclusive;
        g.waiters += 1;
        if is_excl {
            g.exclusive_waiters += 1;
        }

        let result = loop {
            if g.closed || shutdown.load(Ordering::Relaxed) {
                break Err(closed_error(shutdown));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(DataError::Cancelled("lock acquire cancelled".into()));
            }
            let now_inst = Instant::now();
            if now_inst >= dl {
                break Err(last_contended);
            }
            let mut wait_dur = dl.saturating_duration_since(now_inst);
            let now_ms = clock.now_unix_ms();
            if let Some(next_exp) = g.next_expiry_ms(now_ms) {
                let until_exp = Duration::from_millis(next_exp.saturating_sub(now_ms).max(1));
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
                break Err(closed_error(shutdown));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(DataError::Cancelled("lock acquire cancelled".into()));
            }
            let now_ms = clock.now_unix_ms();
            match g.try_acquire(holder_id, resolved_mode, ttl_ms, now_ms, false) {
                Ok(resp) => break Ok(resp),
                Err(err @ DataError::LockContended { .. }) => last_contended = err,
                Err(err) => break Err(err),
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

    /// Validate and plan a lock acquisition WITHOUT mutating active grants or fencing tokens
    /// (caller holds per-object `durable_gate` + [`LockCommitGuard`], commits WAL first, then calls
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
        validate_holder(holder_id)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || shutdown.load(Ordering::Relaxed) {
            return Err(closed_error(shutdown));
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(DataError::Cancelled("lock acquire cancelled".into()));
        }
        let resolved_mode = g.validate_mode(mode)?;
        g.plan_acquire(holder_id, resolved_mode, ttl_ms, now_ms)
    }

    /// Wait until the lock becomes potentially acquirable (or closed/shutdown/cancelled/contended)
    /// WITHOUT mutating active grants (caller does NOT hold `durable_gate` while waiting).
    #[allow(clippy::too_many_arguments)]
    pub fn wait_until_retryable(
        &self,
        holder_id: &str,
        mode: LockMode,
        deadline: Instant,
        mut last_contended: DataError,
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
                break Err(closed_error(shutdown));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break Err(DataError::Cancelled("lock acquire cancelled".into()));
            }
            let now_ms = clock.now_unix_ms();
            if !g.commit_in_flight {
                match g.plan_acquire(holder_id, resolved_mode, 0, now_ms) {
                    Ok(_) => break Ok(()),
                    Err(err @ DataError::LockContended { .. }) => last_contended = err,
                    Err(err) => break Err(err),
                }
            }
            let now_inst = Instant::now();
            if now_inst >= deadline {
                break Err(last_contended);
            }
            let mut wait_dur = deadline.saturating_duration_since(now_inst);
            if !g.commit_in_flight
                && let Some(next_exp) = g.next_expiry_ms(now_ms)
            {
                let until_exp = Duration::from_millis(next_exp.saturating_sub(now_ms).max(1));
                if until_exp < wait_dur {
                    wait_dur = until_exp;
                }
            } else if g.commit_in_flight {
                wait_dur = wait_dur.min(Duration::from_millis(5));
            }
            let (next_g, _) = self
                .cv
                .wait_timeout(g, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
            // Check closed, shutdown, and cancel IMMEDIATELY after wakeup before returning retryable!
            if g.closed || shutdown.load(Ordering::Relaxed) {
                break Err(closed_error(shutdown));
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

    /// Apply a WAL-committed [`LockAcquirePlan`] directly to [`LeaseEngine`].
    pub fn commit_acquire(
        &self,
        holder_id: &str,
        plan: LockAcquirePlan,
    ) -> Result<LockAcquireResp, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let resolved_mode = g.validate_mode(plan.mode)?;
        // `allow_shared_behind_writer = true` because this grant was already committed to the WAL.
        g.try_acquire(holder_id, resolved_mode, plan.ttl_ms, plan.now_ms, true)
    }

    /// Validate a lock release WITHOUT removing or decrementing the grant (for WAL-before-mutate).
    pub fn preview_release(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<u32, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.commit_in_flight && g.reap_expired(now_ms) > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        match g.engine.check(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(fencing_token),
            now_ms,
        ) {
            Ok(chk) => Ok(chk.grant.reentrant_depth.saturating_sub(1)),
            Err(err) => Err(map_check_error(err, holder_id, fencing_token)),
        }
    }

    /// Apply a WAL-committed lock release directly to [`LeaseEngine`] and wake waiting threads.
    pub fn commit_release(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<u32, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match g.engine.release(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(fencing_token),
            now_ms,
        ) {
            Ok(out) => {
                if out.fully_released && g.waiters > 0 {
                    self.cv.notify_all();
                }
                Ok(out.remaining_depth)
            }
            Err(err) => Err(map_check_error(err, holder_id, fencing_token)),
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
        if !g.commit_in_flight && g.reap_expired(now_ms) > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        let eff_ttl = g.resolve_ttl(ttl_ms);
        match g.engine.check(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(fencing_token),
            now_ms,
        ) {
            Ok(_) => Ok(LockRenewPlan {
                fencing_token,
                ttl_ms: eff_ttl,
                now_ms,
            }),
            Err(err) => Err(map_check_error(err, holder_id, fencing_token)),
        }
    }

    /// Apply a WAL-committed lease renewal directly to [`LeaseEngine`].
    pub fn commit_renew(
        &self,
        holder_id: &str,
        plan: LockRenewPlan,
    ) -> Result<LockRenewResp, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match g.engine.renew(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(plan.fencing_token),
            plan.ttl_ms,
            plan.now_ms,
        ) {
            Ok(grant) => Ok(LockRenewResp {
                fencing_token: grant.fencing_token.0,
                expires_at_ms: grant.expires_at_ms,
            }),
            Err(err) => Err(map_check_error(err, holder_id, plan.fencing_token)),
        }
    }

    /// Release (or decrement reentrant depth on `RLock`) a held lock grant directly.
    pub fn release(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<u32, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let reaped = g.reap_expired(now_ms);
        match g.engine.release(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(fencing_token),
            now_ms,
        ) {
            Ok(out) => {
                if (out.fully_released || reaped > 0) && g.waiters > 0 {
                    self.cv.notify_all();
                }
                Ok(out.remaining_depth)
            }
            Err(err) => {
                if reaped > 0 && g.waiters > 0 {
                    self.cv.notify_all();
                }
                Err(map_check_error(err, holder_id, fencing_token))
            }
        }
    }

    /// Extend the TTL lease for an active lock grant directly.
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
        let eff_ttl = g.resolve_ttl(ttl_ms);
        match g.engine.renew(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(fencing_token),
            eff_ttl,
            now_ms,
        ) {
            Ok(grant) => Ok(LockRenewResp {
                fencing_token: grant.fencing_token.0,
                expires_at_ms: grant.expires_at_ms,
            }),
            Err(err) => Err(map_check_error(err, holder_id, fencing_token)),
        }
    }

    /// Validate whether `(holder_id, fencing_token)` is currently valid, distinguishing
    /// `LockExpired`, `LockTaken`, and `LockNotHeld` via [`LeaseEngine::check`].
    pub fn check(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<LockCheckResp, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.waiters > 0 && !g.commit_in_flight && g.reap_expired(now_ms) > 0 {
            self.cv.notify_all();
        }
        match g.engine.check(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(fencing_token),
            now_ms,
        ) {
            Ok(chk) => Ok(LockCheckResp {
                fencing_token: chk.grant.fencing_token.0,
                expires_at_ms: chk.grant.expires_at_ms,
                reentrant_depth: chk.grant.reentrant_depth,
                recall_pending: chk.recall_pending,
            }),
            Err(err) => Err(map_check_error(err, holder_id, fencing_token)),
        }
    }

    /// Reap expired grants at `now_ms` via [`LeaseEngine::tick`] and wake waiting threads.
    pub fn tick(&self, now_ms: u64) -> usize {
        self.tick_and_check(now_ms).0
    }

    /// Reap expired grants at `now_ms`, returning `(reaped, still_needs_tick)` under one mutex
    /// acquisition. Stays registered while `commit_in_flight` is set so a concurrent WAL commit
    /// cannot lose registration.
    pub fn tick_and_check(&self, now_ms: u64) -> (usize, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.commit_in_flight {
            return (0, true);
        }
        let n = g.reap_expired(now_ms);
        if n > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        (n, g.engine.active_lease_count() > 0)
    }

    /// Returns `true` if this lock has active TTL leases or an in-flight WAL commit.
    pub fn needs_tick(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.commit_in_flight || g.engine.active_lease_count() > 0
    }

    /// Apply a deterministic [`LeaseCommand`] directly onto the backing [`LeaseEngine`].
    pub fn apply_lease_command(&self, cmd: LeaseCommand) -> LeaseEvent {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ev = g.engine.apply(cmd);
        let should_wake = match &ev {
            LeaseEvent::Release(Ok(out)) => out.fully_released,
            LeaseEvent::Ticked(revoked) => !revoked.is_empty(),
            _ => false,
        };
        if should_wake && g.waiters > 0 {
            self.cv.notify_all();
        }
        ev
    }

    /// Record a consensus leader change on the backing [`LeaseEngine`].
    pub fn on_leader_change(&self, new_term: LeaderTerm, now_ms: u64) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.engine.on_leader_change(new_term, now_ms)
    }

    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        128usize.saturating_add(g.engine.active_lease_count().saturating_mul(96))
    }

    /// Capture a point-in-time frozen snapshot of the backing [`LeaseEngine`].
    pub fn capture_snapshot(&self) -> Result<FrozenLock, DataError> {
        let lease_bytes = self.encode_snapshot()?;
        Ok(FrozenLock { lease_bytes })
    }

    /// Encode a canonical deterministic binary snapshot directly from [`LeaseEngine::encode_snapshot`].
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, DataError> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.engine.encode_snapshot().map_err(DataError::from)
    }

    /// Restore the backing [`LeaseEngine`] from a snapshot produced by [`Self::encode_snapshot`].
    pub fn restore_snapshot(&self, bytes: &[u8]) -> Result<(), DataError> {
        let decoded = LeaseEngine::decode_snapshot(bytes).map_err(DataError::from)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.engine = decoded;
        if g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(())
    }

    /// Apply a replayed durable grant record from WAL / Raft directly into [`LeaseEngine`].
    pub fn replay_grant(
        &self,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<LockAcquireResp, DataError> {
        self.commit_acquire(
            holder_id,
            LockAcquirePlan {
                mode,
                ttl_ms,
                now_ms,
            },
        )
    }

    /// Apply a replayed durable renew record from WAL / Raft directly into [`LeaseEngine`].
    pub fn replay_renew(
        &self,
        holder_id: &str,
        fencing_token: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<LockRenewResp, DataError> {
        self.commit_renew(
            holder_id,
            LockRenewPlan {
                fencing_token,
                ttl_ms,
                now_ms,
            },
        )
    }

    /// Apply a replayed durable release record from WAL / Raft directly into [`LeaseEngine`].
    pub fn replay_release(
        &self,
        holder_id: &str,
        fencing_token: u64,
        now_ms: u64,
    ) -> Result<u32, DataError> {
        self.commit_release(holder_id, fencing_token, now_ms)
    }

    /// Force-release all active leases held by `(holder_id, fencing_token)` (used when an owning
    /// session is closed, expires, or is revoked by a higher placement epoch), preserving strict
    /// fencing-token monotonicity and waking any blocked waiters.
    pub fn force_release_holder(&self, holder_id: &str, fencing_token: u64, now_ms: u64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut released_any = false;
        while let Ok(outcome) = g.engine.release(
            LOCK_RESOURCE,
            holder_id,
            FencingToken(fencing_token),
            now_ms,
        ) {
            released_any = true;
            if outcome.fully_released {
                break;
            }
        }
        if released_any && g.waiters > 0 {
            self.cv.notify_all();
        }
        released_any
    }
}

/// Point-in-time frozen snapshot of a [`LockObject`].
pub struct FrozenLock {
    lease_bytes: Vec<u8>,
}

impl FrozenLock {
    /// Exact serialized byte length of this frozen lock snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.lease_bytes.len()
    }

    /// Encode this frozen lock into the canonical `RVDS` v3 lock body format.
    pub fn encode(self, w: &mut BinWriter) {
        w.write_raw(&self.lease_bytes);
    }
}
