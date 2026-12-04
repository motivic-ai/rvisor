//! Opt-in atomic stage timestamps for `benches/rvrp.rs` long-poll wake diagnosis.
//!
//! Compiled out completely unless the `bench` Cargo feature is enabled: under default
//! features, the `mark_*` functions are `#[inline(always)]` no-ops with zero statics
//! and zero instructions emitted.

#[cfg(feature = "bench")]
mod imp {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Instant;

    static ENABLED: AtomicBool = AtomicBool::new(false);
    static EPOCH: OnceLock<Instant> = OnceLock::new();

    static APPEND_ENTER_NS: AtomicU64 = AtomicU64::new(0);
    static APPEND_NOTIFY_NS: AtomicU64 = AtomicU64::new(0);
    static FETCH_ENTER_NS: AtomicU64 = AtomicU64::new(0);
    static FETCH_PARKED_NS: AtomicU64 = AtomicU64::new(0);
    static FETCH_WOKE_NS: AtomicU64 = AtomicU64::new(0);
    static FETCH_ENCODED_NS: AtomicU64 = AtomicU64::new(0);
    static REPLY_DISPATCHED_NS: AtomicU64 = AtomicU64::new(0);

    #[inline]
    pub fn is_enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn now_ns() -> u64 {
        let epoch = *EPOCH.get_or_init(Instant::now);
        epoch.elapsed().as_nanos() as u64
    }

    pub fn set_enabled(on: bool) {
        if on {
            let _ = EPOCH.get_or_init(Instant::now);
        }
        ENABLED.store(on, Ordering::SeqCst);
    }

    pub fn reset_cycle() {
        APPEND_ENTER_NS.store(0, Ordering::Relaxed);
        APPEND_NOTIFY_NS.store(0, Ordering::Relaxed);
        FETCH_ENTER_NS.store(0, Ordering::Relaxed);
        FETCH_PARKED_NS.store(0, Ordering::Relaxed);
        FETCH_WOKE_NS.store(0, Ordering::Relaxed);
        FETCH_ENCODED_NS.store(0, Ordering::Relaxed);
        REPLY_DISPATCHED_NS.store(0, Ordering::SeqCst);
    }

    #[inline]
    pub fn mark_append_enter() {
        if is_enabled() {
            APPEND_ENTER_NS.store(now_ns(), Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn mark_append_notify() {
        if is_enabled() {
            APPEND_NOTIFY_NS.store(now_ns(), Ordering::Release);
        }
    }

    #[inline]
    pub fn mark_fetch_enter() {
        if is_enabled() {
            FETCH_ENTER_NS.store(now_ns(), Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn mark_fetch_parked() {
        if is_enabled() {
            FETCH_PARKED_NS.store(now_ns(), Ordering::Release);
        }
    }

    #[inline]
    pub fn mark_fetch_woke() {
        if is_enabled() {
            FETCH_WOKE_NS.store(now_ns(), Ordering::Release);
        }
    }

    #[inline]
    pub fn mark_fetch_encoded() {
        if is_enabled() {
            FETCH_ENCODED_NS.store(now_ns(), Ordering::Release);
        }
    }

    #[inline]
    pub fn mark_reply_dispatched() {
        if is_enabled() {
            REPLY_DISPATCHED_NS.store(now_ns(), Ordering::Release);
        }
    }

    #[inline]
    pub fn fetch_parked_ns() -> u64 {
        FETCH_PARKED_NS.load(Ordering::Acquire)
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct CycleSnapshot {
        pub append_enter_ns: u64,
        pub append_notify_ns: u64,
        pub fetch_enter_ns: u64,
        pub fetch_parked_ns: u64,
        pub fetch_woke_ns: u64,
        pub fetch_encoded_ns: u64,
        pub reply_dispatched_ns: u64,
    }

    pub fn snapshot() -> CycleSnapshot {
        CycleSnapshot {
            append_enter_ns: APPEND_ENTER_NS.load(Ordering::Acquire),
            append_notify_ns: APPEND_NOTIFY_NS.load(Ordering::Acquire),
            fetch_enter_ns: FETCH_ENTER_NS.load(Ordering::Acquire),
            fetch_parked_ns: FETCH_PARKED_NS.load(Ordering::Acquire),
            fetch_woke_ns: FETCH_WOKE_NS.load(Ordering::Acquire),
            fetch_encoded_ns: FETCH_ENCODED_NS.load(Ordering::Acquire),
            reply_dispatched_ns: REPLY_DISPATCHED_NS.load(Ordering::Acquire),
        }
    }
}

#[cfg(feature = "bench")]
pub use imp::*;

#[cfg(not(feature = "bench"))]
#[inline(always)]
pub(crate) fn mark_append_enter() {}

#[cfg(not(feature = "bench"))]
#[inline(always)]
pub(crate) fn mark_append_notify() {}

#[cfg(not(feature = "bench"))]
#[inline(always)]
pub(crate) fn mark_fetch_enter() {}

#[cfg(not(feature = "bench"))]
#[inline(always)]
pub(crate) fn mark_fetch_parked() {}

#[cfg(not(feature = "bench"))]
#[inline(always)]
pub(crate) fn mark_fetch_woke() {}

#[cfg(not(feature = "bench"))]
#[inline(always)]
pub(crate) fn mark_fetch_encoded() {}

#[cfg(not(feature = "bench"))]
#[inline(always)]
pub(crate) fn mark_reply_dispatched() {}
