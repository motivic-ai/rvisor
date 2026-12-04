//! Architecture-neutral `seccomp-trap` (`systrap`) infrastructure shared
//! across Linux `aarch64` and `x86_64` backends.
//!
//! `systrap/x86_64` will migrate onto this module in a follow-up PR; until
//! then `allow(dead_code)` keeps Linux `x86_64` clippy clean.

#![allow(dead_code, unused_imports)]

use core::ffi::c_int;

use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use sha2::{Digest as _, Sha256};

pub(crate) mod handover;
pub(crate) mod ipc;
pub(crate) mod sync;

pub use handover::{
    LIVE_STUB_ARCH_ARM64, LIVE_STUB_ARCH_X86_64, LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION,
    LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubSlotV1,
};
pub(crate) use handover::{
    dup_cloexec_std, parse_pidfd_pid, stat_regular_fd, verify_adopted_vcpu_process,
    verify_socket_fd,
};
pub(crate) use ipc::*;
pub(crate) use sync::*;

// ---------------------------------------------------------------------------
// Shared-memory state machine & command opcodes
// ---------------------------------------------------------------------------

pub(crate) const STATE_BOOTING: u32 = 0;
pub(crate) const STATE_STUB_READY: u32 = 1;
pub(crate) const STATE_WARDEN_CMD: u32 = 2;
pub(crate) const STATE_STUB_RUNNING: u32 = 3;
pub(crate) const STATE_STUB_EXIT: u32 = 4;
pub(crate) const STATE_STUB_DEAD: u32 = 5;

/// Sentinel stored in `shm.mm_ack_seq` before Thread 0 finishes installing its MM seccomp filter.
pub(crate) const MM_ACK_BOOTING: u32 = u32::MAX;

// vCPU-thread commands (in `ShmControl::cmd`).
pub(crate) const CMD_RESUME: u32 = 1;
pub(crate) const CMD_GET_FP: u32 = 5;
pub(crate) const CMD_SET_FP: u32 = 6;
pub(crate) const CMD_DRAIN_KICK: u32 = 7;

// MM-thread commands (in stub-RO `MmReqPage::mm_cmd`).
pub(crate) const CMD_MMAP: u32 = 2;
pub(crate) const CMD_MPROTECT: u32 = 3;
pub(crate) const CMD_MUNMAP: u32 = 4;
/// Move the `SCM_RIGHTS` fd (always fd 0) to cache fd `mm_arg5`, then map it.
pub(crate) const CMD_MMAP_INSTALL: u32 = 8;
/// Map cache fd `mm_arg5`.
pub(crate) const CMD_MMAP_FD: u32 = 9;
/// Close cache fd `mm_arg5`.
pub(crate) const CMD_CLOSE: u32 = 10;

pub(crate) const EXIT_SYSCALL: u32 = 1;
pub(crate) const EXIT_FAULT: u32 = 2;
pub(crate) const EXIT_SIGNAL: u32 = 3;
pub(crate) const EXIT_KICKED: u32 = 4;

// ---------------------------------------------------------------------------
// Linux ABI / syscall / BPF / sealing / seccomp_notif / epoll constants
// ---------------------------------------------------------------------------

pub(crate) const MFD_ALLOW_SEALING: usize = 0x0002;
pub(crate) const F_ADD_SEALS: usize = 1033;
pub(crate) const F_SEAL_SEAL: usize = 0x0001;
pub(crate) const F_SEAL_SHRINK: usize = 0x0002;
pub(crate) const F_SEAL_GROW: usize = 0x0004;
pub(crate) const F_SEAL_WRITE: usize = 0x0008;

pub(crate) const MAP_FIXED_NOREPLACE: u32 = 0x10_0000;
pub(crate) const MAP_RESERVE_FLAGS: u32 = (MAP_PRIVATE | MAP_ANONYMOUS) | MAP_FIXED_NOREPLACE;
pub(crate) const MAP_SHARED_FIXED: u32 = MAP_SHARED | MAP_FIXED;
pub(crate) const MAP_ANON_FIXED: u32 = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
pub(crate) const PROT_R: u32 = PROT_READ;
pub(crate) const PROT_RX: u32 = PROT_READ | PROT_EXEC;
pub(crate) const PROT_RW: u32 = PROT_READ | PROT_WRITE;

pub(crate) const AF_UNIX: usize = 1;
pub(crate) const SOCK_SEQPACKET: usize = 5;
pub(crate) const SOCK_CLOEXEC: usize = 0x8_0000;
pub(crate) const SOL_SOCKET: c_int = 1;
pub(crate) const SCM_RIGHTS: c_int = 1;
pub(crate) const MSG_PEEK: usize = 0x02;
pub(crate) const MSG_DONTWAIT: usize = 0x40;
pub(crate) const MSG_PEEK_DONTWAIT: u32 = (MSG_PEEK | MSG_DONTWAIT) as u32;
pub(crate) const MSG_NOSIGNAL: usize = 0x4000;
pub(crate) const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;

pub(crate) const FUTEX_WAIT: usize = 0;
pub(crate) const FUTEX_WAKE: usize = 1;

/// Per-iteration futex timeout (50 ms) so warden periodically checks stub liveness
/// and re-issues `FUTEX_WAKE` if a hostile guest cleared `mm_sleeping`/`stub_sleeping`.
pub(crate) const FUTEX_POLL_NS: i64 = 50_000_000;
/// Hard deadline (500 ms) for bounded internal stub RPCs (`STATE_STUB_READY`,
/// `mm_ack_seq`). Internal RPCs normally finish in ~2 µs; exceeding 500 ms
/// indicates a compromised or wedged stub, which warden kills and reaps fail-closed.
pub(crate) const INTERNAL_RPC_TIMEOUT_NS: u64 = 500_000_000;
pub(crate) const MAX_MM_RANGE_RPC_LEN: u64 = 64 * 1024 * 1024;

/// Adaptive spin: after `n` consecutive timed-out spins a waiter skips spinning for
/// its next `2^min(n, SPIN_MAX_LEVEL) - 1` waits.
pub(crate) const SPIN_MAX_LEVEL: u32 = 10;
/// A running vCPU that has not stopped this long after a kick is killed with its space.
pub(crate) const KICK_DEADLINE_NS: u64 = 2_000_000_000;

pub(crate) const RLIMIT_NOFILE: usize = 7;
pub(crate) const FALLBACK_MAX_FD_CAP: u64 = 65_536;

/// Linux `siginfo.si_code` for seccomp-generated `SIGSYS` (`SYS_SECCOMP` in uapi,
/// renamed to avoid shadowing the `SYS_SECCOMP` syscall number).
pub(crate) const SI_CODE_SYS_SECCOMP: i32 = 1;

// Classic BPF & seccomp constants (`uapi/linux/filter.h`, `uapi/linux/seccomp.h`).
pub(crate) const BPF_LD_W_ABS: u16 = 0x20;
pub(crate) const BPF_JMP_JEQ_K: u16 = 0x15;
pub(crate) const BPF_JMP_JGE_K: u16 = 0x35;
pub(crate) const BPF_RET_K: u16 = 0x06;

pub(crate) const SECCOMP_SET_MODE_FILTER: usize = 1;
pub(crate) const SECCOMP_FILTER_FLAG_NEW_LISTENER: usize = 1 << 3;

pub(crate) const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub(crate) const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
pub(crate) const SECCOMP_RET_USER_NOTIF: u32 = 0x7FC0_0000;
pub(crate) const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

// `struct seccomp_data` offsets on little-endian 64-bit Linux.
pub(crate) const SECCOMP_DATA_NR: u32 = 0;
pub(crate) const SECCOMP_DATA_ARCH: u32 = 4;
pub(crate) const SECCOMP_DATA_IP_LO: u32 = 8;
pub(crate) const SECCOMP_DATA_IP_HI: u32 = 12;
pub(crate) const SECCOMP_DATA_ARGS0_LO: u32 = 16;
pub(crate) const SECCOMP_DATA_ARGS0_HI: u32 = 20;
pub(crate) const SECCOMP_DATA_ARGS1_LO: u32 = 24;
pub(crate) const SECCOMP_DATA_ARGS1_HI: u32 = 28;
pub(crate) const SECCOMP_DATA_ARGS3_LO: u32 = 40;
pub(crate) const SECCOMP_DATA_ARGS3_HI: u32 = 44;
pub(crate) const SECCOMP_DATA_ARGS4_LO: u32 = 48;
pub(crate) const SECCOMP_DATA_ARGS4_HI: u32 = 52;

// Linux `SECCOMP_IOCTL_NOTIF_*` ioctl request numbers (verified against linux/seccomp.h).
pub(crate) const SECCOMP_IOCTL_NOTIF_RECV: usize = 0xC050_2100;
pub(crate) const SECCOMP_IOCTL_NOTIF_ID_VALID: usize = 0x4008_2102;

// Linux `epoll` / `eventfd` constants.
pub(crate) const EPOLL_CLOEXEC: usize = 0x8_0000;
pub(crate) const EPOLL_CTL_ADD: usize = 1;
pub(crate) const EPOLL_CTL_DEL: usize = 2;
pub(crate) const EPOLLIN: u32 = 0x001;
pub(crate) const EPOLLERR: u32 = 0x008;
pub(crate) const EPOLLHUP: u32 = 0x010;
pub(crate) const EFD_CLOEXEC: usize = 0x8_0000;
pub(crate) const EFD_NONBLOCK: usize = 0x800;

/// Thin wrapper around [`sha2::Sha256`] with little-endian integer helpers for
/// deterministic `stub_abi_digest` computation.
pub(crate) struct AbiHasher(Sha256);

impl AbiHasher {
    #[inline]
    pub(crate) fn new() -> Self {
        Self(Sha256::new())
    }

    #[inline]
    pub(crate) fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    #[inline]
    pub(crate) fn update_u32(&mut self, v: u32) {
        self.0.update(v.to_le_bytes());
    }

    #[inline]
    pub(crate) fn update_u64(&mut self, v: u64) {
        self.0.update(v.to_le_bytes());
    }

    #[inline]
    pub(crate) fn finalize(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}
