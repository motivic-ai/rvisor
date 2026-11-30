//! Signal queues, blocked masks, dispositions, and shareable `SignalHandlers`
//! types for Package R6 (task half).
//!
//! # Semantics
//! - Standard signals (`1..=31`): coalesced in a 64-bit bitset (queuing the
//!   same standard signal twice while already pending drops the duplicate and
//!   preserves the first [`SigInfo`]).
//! - Real-time signals (`32..=64`): queued FIFO in table-backed
//!   [`SignalQueueItem`] rows with each [`SigInfo`] preserved, bounded by a
//!   configurable per-queue limit (`DEFAULT_MAX_RT_PENDING`).
//! - `SIGKILL` (9) and `SIGSTOP` (19): always stripped from blocked masks via
//!   [`SigSet::without_uncatchable`], rejected with [`Errno::EINVAL`] when
//!   attempting to install or modify their action via `sigaction`, and never
//!   ignored.
//! - Shareable [`SignalHandlers`](rvisor_kernel_core::kind::SignalHandlers)
//!   (`CLONE_SIGHAND`): protected by `LockLevel::ThreadGroupSignal` ->
//!   `LockLevel::SignalHandlers`, with `execve` atomically swapping a thread
//!   group onto a fresh handler table (resetting caught handlers to `SIG_DFL`
//!   while preserving `SIG_IGN`).

use rvisor_kernel_abi::signal::{
    FIRST_RT_SIGNAL, FIRST_STD_SIGNAL, KernelSigAction, LAST_STD_SIGNAL, SIG_DFL, SIG_IGN, SIGABRT,
    SIGBUS, SIGCHLD, SIGCONT, SIGFPE, SIGILL, SIGKILL, SIGNAL_MAX, SIGQUIT, SIGSEGV, SIGSTOP,
    SIGSYS, SIGTRAP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGWINCH, SIGXCPU, SIGXFSZ, SigInfo,
    SigSet,
};
use rvisor_kernel_core::ObjectKind;
use rvisor_kernel_table::{ListHead, define_plain};

/// Default per-queue bound on queued real-time signals (`RLIMIT_SIGPENDING`).
pub const DEFAULT_MAX_RT_PENDING: u32 = 1024;

/// Minimum alternate signal stack size on arm64 Linux (`MINSIGSTKSZ`).
pub const MINSIGSTKSZ_ARM64: u64 = 2048;

/// Internal table object kind for queued pending signal entries (`SigInfo`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct SignalQueueItem;

impl ObjectKind for SignalQueueItem {
    const KIND_ID: u16 = 0xFF02;
    const NAME: &'static str = "signal_queue_item";
    const IS_COUNTED: bool = false;
}

/// Default POSIX/Linux action for a signal whose handler is `SIG_DFL`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DefaultSignalAction {
    /// Terminate the thread group.
    Terminate,
    /// Terminate the thread group and dump core.
    CoreDump,
    /// Ignore the signal.
    Ignore,
    /// Stop the thread group (job control).
    Stop,
    /// Continue a stopped thread group.
    Continue,
}

/// Resolved disposition for a dequeued deliverable signal.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SignalDisposition {
    /// Execute default kernel action (`SIG_DFL`).
    Default(DefaultSignalAction),
    /// Invoke the guest's installed user handler (`action.handler`).
    Caught,
}

/// Signal dequeued for delivery to a guest task by `rvisor-kernel-sys`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DeliveredSignal {
    pub signo: i32,
    pub info: SigInfo,
    pub action: KernelSigAction,
    pub disposition: SignalDisposition,
    /// `true` if dequeued from the shared thread-group queue; `false` if from
    /// the task's private directed queue.
    pub from_group_queue: bool,
}

/// Returns `true` if `signo` is a valid Linux signal (`1..=64`).
#[inline]
pub const fn is_valid_signal(signo: i32) -> bool {
    signo >= FIRST_STD_SIGNAL && signo <= SIGNAL_MAX
}

/// Returns `true` if `signo` is a standard coalescing signal (`1..=31`).
#[inline]
pub const fn is_std_signal(signo: i32) -> bool {
    signo >= FIRST_STD_SIGNAL && signo <= LAST_STD_SIGNAL
}

/// Returns `true` if `signo` is a real-time queued signal (`32..=64`).
#[inline]
pub const fn is_rt_signal(signo: i32) -> bool {
    signo >= FIRST_RT_SIGNAL && signo <= SIGNAL_MAX
}

/// Returns `true` for `SIGKILL` (9) and `SIGSTOP` (19).
#[inline]
pub const fn is_uncatchable(signo: i32) -> bool {
    signo == SIGKILL || signo == SIGSTOP
}

/// Returns `true` for `SIGCONT` and the stop signals (`SIGSTOP`, `SIGTSTP`, `SIGTTIN`, `SIGTTOU`).
#[inline]
pub const fn is_job_control_signal(signo: i32) -> bool {
    matches!(signo, SIGCONT | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

/// Return the default Linux action for `signo` when its handler is `SIG_DFL`.
#[inline]
pub const fn default_signal_action(signo: i32) -> DefaultSignalAction {
    match signo {
        SIGCHLD | SIGURG | SIGWINCH => DefaultSignalAction::Ignore,
        SIGCONT => DefaultSignalAction::Continue,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => DefaultSignalAction::Stop,
        SIGQUIT | SIGILL | SIGTRAP | SIGABRT | SIGBUS | SIGFPE | SIGSEGV | SIGXCPU | SIGXFSZ
        | SIGSYS => DefaultSignalAction::CoreDump,
        _ => DefaultSignalAction::Terminate,
    }
}

/// Returns `true` if `action` causes `signo` to be ignored.
///
/// `SIGKILL` and `SIGSTOP` are **never** ignored regardless of `action`. A default
/// `SIGCONT` is ignored (Linux `sig_kernel_ignore`): its continue happens when it
/// is generated.
#[inline]
pub const fn is_disposition_ignored(signo: i32, action: KernelSigAction) -> bool {
    if is_uncatchable(signo) {
        return false;
    }
    if action.handler == SIG_IGN {
        return true;
    }
    action.handler == SIG_DFL
        && matches!(
            default_signal_action(signo),
            DefaultSignalAction::Ignore | DefaultSignalAction::Continue
        )
}

define_plain! {
    /// Zero-padding plain column mirror of [`KernelSigAction`] (32 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct PlainSigAction {
        pub handler: u64,
        pub flags: u64,
        pub restorer: u64,
        pub mask: u64,
    }
}

const _: () = {
    assert!(core::mem::size_of::<PlainSigAction>() == 32);
};

impl PlainSigAction {
    #[inline]
    pub const fn from_abi(act: KernelSigAction) -> Self {
        Self {
            handler: act.handler,
            flags: act.flags,
            restorer: act.restorer,
            mask: act.mask.without_uncatchable().0,
        }
    }

    #[inline]
    pub const fn to_abi(self) -> KernelSigAction {
        KernelSigAction {
            handler: self.handler,
            flags: self.flags,
            restorer: self.restorer,
            mask: SigSet(self.mask).without_uncatchable(),
        }
    }

    #[inline]
    pub const fn default_action() -> Self {
        Self {
            handler: SIG_DFL,
            flags: 0,
            restorer: 0,
            mask: 0,
        }
    }
}

impl From<KernelSigAction> for PlainSigAction {
    #[inline]
    fn from(value: KernelSigAction) -> Self {
        Self::from_abi(value)
    }
}

impl From<PlainSigAction> for KernelSigAction {
    #[inline]
    fn from(value: PlainSigAction) -> Self {
        value.to_abi()
    }
}

define_plain! {
    /// 64-entry signal action table stored in `Table<SignalHandlers>` (2048 bytes).
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub struct SignalActionTable {
        pub actions: [PlainSigAction; 64],
    }
}

const _: () = {
    assert!(core::mem::size_of::<SignalActionTable>() == 2048);
};

impl Default for SignalActionTable {
    fn default() -> Self {
        Self {
            actions: [PlainSigAction::default_action(); 64],
        }
    }
}

impl SignalActionTable {
    /// Read the [`KernelSigAction`] for valid `signo` (`1..=64`).
    #[inline]
    pub const fn get(&self, signo: i32) -> KernelSigAction {
        if !is_valid_signal(signo) {
            return KernelSigAction {
                handler: SIG_DFL,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            };
        }
        if is_uncatchable(signo) {
            return KernelSigAction {
                handler: SIG_DFL,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            };
        }
        self.actions[(signo - 1) as usize].to_abi()
    }

    /// Update the action for catchable `signo` (`1..=64`, excluding `SIGKILL`/`SIGSTOP`).
    #[inline]
    pub fn set(&mut self, signo: i32, action: KernelSigAction) {
        debug_assert!(is_valid_signal(signo) && !is_uncatchable(signo));
        self.actions[(signo - 1) as usize] = PlainSigAction::from_abi(action);
    }

    /// Compute the 64-bit mask of all signals currently ignored under this
    /// action table (either `SIG_IGN` or `SIG_DFL` with default action Ignore).
    ///
    /// `SIGKILL` and `SIGSTOP` bits are always `0`.
    pub fn ignored_mask(&self) -> u64 {
        let mut mask = 0u64;
        for signo in 1..=64 {
            if is_disposition_ignored(signo, self.get(signo)) {
                mask |= SigSet::of(signo).0;
            }
        }
        mask
    }

    /// Build the post-`execve` handler table: every caught user handler is
    /// reset to `SIG_DFL` (clearing `flags`/`restorer`/`mask`), while `SIG_IGN`
    /// dispositions are preserved per POSIX/Linux `execve(2)` semantics.
    pub fn reset_for_execve(&self) -> Self {
        let mut out = Self::default();
        for idx in 0..64 {
            let signo = (idx as i32) + 1;
            let cur = self.actions[idx];
            if !is_uncatchable(signo) && cur.handler == SIG_IGN {
                out.actions[idx] = PlainSigAction {
                    handler: SIG_IGN,
                    flags: 0,
                    restorer: 0,
                    mask: 0,
                };
            }
        }
        out
    }
}

define_plain! {
    /// Zero-padding plain column mirror of [`SigInfo`] (128 bytes).
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub struct QueuedSigInfo {
        pub signo: i32,
        pub errno: i32,
        pub code: i32,
        pub _pad: u32,
        pub fields: [u8; 112],
    }
}

const _: () = {
    assert!(core::mem::size_of::<QueuedSigInfo>() == 128);
};

impl Default for QueuedSigInfo {
    fn default() -> Self {
        Self {
            signo: 0,
            errno: 0,
            code: 0,
            _pad: 0,
            fields: [0u8; 112],
        }
    }
}

impl QueuedSigInfo {
    #[inline]
    pub const fn from_abi(info: SigInfo) -> Self {
        Self {
            signo: info.signo,
            errno: info.errno,
            code: info.code,
            _pad: 0,
            fields: info.fields,
        }
    }

    #[inline]
    pub const fn to_abi(self) -> SigInfo {
        SigInfo {
            signo: self.signo,
            errno: self.errno,
            code: self.code,
            _pad: 0,
            fields: self.fields,
        }
    }
}

impl From<SigInfo> for QueuedSigInfo {
    #[inline]
    fn from(value: SigInfo) -> Self {
        Self::from_abi(value)
    }
}

impl From<QueuedSigInfo> for SigInfo {
    #[inline]
    fn from(value: QueuedSigInfo) -> Self {
        value.to_abi()
    }
}

/// Returns `true` if `info` carries only default/zero auxiliary fields (no
/// custom `errno`, `code`, or payload bytes), allowing standard signals
/// (`1..=31`) to coalesce purely in the 64-bit bitset with zero table slot
/// allocation.
#[inline]
pub fn is_default_siginfo(info: &SigInfo) -> bool {
    info.errno == 0 && info.code == 0 && info.fields == [0u8; 112]
}

define_plain! {
    /// Pending signal queue header embedded in both `Task` (directed) and
    /// `ThreadGroup` (shared) rows (48 bytes, zero padding).
    ///
    /// Standard signals (`1..=31`) coalesce via `pending_std` (allocating a
    /// `SignalQueueItem` only when carrying non-default [`SigInfo`], tracked in
    /// `std_info_mask`); real-time signals (`32..=64`) preserve FIFO ordering
    /// and individual [`SigInfo`] payloads via table-backed [`SignalQueueItem`]
    /// rows linked into `items`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct PendingSignalQueue {
        /// Bitset of pending standard signals (`1..=31`, bit `signo - 1`).
        pub pending_std: u64,
        /// Bitset of pending real-time signals (`32..=64`, bit `signo - 1`).
        pub pending_rt: u64,
        /// Intrusive FIFO list of pending `SignalQueueItem` payloads.
        pub items: ListHead<SignalQueueItem>,
        /// Number of currently queued RT signal entries (enforces `RLIMIT_SIGPENDING`).
        pub rt_count: u32,
        /// Bitset of standard signals (`1..=31`) that have a queued custom `SigInfo` item.
        pub std_info_mask: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<PendingSignalQueue>() == 48);
};

impl PendingSignalQueue {
    /// Combined 64-bit mask of all currently pending standard and RT signals.
    #[inline]
    pub const fn pending_mask(&self) -> SigSet {
        SigSet(self.pending_std | self.pending_rt)
    }

    /// Returns `true` if any pending signal is unblocked under `blocked`.
    #[inline]
    pub const fn has_deliverable(&self, blocked: SigSet) -> bool {
        let eff_blocked = blocked.without_uncatchable().0;
        ((self.pending_std | self.pending_rt) & !eff_blocked) != 0
    }

    /// Choose the highest-priority unblocked pending signal (`SIGKILL` first,
    /// then lowest-numbered standard signal, then lowest-numbered RT signal).
    #[inline]
    pub const fn next_deliverable_signo(&self, blocked: SigSet) -> Option<i32> {
        let eff_blocked = blocked.without_uncatchable().0;
        let deliverable = (self.pending_std | self.pending_rt) & !eff_blocked;
        if deliverable == 0 {
            return None;
        }
        if (deliverable & SigSet::of(SIGKILL).0) != 0 {
            return Some(SIGKILL);
        }
        Some(deliverable.trailing_zeros() as i32 + 1)
    }
}
