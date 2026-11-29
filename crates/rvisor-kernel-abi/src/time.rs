//! Linux clock IDs and `struct timespec` (`uapi/linux/time.h`).

pub const CLOCK_REALTIME: i32 = 0;
pub const CLOCK_MONOTONIC: i32 = 1;
pub const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
pub const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
pub const CLOCK_MONOTONIC_RAW: i32 = 4;
pub const CLOCK_REALTIME_COARSE: i32 = 5;
pub const CLOCK_MONOTONIC_COARSE: i32 = 6;
pub const CLOCK_BOOTTIME: i32 = 7;

pub const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Linux 64-bit `struct timespec` (16 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

impl Timespec {
    /// Returns `true` if this is a valid non-negative relative duration (e.g. for `nanosleep`).
    ///
    /// Note that wall-clock timestamps (such as pre-1970 mtimes in `utimensat`) may have
    /// negative `tv_sec` while still requiring `0 <= tv_nsec < NANOS_PER_SEC`.
    pub const fn is_valid(self) -> bool {
        self.tv_sec >= 0 && self.tv_nsec >= 0 && self.tv_nsec < NANOS_PER_SEC
    }

    pub const fn from_nanos(nanos: u64) -> Self {
        Self {
            tv_sec: (nanos / 1_000_000_000) as i64,
            tv_nsec: (nanos % 1_000_000_000) as i64,
        }
    }
}
