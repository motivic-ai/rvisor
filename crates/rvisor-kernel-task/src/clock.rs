//! Host-backed guest clocks and absolute-deadline helpers (Rule H1).
//!
//! Every guest clock reading goes strictly through [`rvisor_kernel_core::host()`]
//! — never direct OS clock syscalls or `std::time` clocks. Relative timeouts
//! are converted into an absolute [`Deadline`] in the armed [`ClockId`] before
//! blocking and persisted in the task's [`RestartRecord`](crate::RestartRecord)
//! so restarts across signals, stop-the-world pauses, or wall-clock jumps never
//! drift.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::time::{
    CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW, CLOCK_REALTIME,
    CLOCK_REALTIME_COARSE, NANOS_PER_SEC, Timespec,
};
use rvisor_kernel_core::host;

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

    /// Compute an absolute [`Deadline`] `duration_nanos` from now in this clock.
    #[inline]
    pub fn deadline_after(self, duration_nanos: u64) -> Deadline {
        let now = self.now_nanos();
        Deadline {
            clock: self,
            expiry_nanos: now.saturating_add(duration_nanos),
        }
    }

    /// Validate a relative [`Timespec`] duration and convert it to an absolute
    /// [`Deadline`] in this clock.
    #[inline]
    pub fn deadline_after_timespec(self, duration: Timespec) -> Result<Deadline, Errno> {
        let nanos = timespec_to_nanos(duration)?;
        Ok(self.deadline_after(nanos))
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
