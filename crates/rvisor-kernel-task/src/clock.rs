//! Host-backed guest clocks and absolute-deadline helpers (Rule H1).
//!
//! Every guest clock reading goes strictly through [`rvisor_kernel_core::host()`]
//! — never direct OS clock syscalls or `std::time` clocks. Relative timeouts
//! are converted into an absolute [`Deadline`] in the armed [`ClockId`] before
//! blocking and persisted in the task's [`RestartRecord`](crate::RestartRecord)
//! so restarts across signals, stop-the-world pauses, or wall-clock jumps never
//! drift.

use core::fmt;
use core::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::time::{
    CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW, CLOCK_REALTIME,
    CLOCK_REALTIME_COARSE, NANOS_PER_SEC, Timespec,
};
use rvisor_kernel_core::host;
use rvisor_kernel_table::define_plain;

use crate::restart::RestartRecord;

/// Supported Linux guest clock identifiers.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum ClockId {
    /// Wall-clock time (`CLOCK_REALTIME = 0`), jumps on restore/NTP.
    Realtime = CLOCK_REALTIME as u32,
    /// Monotonic time (`CLOCK_MONOTONIC = 1`), continues smoothly across restore.
    Monotonic = CLOCK_MONOTONIC as u32,
    /// Raw monotonic time (`CLOCK_MONOTONIC_RAW = 4`).
    MonotonicRaw = CLOCK_MONOTONIC_RAW as u32,
    /// Coarse wall-clock time (`CLOCK_REALTIME_COARSE = 5`).
    RealtimeCoarse = CLOCK_REALTIME_COARSE as u32,
    /// Coarse monotonic time (`CLOCK_MONOTONIC_COARSE = 6`).
    MonotonicCoarse = CLOCK_MONOTONIC_COARSE as u32,
    /// Monotonic time including suspend (`CLOCK_BOOTTIME = 7`).
    Boottime = CLOCK_BOOTTIME as u32,
}

impl ClockId {
    /// Parse a Linux `clockid_t` integer into a supported [`ClockId`].
    ///
    /// Returns [`Errno::EINVAL`] for unsupported or invalid clock IDs.
    #[inline]
    pub const fn from_raw(raw: i32) -> Result<Self, Errno> {
        match raw {
            CLOCK_REALTIME => Ok(Self::Realtime),
            CLOCK_MONOTONIC => Ok(Self::Monotonic),
            CLOCK_MONOTONIC_RAW => Ok(Self::MonotonicRaw),
            CLOCK_REALTIME_COARSE => Ok(Self::RealtimeCoarse),
            CLOCK_MONOTONIC_COARSE => Ok(Self::MonotonicCoarse),
            CLOCK_BOOTTIME => Ok(Self::Boottime),
            _ => Err(Errno::EINVAL),
        }
    }

    /// Decode a persisted `u32` representation (e.g. from [`RestartRecord`](crate::RestartRecord)).
    #[inline]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Realtime),
            1 => Some(Self::Monotonic),
            4 => Some(Self::MonotonicRaw),
            5 => Some(Self::RealtimeCoarse),
            6 => Some(Self::MonotonicCoarse),
            7 => Some(Self::Boottime),
            _ => None,
        }
    }

    /// Raw Linux `clockid_t` value.
    #[inline]
    pub const fn raw(self) -> i32 {
        self as u32 as i32
    }

    /// Unsigned encoding stored in plain table rows.
    #[inline]
    pub const fn to_u32(self) -> u32 {
        self as u32
    }

    /// Returns `true` if this clock is wall-clock (`CLOCK_REALTIME*`) rather
    /// than monotonic.
    #[inline]
    pub const fn is_realtime(self) -> bool {
        matches!(self, Self::Realtime | Self::RealtimeCoarse)
    }

    /// Read the current timestamp in nanoseconds strictly through
    /// [`rvisor_kernel_core::host()`] (Rule H1).
    #[inline]
    pub fn now_nanos(self) -> u64 {
        let h = host();
        match self {
            Self::Realtime | Self::RealtimeCoarse => h.realtime_nanos(),
            Self::Monotonic | Self::MonotonicRaw | Self::MonotonicCoarse | Self::Boottime => {
                h.monotonic_nanos()
            }
        }
    }

    /// Read the current timestamp as a Linux [`Timespec`].
    #[inline]
    pub fn now_timespec(self) -> Timespec {
        Timespec::from_nanos(self.now_nanos())
    }

    /// Validate an absolute [`Timespec`] timestamp and wrap it as a [`Deadline`]
    /// in this clock (e.g. `clock_nanosleep(..., TIMER_ABSTIME, ...)`).
    #[inline]
    pub fn absolute_timespec(self, ts: Timespec) -> Result<Deadline, Errno> {
        let expiry_nanos = timespec_to_nanos(ts)?;
        Ok(Deadline {
            clock: self,
            expiry_nanos,
        })
    }
}

/// Convert a non-negative Linux [`Timespec`] into nanoseconds, rejecting
/// negative `tv_sec` or out-of-range `tv_nsec` (`< 0` or `>= 1_000_000_000`)
/// with [`Errno::EINVAL`].
#[inline]
pub const fn timespec_to_nanos(ts: Timespec) -> Result<u64, Errno> {
    if !ts.is_valid() {
        return Err(Errno::EINVAL);
    }
    let secs = ts.tv_sec as u64;
    let nsec = ts.tv_nsec as u64;
    Ok(secs
        .saturating_mul(NANOS_PER_SEC as u64)
        .saturating_add(nsec))
}

/// Absolute expiry deadline armed on a specific [`ClockId`].
///
/// Storing deadlines as an absolute timestamp in the armed clock ensures that:
/// - `CLOCK_MONOTONIC` sleeps continue smoothly across stop/restore without drift.
/// - `CLOCK_REALTIME` sleeps honor wall-clock jumps accurately on restore.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct Deadline {
    pub clock: ClockId,
    pub expiry_nanos: u64,
}

impl Deadline {
    /// Construct an explicit absolute deadline.
    #[inline]
    pub const fn new(clock: ClockId, expiry_nanos: u64) -> Self {
        Self {
            clock,
            expiry_nanos,
        }
    }

    /// Remaining nanoseconds until expiry, computed against `self.clock.now_nanos()`.
    ///
    /// Returns `0` once expired.
    #[inline]
    pub fn remaining_nanos(self) -> u64 {
        self.expiry_nanos.saturating_sub(self.clock.now_nanos())
    }

    /// Remaining time encoded as a Linux [`Timespec`].
    #[inline]
    pub fn remaining_timespec(self) -> Timespec {
        Timespec::from_nanos(self.remaining_nanos())
    }

    /// Returns `true` if `self.clock.now_nanos() >= self.expiry_nanos`.
    #[inline]
    pub fn is_expired(self) -> bool {
        self.remaining_nanos() == 0
    }
}

/// Apply a signed nanosecond offset to an unsigned base timestamp with
/// saturation at `0` and `u64::MAX`.
#[inline]
pub const fn apply_signed_offset(base_ns: u64, offset_ns: i64) -> u64 {
    if offset_ns >= 0 {
        base_ns.saturating_add(offset_ns as u64)
    } else {
        base_ns.saturating_sub(offset_ns.unsigned_abs())
    }
}

define_plain! {
    /// Per-sandbox signed nanosecond offsets applied on top of host clocks for
    /// S5a snapshot/restore clock rebase (24 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct ClockOffsets {
        /// Signed offset added to host monotonic time (`CLOCK_MONOTONIC*`).
        pub monotonic_offset_ns: i64,
        /// Signed offset added to host realtime (`CLOCK_REALTIME*`; normally `0`
        /// on restore so wall clock jumps to current host time).
        pub realtime_offset_ns: i64,
        /// Signed offset added to host monotonic time for `CLOCK_BOOTTIME`.
        pub boottime_offset_ns: i64,
    }
}

const _: () = {
    assert!(core::mem::size_of::<ClockOffsets>() == 24);
};

impl ClockOffsets {
    /// Zero offsets (guest clocks match raw host clocks).
    pub const ZERO: Self = Self {
        monotonic_offset_ns: 0,
        realtime_offset_ns: 0,
        boottime_offset_ns: 0,
    };

    /// Compute the [`ClockOffsets`] needed so a restored sandbox's monotonic
    /// and boottime clocks continue seamlessly from `saved_monotonic_ns` /
    /// `saved_boottime_ns` given the target host's current `host_monotonic_ns`,
    /// without monotonic time ever jumping backwards.
    #[inline]
    pub const fn for_restore(
        saved_monotonic_ns: u64,
        saved_boottime_ns: u64,
        host_monotonic_ns: u64,
        realtime_offset_ns: i64,
    ) -> Self {
        let mono_diff = (saved_monotonic_ns as i128) - (host_monotonic_ns as i128);
        let boot_diff = (saved_boottime_ns as i128) - (host_monotonic_ns as i128);
        let monotonic_offset_ns = if mono_diff > i64::MAX as i128 {
            i64::MAX
        } else if mono_diff < i64::MIN as i128 {
            i64::MIN
        } else {
            mono_diff as i64
        };
        let boottime_offset_ns = if boot_diff > i64::MAX as i128 {
            i64::MAX
        } else if boot_diff < i64::MIN as i128 {
            i64::MIN
        } else {
            boot_diff as i64
        };
        Self {
            monotonic_offset_ns,
            realtime_offset_ns,
            boottime_offset_ns,
        }
    }

    /// Return the signed offset applicable to `clock`.
    #[inline]
    pub const fn offset_for(self, clock: ClockId) -> i64 {
        match clock {
            ClockId::Realtime | ClockId::RealtimeCoarse => self.realtime_offset_ns,
            ClockId::Monotonic | ClockId::MonotonicRaw | ClockId::MonotonicCoarse => {
                self.monotonic_offset_ns
            }
            ClockId::Boottime => self.boottime_offset_ns,
        }
    }
}

define_plain! {
    /// Guest clock snapshot captured during a stop-the-world safe point (24 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct SnapshotClocks {
        pub monotonic_ns: u64,
        pub realtime_ns: u64,
        pub boottime_ns: u64,
    }
}

const _: () = {
    assert!(core::mem::size_of::<SnapshotClocks>() == 24);
};

/// Lock-free reader for a sandbox's live `vvar` page so syscall `clock_gettime`
/// and guest vDSO reads serve from the exact same clock parameters.
///
/// Returning `None` signals that the `vvar` fast path is inactive (e.g. frozen
/// for snapshot, in syscall-fallback mode, or unsupported on this host) and
/// [`ClockRebase::now_nanos`] should fall back to the rebased host clock.
pub trait VvarClockSource: Send + Sync {
    /// Read `clock` in nanoseconds from the live `vvar` parameters, or `None`
    /// when the `vvar` fast path is unavailable for `clock`.
    fn now_nanos(&self, clock: ClockId) -> Option<u64>;
}

/// Per-sandbox lock-free clock rebase state (Package S5a).
///
/// Computes guest monotonic/boottime/realtime timestamps from the attached
/// [`VvarClockSource`] when calibrated, falling back to `host_clock + offset`
/// strictly through [`rvisor_kernel_core::host()`] (Rule H1), ensuring
/// monotonic clocks continue forward seamlessly across snapshot/restore without
/// ever jumping backwards, while wall clocks jump to host realtime.
pub struct ClockRebase {
    monotonic_offset_ns: AtomicI64,
    realtime_offset_ns: AtomicI64,
    boottime_offset_ns: AtomicI64,
    vdso_source: OnceLock<Arc<dyn VvarClockSource>>,
}

impl fmt::Debug for ClockRebase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClockRebase")
            .field(
                "monotonic_offset_ns",
                &self.monotonic_offset_ns.load(Ordering::Relaxed),
            )
            .field(
                "realtime_offset_ns",
                &self.realtime_offset_ns.load(Ordering::Relaxed),
            )
            .field(
                "boottime_offset_ns",
                &self.boottime_offset_ns.load(Ordering::Relaxed),
            )
            .field("has_vdso_source", &self.vdso_source.get().is_some())
            .finish()
    }
}

impl Default for ClockRebase {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockRebase {
    /// Create a zero-offset [`ClockRebase`].
    pub const fn new() -> Self {
        Self::from_offsets(ClockOffsets::ZERO)
    }

    /// Create a [`ClockRebase`] initialized with explicit [`ClockOffsets`].
    pub const fn from_offsets(offsets: ClockOffsets) -> Self {
        Self {
            monotonic_offset_ns: AtomicI64::new(offsets.monotonic_offset_ns),
            realtime_offset_ns: AtomicI64::new(offsets.realtime_offset_ns),
            boottime_offset_ns: AtomicI64::new(offsets.boottime_offset_ns),
            vdso_source: OnceLock::new(),
        }
    }

    /// Attach a live [`VvarClockSource`] so [`Self::now_nanos`] serves from the
    /// same `vvar` parameters as the guest vDSO whenever calibrated.
    ///
    /// Returns `true` if installed, or `false` if a source was already attached.
    pub fn set_vdso_clock_source(&self, source: Arc<dyn VvarClockSource>) -> bool {
        self.vdso_source.set(source).is_ok()
    }

    /// Read the currently active [`ClockOffsets`].
    #[inline]
    pub fn offsets(&self) -> ClockOffsets {
        ClockOffsets {
            monotonic_offset_ns: self.monotonic_offset_ns.load(Ordering::Acquire),
            realtime_offset_ns: self.realtime_offset_ns.load(Ordering::Acquire),
            boottime_offset_ns: self.boottime_offset_ns.load(Ordering::Acquire),
        }
    }

    /// Install explicit [`ClockOffsets`].
    #[inline]
    pub fn set_offsets(&self, offsets: ClockOffsets) {
        self.monotonic_offset_ns
            .store(offsets.monotonic_offset_ns, Ordering::Release);
        self.realtime_offset_ns
            .store(offsets.realtime_offset_ns, Ordering::Release);
        self.boottime_offset_ns
            .store(offsets.boottime_offset_ns, Ordering::Release);
    }

    /// Capture current guest clocks at a snapshot safe point.
    #[inline]
    pub fn capture_snapshot_clocks(&self) -> SnapshotClocks {
        SnapshotClocks {
            monotonic_ns: self.now_nanos(ClockId::Monotonic),
            realtime_ns: self.now_nanos(ClockId::Realtime),
            boottime_ns: self.now_nanos(ClockId::Boottime),
        }
    }

    /// Compute and install restore offsets so `CLOCK_MONOTONIC` continues from
    /// `saved.monotonic_ns`, `CLOCK_BOOTTIME` continues from `saved.boottime_ns`,
    /// and `CLOCK_REALTIME` jumps to the host's current wall clock
    /// (`realtime_offset_ns = 0`).
    ///
    /// Returns the newly installed [`ClockOffsets`].
    pub fn rebase_from_snapshot(&self, saved: SnapshotClocks) -> ClockOffsets {
        let host_mono = host().monotonic_nanos();
        let offsets =
            ClockOffsets::for_restore(saved.monotonic_ns, saved.boottime_ns, host_mono, 0);
        self.set_offsets(offsets);
        offsets
    }

    /// Compute and install restore offsets using an explicit `host_monotonic_ns`
    /// reading (useful for deterministic restore tests and snapshot loaders).
    pub fn rebase_for_restore_at(
        &self,
        saved_monotonic_ns: u64,
        saved_boottime_ns: u64,
        host_monotonic_ns: u64,
        realtime_offset_ns: i64,
    ) -> ClockOffsets {
        let offsets = ClockOffsets::for_restore(
            saved_monotonic_ns,
            saved_boottime_ns,
            host_monotonic_ns,
            realtime_offset_ns,
        );
        self.set_offsets(offsets);
        offsets
    }

    /// Read the rebased host timestamp in nanoseconds for `clock` strictly
    /// through [`rvisor_kernel_core::host()`] (Rule H1), bypassing any attached
    /// [`VvarClockSource`].
    ///
    /// Used by the `vvar` recalibrator to track the host clock rate and by
    /// fallback paths when `vvar` is frozen or uncalibrated.
    #[inline]
    pub fn host_now_nanos(&self, clock: ClockId) -> u64 {
        let h = host();
        match clock {
            ClockId::Realtime | ClockId::RealtimeCoarse => {
                let off = self.realtime_offset_ns.load(Ordering::Acquire);
                apply_signed_offset(h.realtime_nanos(), off)
            }
            ClockId::Monotonic | ClockId::MonotonicRaw | ClockId::MonotonicCoarse => {
                let off = self.monotonic_offset_ns.load(Ordering::Acquire);
                apply_signed_offset(h.monotonic_nanos(), off)
            }
            ClockId::Boottime => {
                let off = self.boottime_offset_ns.load(Ordering::Acquire);
                apply_signed_offset(h.monotonic_nanos(), off)
            }
        }
    }

    /// Read the guest timestamp in nanoseconds for `clock`, preferring the
    /// attached [`VvarClockSource`] when calibrated so syscall reads and guest
    /// vDSO reads observe one unified clock, and falling back to
    /// [`Self::host_now_nanos`] otherwise.
    #[inline]
    pub fn now_nanos(&self, clock: ClockId) -> u64 {
        if let Some(src) = self.vdso_source.get() {
            if let Some(ns) = src.now_nanos(clock) {
                return ns;
            }
            if clock == ClockId::Boottime
                && let Some(mono) = src.now_nanos(ClockId::Monotonic)
            {
                let mono_off = self.monotonic_offset_ns.load(Ordering::Acquire);
                let boot_off = self.boottime_offset_ns.load(Ordering::Acquire);
                return apply_signed_offset(mono, boot_off.saturating_sub(mono_off));
            }
        }
        self.host_now_nanos(clock)
    }

    /// Read the rebased guest timestamp as a Linux [`Timespec`].
    #[inline]
    pub fn now_timespec(&self, clock: ClockId) -> Timespec {
        Timespec::from_nanos(self.now_nanos(clock))
    }

    /// Compute an absolute [`Deadline`] `duration_nanos` from rebased now in `clock`.
    #[inline]
    pub fn deadline_after(&self, clock: ClockId, duration_nanos: u64) -> Deadline {
        let now = self.now_nanos(clock);
        Deadline {
            clock,
            expiry_nanos: now.saturating_add(duration_nanos),
        }
    }

    /// Validate a relative [`Timespec`] and compute an absolute [`Deadline`] in
    /// the rebased `clock`.
    #[inline]
    pub fn deadline_after_timespec(
        &self,
        clock: ClockId,
        duration: Timespec,
    ) -> Result<Deadline, Errno> {
        let nanos = timespec_to_nanos(duration)?;
        Ok(self.deadline_after(clock, nanos))
    }

    /// Remaining nanoseconds until `deadline` expires under the rebased guest clock.
    #[inline]
    pub fn remaining_nanos(&self, deadline: Deadline) -> u64 {
        deadline
            .expiry_nanos
            .saturating_sub(self.now_nanos(deadline.clock))
    }

    /// Remaining time until `deadline` as a Linux [`Timespec`].
    #[inline]
    pub fn remaining_timespec(&self, deadline: Deadline) -> Timespec {
        Timespec::from_nanos(self.remaining_nanos(deadline))
    }

    /// Returns `true` if `deadline` has expired under the rebased guest clock.
    #[inline]
    pub fn is_expired(&self, deadline: Deadline) -> bool {
        self.remaining_nanos(deadline) == 0
    }

    /// Shift a [`Deadline`] by the signed offset matching `deadline.clock`.
    #[inline]
    pub const fn adjust_deadline(deadline: Deadline, delta: ClockOffsets) -> Deadline {
        let off = delta.offset_for(deadline.clock);
        Deadline {
            clock: deadline.clock,
            expiry_nanos: apply_signed_offset(deadline.expiry_nanos, off),
        }
    }

    /// Adjust an armed deadline inside `rec` by `delta` (no-op if no deadline is armed).
    ///
    /// Returns `true` if `rec` had an armed deadline that was adjusted.
    #[inline]
    pub fn adjust_restart_record(rec: &mut RestartRecord, delta: ClockOffsets) -> bool {
        let Some(dl) = rec.deadline() else {
            return false;
        };
        let adjusted = Self::adjust_deadline(dl, delta);
        rec.set_deadline(adjusted);
        true
    }
}
