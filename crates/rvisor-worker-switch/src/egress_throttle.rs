#![forbid(unsafe_code)]

//! Lock-free per-sandbox external egress bandwidth token-bucket throttling.
//!
//! Designed for the `rvisor-worker-switch` external egress dataplane:
//! - **Zero regression when uncapped** (`bits_per_sec == 0`): a single relaxed atomic load and
//!   branch fast path with zero atomic writes, zero CAS loops, and zero clock arithmetic.
//! - **Exact millibit integer accounting**: `1 bit = 1_000 millibits`, `1 byte = 8_000 millibits`.
//!   Over millisecond monotonic timestamps, `elapsed_ms * bits_per_sec` yields exact millibits
//!   with zero division and zero rounding drift, while `u64::MAX / 8_000` provides ~2.3 PB of
//!   burst headroom.
//! - **Lock-free runtime updates and telemetry**: callers can update limits dynamically via
//!   [`crate::Switch::set_egress_bandwidth_limit`] or [`EgressBandwidthHandle::set_limit`] and
//!   read counters via [`EgressBandwidthHandle::stats`] without acquiring any switch mutex.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, fence};

use rvisor_protocol::JobId;

const MILLIBITS_PER_BYTE: u64 = 8_000;

/// Per-sandbox external egress bandwidth cap configuration.
///
/// A `bits_per_sec` value of `0` disables throttling ([`Self::UNLIMITED`]).
/// When capped (`bits_per_sec > 0`), `burst_bytes == 0` defaults to 100 ms of sustained
/// throughput floored at [`Self::DEFAULT_MIN_BURST_BYTES`] (64 KiB) so at least one
/// maximum-size TCP GSO frame can always pass.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EgressBandwidthLimit {
    /// Sustained external egress rate cap in bits per second (`0` = unlimited / uncapped).
    pub bits_per_sec: u64,
    /// Maximum burst size in bytes (`0` when capped uses `max(bits_per_sec / 8 / 10, 65_536)`).
    ///
    /// Note: at millisecond refill granularity, an explicit non-zero burst smaller than one
    /// millisecond of sustained traffic (`bits_per_sec / 8_000`) clamps each 1 ms refill to
    /// `burst_bytes`; leave `0` (100 ms default) or set `>= bits_per_sec / 8_000` for full
    /// sustained pacing at multi-Gbps rates.
    pub burst_bytes: u64,
}

impl EgressBandwidthLimit {
    /// Uncapped external egress bandwidth (`bits_per_sec == 0`).
    pub const UNLIMITED: Self = Self {
        bits_per_sec: 0,
        burst_bytes: 0,
    };

    /// Minimum default burst (64 KiB) when `burst_bytes == 0` on a capped limit, ensuring a
    /// full 64 KiB TCP GSO frame can pass.
    pub const DEFAULT_MIN_BURST_BYTES: u64 = 65_536;

    /// Construct a limit from an explicit bits-per-second cap and burst size in bytes.
    #[inline]
    pub const fn from_bps(bits_per_sec: u64, burst_bytes: u64) -> Self {
        Self {
            bits_per_sec,
            burst_bytes,
        }
    }

    /// Construct a limit from megabits per second (decimal `1_000_000` bps) and burst bytes.
    #[inline]
    pub const fn from_mbps(mbps: u64, burst_bytes: u64) -> Self {
        Self {
            bits_per_sec: mbps.saturating_mul(1_000_000),
            burst_bytes,
        }
    }

    /// Construct a limit from gigabits per second (decimal `1_000_000_000` bps) and burst bytes.
    #[inline]
    pub const fn from_gbps(gbps: u64, burst_bytes: u64) -> Self {
        Self {
            bits_per_sec: gbps.saturating_mul(1_000_000_000),
            burst_bytes,
        }
    }

    /// Construct a proportional egress bandwidth share `units / max_units` of `host_bits_per_sec`
    /// (for example, proportional MIG GPU-slice sharing `k / max_mig_units`).
    ///
    /// Edge cases:
    /// - If `host_bits_per_sec == 0` or `units == 0`, returns [`Self::UNLIMITED`] (since `0`
    ///   represents an uncapped limit).
    /// - If `max_units == 0` or `units >= max_units`, returns `Self::from_bps(host_bits_per_sec, burst_bytes)`.
    /// - Otherwise computes `((host_bits_per_sec as u128 * units as u128) / max_units as u128)`
    ///   clamped to at least `1` bps so a positive share never silently becomes uncapped.
    #[inline]
    pub const fn proportional_share(
        host_bits_per_sec: u64,
        units: u32,
        max_units: u32,
        burst_bytes: u64,
    ) -> Self {
        if host_bits_per_sec == 0 || units == 0 {
            return Self::UNLIMITED;
        }
        if max_units == 0 || units >= max_units {
            return Self::from_bps(host_bits_per_sec, burst_bytes);
        }
        let scaled = (host_bits_per_sec as u128 * units as u128) / (max_units as u128);
        let bps = if scaled == 0 { 1 } else { scaled as u64 };
        Self::from_bps(bps, burst_bytes)
    }

    /// Returns `true` if this limit enforces an external egress bandwidth cap.
    #[inline]
    pub const fn is_capped(&self) -> bool {
        self.bits_per_sec > 0
    }

    /// Effective burst capacity in bytes.
    ///
    /// Returns `0` when uncapped; otherwise returns `burst_bytes` if non-zero, or
    /// `max(bits_per_sec / 8 / 10, DEFAULT_MIN_BURST_BYTES)`.
    #[inline]
    pub const fn effective_burst_bytes(&self) -> u64 {
        if self.bits_per_sec == 0 {
            0
        } else if self.burst_bytes > 0 {
            self.burst_bytes
        } else {
            let tenth_sec = self.bits_per_sec / 8 / 10;
            if tenth_sec > Self::DEFAULT_MIN_BURST_BYTES {
                tenth_sec
            } else {
                Self::DEFAULT_MIN_BURST_BYTES
            }
        }
    }
}

/// Point-in-time telemetry snapshot for a sandbox's external egress bandwidth bucket.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EgressBandwidthStats {
    pub limit: EgressBandwidthLimit,
    pub passed_frames: u64,
    pub passed_bytes: u64,
    pub throttled_frames: u64,
    pub throttled_bytes: u64,
}

/// Lock-free fixed-point (millibit) token bucket for per-sandbox external egress bandwidth.
///
/// Internal token accounting uses millibits (`1 bit = 1_000 millibits`, `1 byte = 8_000 millibits`),
/// so refilling over `elapsed_ms` milliseconds adds `elapsed_ms * bits_per_sec` millibits with
/// exact integer arithmetic and zero division.
#[derive(Debug)]
pub struct EgressBandwidthBucket {
    bits_per_sec: AtomicU64,
    burst_bytes_cfg: AtomicU64,
    burst_millibits: AtomicU64,
    tokens_millibits: AtomicU64,
    last_refill_ms: AtomicU64,
    passed_frames: AtomicU64,
    passed_bytes: AtomicU64,
    throttled_frames: AtomicU64,
    throttled_bytes: AtomicU64,
}

impl EgressBandwidthBucket {
    /// Create a new bucket initialized with a full burst at monotonic timestamp `now_ms`.
    pub fn new(limit: EgressBandwidthLimit, now_ms: u64) -> Self {
        let burst_mb = limit
            .effective_burst_bytes()
            .saturating_mul(MILLIBITS_PER_BYTE);
        Self {
            bits_per_sec: AtomicU64::new(limit.bits_per_sec),
            burst_bytes_cfg: AtomicU64::new(limit.burst_bytes),
            burst_millibits: AtomicU64::new(burst_mb),
            tokens_millibits: AtomicU64::new(burst_mb),
            last_refill_ms: AtomicU64::new(now_ms),
            passed_frames: AtomicU64::new(0),
            passed_bytes: AtomicU64::new(0),
            throttled_frames: AtomicU64::new(0),
            throttled_bytes: AtomicU64::new(0),
        }
    }

    /// Returns `true` if a bandwidth cap is currently active (`bits_per_sec > 0`).
    #[inline]
    pub fn is_capped(&self) -> bool {
        self.bits_per_sec.load(Ordering::Relaxed) > 0
    }

    /// Attempt to consume `bytes` from this bucket at monotonic timestamp `now_ms`.
    ///
    /// When uncapped (`bits_per_sec == 0`), returns `true` immediately after a single relaxed
    /// atomic load without touching any other atomics or performing clock arithmetic.
    #[inline]
    pub fn try_consume(&self, bytes: u64, now_ms: u64) -> bool {
        let bps = self.bits_per_sec.load(Ordering::Relaxed);
        if bps == 0 {
            return true;
        }
        // Pairs with `bits_per_sec.store(..., Ordering::Release)` in `set_limit` so weakly
        // ordered architectures (e.g. ARM64) observe initialized `burst_millibits`,
        // `tokens_millibits`, and `last_refill_ms` once a cap is published, while keeping the
        // uncapped fast path barrier-free.
        fence(Ordering::Acquire);

        if bytes == 0 {
            self.passed_frames.fetch_add(1, Ordering::Relaxed);
            return true;
        }

        // Lock-free millisecond refill (at most one winning CAS per millisecond).
        let last = self.last_refill_ms.load(Ordering::Acquire);
        if now_ms > last
            && self
                .last_refill_ms
                .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let added = (now_ms - last).saturating_mul(bps);
            let cap = self.burst_millibits.load(Ordering::Acquire);
            let mut cur = self.tokens_millibits.load(Ordering::Relaxed);
            loop {
                let next = cur.saturating_add(added).min(cap);
                match self.tokens_millibits.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        }

        // Lock-free atomic token debit.
        let cost = bytes.saturating_mul(MILLIBITS_PER_BYTE);
        let mut cur = self.tokens_millibits.load(Ordering::Relaxed);
        loop {
            if cur < cost {
                self.throttled_frames.fetch_add(1, Ordering::Relaxed);
                self.throttled_bytes.fetch_add(bytes, Ordering::Relaxed);
                return false;
            }
            match self.tokens_millibits.compare_exchange_weak(
                cur,
                cur - cost,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.passed_frames.fetch_add(1, Ordering::Relaxed);
                    self.passed_bytes.fetch_add(bytes, Ordering::Relaxed);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Dynamically update the bandwidth limit at monotonic timestamp `now_ms`.
    ///
    /// - Transitioning from uncapped to capped initializes tokens to the new full burst.
    /// - Updating an already-capped bucket clamps existing tokens to the new burst ceiling so
    ///   tightening a cap takes effect immediately without granting a free extra burst.
    /// - Setting [`EgressBandwidthLimit::UNLIMITED`] lifts the cap immediately.
    pub fn set_limit(&self, limit: EgressBandwidthLimit, now_ms: u64) {
        let was_capped = self.bits_per_sec.load(Ordering::Acquire) > 0;
        let new_burst_mb = limit
            .effective_burst_bytes()
            .saturating_mul(MILLIBITS_PER_BYTE);

        if !limit.is_capped() {
            // Publish `bits_per_sec == 0` BEFORE clearing burst/token metadata so concurrent
            // `try_consume` callers that still observe the old non-zero rate never see a zeroed
            // `burst_millibits`.
            self.bits_per_sec.store(0, Ordering::Release);
            self.burst_bytes_cfg.store(0, Ordering::Relaxed);
            self.burst_millibits.store(0, Ordering::Release);
            self.tokens_millibits.store(0, Ordering::Relaxed);
            self.last_refill_ms.fetch_max(now_ms, Ordering::AcqRel);
            return;
        }

        self.burst_bytes_cfg
            .store(limit.burst_bytes, Ordering::Relaxed);
        self.burst_millibits.store(new_burst_mb, Ordering::Release);
        self.last_refill_ms.fetch_max(now_ms, Ordering::AcqRel);
        if !was_capped {
            self.tokens_millibits.store(new_burst_mb, Ordering::Release);
        } else {
            let mut cur = self.tokens_millibits.load(Ordering::Relaxed);
            loop {
                let clamped = cur.min(new_burst_mb);
                if clamped == cur {
                    break;
                }
                match self.tokens_millibits.compare_exchange_weak(
                    cur,
                    clamped,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        }
        self.bits_per_sec
            .store(limit.bits_per_sec, Ordering::Release);
    }

    /// Read back the currently configured [`EgressBandwidthLimit`].
    #[inline]
    pub fn limit(&self) -> EgressBandwidthLimit {
        let bits_per_sec = self.bits_per_sec.load(Ordering::Acquire);
        let burst_bytes = self.burst_bytes_cfg.load(Ordering::Relaxed);
        EgressBandwidthLimit {
            bits_per_sec,
            burst_bytes,
        }
    }

    /// Capture a point-in-time [`EgressBandwidthStats`] snapshot without locking.
    #[inline]
    pub fn stats(&self) -> EgressBandwidthStats {
        EgressBandwidthStats {
            limit: self.limit(),
            passed_frames: self.passed_frames.load(Ordering::Relaxed),
            passed_bytes: self.passed_bytes.load(Ordering::Relaxed),
            throttled_frames: self.throttled_frames.load(Ordering::Relaxed),
            throttled_bytes: self.throttled_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Lock-free telemetry and runtime-control handle for a sandbox's external egress bandwidth cap.
///
/// Obtained via [`crate::Switch::egress_bandwidth_handle`]. All methods operate directly on the
/// underlying [`EgressBandwidthBucket`] atomics without acquiring `Switch::state`.
#[derive(Clone, Debug)]
pub struct EgressBandwidthHandle {
    job_id: JobId,
    bucket: Arc<EgressBandwidthBucket>,
}

impl EgressBandwidthHandle {
    pub(crate) fn new(job_id: JobId, bucket: Arc<EgressBandwidthBucket>) -> Self {
        Self { job_id, bucket }
    }

    /// Sandbox job identifier associated with this handle.
    #[inline]
    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Currently configured [`EgressBandwidthLimit`].
    #[inline]
    pub fn limit(&self) -> EgressBandwidthLimit {
        self.bucket.limit()
    }

    /// Dynamically update the bandwidth limit at monotonic timestamp `now_ms`.
    #[inline]
    pub fn set_limit(&self, limit: EgressBandwidthLimit, now_ms: u64) {
        self.bucket.set_limit(limit, now_ms);
    }

    /// Capture a point-in-time [`EgressBandwidthStats`] snapshot.
    #[inline]
    pub fn stats(&self) -> EgressBandwidthStats {
        self.bucket.stats()
    }

    /// Returns `true` if a bandwidth cap is currently active (`bits_per_sec > 0`).
    #[inline]
    pub fn is_capped(&self) -> bool {
        self.bucket.is_capped()
    }
}

#[cfg(test)]
#[path = "egress_throttle_test.rs"]
mod tests;
