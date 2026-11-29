//! Linux signal ABI constants and structs (`include/uapi/asm-generic/signal*.h`).

pub const SIGNAL_MAX: i32 = 64;
pub const FIRST_STD_SIGNAL: i32 = 1;
pub const LAST_STD_SIGNAL: i32 = 31;
pub const FIRST_RT_SIGNAL: i32 = 32;
pub const LAST_RT_SIGNAL: i32 = 64;

pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGQUIT: i32 = 3;
pub const SIGILL: i32 = 4;
pub const SIGTRAP: i32 = 5;
pub const SIGABRT: i32 = 6;
pub const SIGBUS: i32 = 7;
pub const SIGFPE: i32 = 8;
pub const SIGKILL: i32 = 9;
pub const SIGUSR1: i32 = 10;
pub const SIGSEGV: i32 = 11;
pub const SIGUSR2: i32 = 12;
pub const SIGPIPE: i32 = 13;
pub const SIGALRM: i32 = 14;
pub const SIGTERM: i32 = 15;
pub const SIGCHLD: i32 = 17;
pub const SIGCONT: i32 = 18;
pub const SIGSTOP: i32 = 19;
pub const SIGTSTP: i32 = 20;
pub const SIGTTIN: i32 = 21;
pub const SIGTTOU: i32 = 22;
pub const SIGURG: i32 = 23;
pub const SIGXCPU: i32 = 24;
pub const SIGXFSZ: i32 = 25;
pub const SIGVTALRM: i32 = 26;
pub const SIGPROF: i32 = 27;
pub const SIGWINCH: i32 = 28;
pub const SIGIO: i32 = 29;
pub const SIGPWR: i32 = 30;
pub const SIGSYS: i32 = 31;

/// Default signal disposition (`SIG_DFL`).
pub const SIG_DFL: u64 = 0;
/// Ignore signal disposition (`SIG_IGN`).
pub const SIG_IGN: u64 = 1;

/// `rt_sigprocmask` `how` values.
pub const SIG_BLOCK: i32 = 0;
pub const SIG_UNBLOCK: i32 = 1;
pub const SIG_SETMASK: i32 = 2;

/// `sa_flags` bits (`uapi/asm-generic/signal.h`).
pub const SA_NOCLDSTOP: u64 = 0x0000_0001;
pub const SA_NOCLDWAIT: u64 = 0x0000_0002;
pub const SA_SIGINFO: u64 = 0x0000_0004;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;

/// `sigaltstack` flags.
pub const SS_ONSTACK: u32 = 1;
pub const SS_DISABLE: u32 = 2;

/// `si_code` values.
pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
pub const SI_TKILL: i32 = -6;
pub const SEGV_MAPERR: i32 = 1;
pub const SEGV_ACCERR: i32 = 2;
pub const BUS_ADRALN: i32 = 1;
pub const BUS_ADRERR: i32 = 2;

/// Size in bytes of a 64-bit Linux kernel `sigset_t`.
pub const SIGSET_SIZE: usize = 8;

/// 64-bit Linux kernel signal bitmask (bit `signo - 1` corresponds to `signo`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct SigSet(pub u64);

impl SigSet {
    pub const EMPTY: Self = Self(0);

    /// Bitmask for a single valid signal (`1..=64`), or empty if out of range.
    pub const fn of(signo: i32) -> Self {
        if signo >= FIRST_STD_SIGNAL && signo <= SIGNAL_MAX {
            Self(1u64 << (signo - 1))
        } else {
            Self(0)
        }
    }

    /// Mask of signals that can never be blocked or caught (`SIGKILL | SIGSTOP`).
    pub const fn uncatchable() -> Self {
        Self(Self::of(SIGKILL).0 | Self::of(SIGSTOP).0)
    }

    pub const fn contains(self, signo: i32) -> bool {
        (self.0 & Self::of(signo).0) != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn without_uncatchable(self) -> Self {
        self.difference(Self::uncatchable())
    }
}

/// Linux `struct sigaction` passed to `rt_sigaction(2)` on 64-bit targets (32 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct KernelSigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: SigSet,
}

/// Linux `stack_t` (24 bytes on 64-bit targets).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct SignalStack {
    pub sp: u64,
    pub flags: u32,
    pub _pad: u32,
    pub size: u64,
}

/// Linux `siginfo_t` (128 bytes on 64-bit targets).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct SigInfo {
    pub signo: i32,
    pub errno: i32,
    pub code: i32,
    pub _pad: u32,
    pub fields: [u8; 112],
}

impl Default for SigInfo {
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

impl SigInfo {
    pub const SIZE: usize = 128;

    /// Construct a fault `SigInfo` with `si_addr` populated.
    pub fn fault(signo: i32, code: i32, addr: u64) -> Self {
        let mut info = Self {
            signo,
            errno: 0,
            code,
            _pad: 0,
            fields: [0u8; 112],
        };
        info.set_addr(addr);
        info
    }

    /// Read `si_addr` (`_sifields._sigfault._addr`).
    pub fn addr(&self) -> u64 {
        u64::from_le_bytes(self.fields[0..8].try_into().unwrap())
    }

    /// Set `si_addr` (`_sifields._sigfault._addr`).
    pub fn set_addr(&mut self, addr: u64) {
        self.fields[0..8].copy_from_slice(&addr.to_le_bytes());
    }
}
