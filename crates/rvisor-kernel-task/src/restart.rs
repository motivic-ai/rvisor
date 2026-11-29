//! Fixed-layout, zero-padding [`RestartRecord`] column for blocked syscalls.
//!
//! No kernel state may live only on a host stack across a blocking point.
//! Before blocking in an interruptible wait, syscalls store pinned handles,
//! partial-transfer byte counts, an absolute deadline in the armed clock, a
//! restart kind/phase word, and saved syscall arguments in the task's
//! [`RestartRecord`] column so a stop-the-world pause or signal restart
//! unwinds cleanly without losing pins, drifting deadlines, re-reading guest
//! memory arguments, or exposing a synthetic syscall to seccomp.

use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_core::kind::{FileDescription, WaitQueue};
use rvisor_kernel_table::{Handle, Plain, define_plain};

use crate::clock::{ClockId, Deadline};

/// Restart record is active (a blocked syscall was unwound and must resume).
pub const RESTART_FLAG_ACTIVE: u32 = 1 << 0;
/// `clock_id` and `deadline_nanos` hold an armed absolute expiry timestamp.
pub const RESTART_FLAG_DEADLINE_ARMED: u32 = 1 << 1;
/// `saved_sigmask` holds a temporarily replaced signal mask (`rt_sigsuspend` / `ppoll`).
pub const RESTART_FLAG_SAVED_SIGMASK: u32 = 1 << 2;
/// Bypass the guest's seccomp filter on restart (never expose a restart as a new call).
pub const RESTART_FLAG_BYPASS_SECCOMP: u32 = 1 << 3;

/// Plain tag describing how a blocked syscall should be restarted.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum RestartKind {
    /// No restart armed.
    #[default]
    None = 0,
    /// Linux `ERESTARTSYS`: restart if caught signal has `SA_RESTART`, else `-EINTR`.
    Sys = 1,
    /// Linux `ERESTARTNOINTR`: restart unconditionally after signal delivery.
    NoIntr = 2,
    /// Linux `ERESTARTNOHAND`: restart only if no user handler runs, else `-EINTR`.
    NoHand = 3,
    /// Linux `ERESTART_RESTARTBLOCK`: restart via syscall restart block.
    RestartBlock = 4,
    /// Transparent stop-the-world unwind and restart (never visible to guest).
    StopTheWorld = 5,
}

impl RestartKind {
    /// Decode a persisted `u32` tag into a [`RestartKind`].
    #[inline]
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Sys),
            2 => Some(Self::NoIntr),
            3 => Some(Self::NoHand),
            4 => Some(Self::RestartBlock),
            5 => Some(Self::StopTheWorld),
            _ => None,
        }
    }

    /// Encode as a `u32` tag for [`RestartRecord`].
    #[inline]
    pub const fn to_u32(self) -> u32 {
        self as u32
    }
}

define_plain! {
    /// Fixed-layout, zero-padding task restart record (128 bytes).
    ///
    /// Lives in a `PrivateColumn<Task, RestartRecord>` so snapshots, moves, and
    /// warden upgrades preserve blocked-syscall pins, partial progress, armed
    /// absolute deadlines, saved signal masks, and phase words with zero state
    /// stranded on host stacks.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct RestartRecord {
        /// Primary pinned open file description (e.g. `read`/`write`/`recvmsg`).
        pub pinned_fd0: Handle<FileDescription>,
        /// Secondary pinned open file description (e.g. `splice`/`copy_file_range`).
        pub pinned_fd1: Handle<FileDescription>,
        /// Pinned wait queue (if retained across a restart phase).
        pub pinned_wait_queue: Handle<WaitQueue>,
        /// Auxiliary packed handle or opaque syscall token.
        pub pinned_aux: u64,
        /// Partial progress: bytes already transferred before interruption.
        pub bytes_transferred: u64,
        /// Absolute expiry timestamp in nanoseconds in `clock_id`.
        pub deadline_nanos: u64,
        /// Original guest syscall number being restarted.
        pub syscall_nr: u64,
        /// Temporarily displaced signal mask (valid when `RESTART_FLAG_SAVED_SIGMASK` is set).
        pub saved_sigmask: u64,
        /// Saved decoded syscall arguments so restart never re-reads guest memory.
        pub args: [u64; 6],
        /// Armed [`ClockId`] encoded as `u32` (valid when `RESTART_FLAG_DEADLINE_ARMED` is set).
        pub clock_id: u32,
        /// Bitmask of `RESTART_FLAG_*` flags.
        pub flags: u32,
        /// Encoded [`RestartKind`] tag.
        pub restart_kind: u32,
        /// Syscall-interpreted state-machine phase word (e.g. `vfork`, lingering `close`).
        pub phase: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<RestartRecord>() == 128);
    assert!(<RestartRecord as Plain>::PLAIN_SIZE == 128);
};

impl RestartRecord {
    /// Construct an inactive zeroed restart record.
    #[inline]
    pub fn clear(&mut self) {
        *self = Self::zeroed();
    }

    /// Returns `true` if a restart record is currently armed/active.
    #[inline]
    pub const fn is_active(&self) -> bool {
        (self.flags & RESTART_FLAG_ACTIVE) != 0
    }

    /// Mark the record active with the given restart kind and syscall number.
    #[inline]
    pub fn arm(&mut self, syscall_nr: u64, kind: RestartKind, phase: u32) {
        self.syscall_nr = syscall_nr;
        self.restart_kind = kind.to_u32();
        self.phase = phase;
        self.flags |= RESTART_FLAG_ACTIVE;
    }

    /// Return the decoded [`RestartKind`].
    #[inline]
    pub const fn kind(&self) -> RestartKind {
        match RestartKind::from_u32(self.restart_kind) {
            Some(k) => k,
            None => RestartKind::None,
        }
    }

    /// Arm an absolute [`Deadline`] on this restart record.
    #[inline]
    pub fn set_deadline(&mut self, deadline: Deadline) {
        self.clock_id = deadline.clock.to_u32();
        self.deadline_nanos = deadline.expiry_nanos;
        self.flags |= RESTART_FLAG_DEADLINE_ARMED;
    }

    /// Return the armed absolute [`Deadline`], if set and valid.
    #[inline]
    pub const fn deadline(&self) -> Option<Deadline> {
        if (self.flags & RESTART_FLAG_DEADLINE_ARMED) == 0 {
            return None;
        }
        match ClockId::from_u32(self.clock_id) {
            Some(clock) => Some(Deadline {
                clock,
                expiry_nanos: self.deadline_nanos,
            }),
            None => None,
        }
    }

    /// Clear any armed deadline from this restart record.
    #[inline]
    pub fn clear_deadline(&mut self) {
        self.clock_id = 0;
        self.deadline_nanos = 0;
        self.flags &= !RESTART_FLAG_DEADLINE_ARMED;
    }

    /// Save a displaced signal mask (stripping uncatchable `SIGKILL | SIGSTOP`).
    #[inline]
    pub fn set_saved_sigmask(&mut self, mask: SigSet) {
        self.saved_sigmask = mask.without_uncatchable().0;
        self.flags |= RESTART_FLAG_SAVED_SIGMASK;
    }

    /// Read the saved signal mask if present.
    #[inline]
    pub const fn saved_sigmask(&self) -> Option<SigSet> {
        if (self.flags & RESTART_FLAG_SAVED_SIGMASK) != 0 {
            Some(SigSet(self.saved_sigmask).without_uncatchable())
        } else {
            None
        }
    }

    /// Mark that restarting this syscall must bypass the guest's seccomp filter.
    #[inline]
    pub fn set_bypass_seccomp(&mut self, bypass: bool) {
        if bypass {
            self.flags |= RESTART_FLAG_BYPASS_SECCOMP;
        } else {
            self.flags &= !RESTART_FLAG_BYPASS_SECCOMP;
        }
    }

    /// Returns `true` if seccomp bypass is armed for this restart.
    #[inline]
    pub const fn bypass_seccomp(&self) -> bool {
        (self.flags & RESTART_FLAG_BYPASS_SECCOMP) != 0
    }
}
