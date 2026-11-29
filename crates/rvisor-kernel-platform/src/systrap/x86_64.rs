//! Linux x86-64 `SECCOMP_RET_TRAP` (`SeccompTrapPlatform`) execution backend.
//!
//! Architecture overview:
//! - Each guest [`SpaceId`] owns an isolated two-thread stub child process
//!   whose entire runtime footprint (sealed RX PIC assembly text, read-only
//!   MM request page, RW shared-memory control page, `PROT_NONE` guard pages,
//!   64 KiB `sigaltstack`, MM thread stack, and vCPU bootstrap stack) lives
//!   strictly inside [`X86_64_LAYOUT.stub_reserved`]
//!   (`[0x0000_7f00_0000_0000, 0x0000_8000_0000_0000)`). All mappings outside
//!   the stub window are unmapped before seccomp installation and guest entry.
//! - Stub processes are forked by a process-lifetime raw-cloned spawner thread
//!   (`CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS(0)`)
//!   with all maskable signals blocked and `rseq == NULL`. Zero compiled Rust
//!   code executes in the post-clone child before pivoting to the PIC stub
//!   entry inside `stub_reserved`.
//! - The shared PIC stub code `memfd` is sealed with
//!   `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` before any stub
//!   maps it `MAP_SHARED | PROT_READ | PROT_EXEC`, so Linux clears `VM_MAYWRITE`
//!   and rejects any guest `mprotect(..., PROT_WRITE)` attempt with `EACCES`.
//!   The per-space [`MmReqPage`] (`mm_seq`, `mm_cmd`, `mm_arg0..4`, immutable
//!   `has_fsgsbase` and `spin_tsc`) is likewise mapped `PROT_READ` only in the
//!   stub via an `O_RDONLY` fd (`VM_MAYWRITE` cleared) and `PROT_READ | PROT_WRITE`
//!   in the warden, preventing guest-side MM RPC forgery or spin-timeout tampering.
//! - The PIC stub text is partitioned into three strictly ordered regions:
//!   1. Bootstrap-only (`[__rvisor_stub_code_start .. __rvisor_stub_mm_start)`):
//!      never included in any runtime seccomp IP allowlist.
//!   2. MM-thread runtime (`[__rvisor_stub_mm_start .. __rvisor_stub_vcpu_start)`):
//!      executed exclusively by Thread 0 (all signals permanently blocked, never
//!      runs guest code). Its dedicated seccomp filter kills the process
//!      (`SECCOMP_RET_KILL_PROCESS`) on any syscall outside `[mm_start + 2 .. vcpu_start)`,
//!      any non-x86-64 arch, or any syscall outside `{futex, mmap, mprotect,
//!      munmap, recvmsg, close, exit_group}`.
//!   3. vCPU-thread runtime (`[__rvisor_stub_vcpu_start .. __rvisor_stub_code_end)`):
//!      executed by Thread 1 (runs guest code). Its dedicated seccomp filter
//!      traps (`SECCOMP_RET_TRAP`) any syscall outside `[vcpu_start + 2 .. code_end)`,
//!      and for syscalls inside `[vcpu_start + 2 .. code_end)` requires
//!      `AUDIT_ARCH_X86_64` and allows ONLY `{rt_sigreturn, futex,
//!      rt_sigtimedwait, exit_group}` (plus `arch_prctl` only on hosts without
//!      `FSGSBASE`), killing the process (`SECCOMP_RET_KILL_PROCESS`) otherwise.
//!      Neither `mmap`, `mprotect`, `munmap`, `recvmsg`, nor `close` is allowed
//!      on the vCPU thread.
//! - Asynchronous kicks use `KICK_SIG = 64` (`SIGRTMAX`), strictly above every
//!   synchronous trap signal (`SIGILL=4 .. SIGSYS=31`), and `.Lst_cmd_drain_kick_loop`
//!   loops `rt_sigtimedwait` until `-EAGAIN` so queued RT kicks are drained
//!   completely before releasing `rpc_lock`.
//! - Warden and stub exchange registers, signal/fault metadata, FP state (on
//!   demand only, never on the hot `run` path), and memory-mapping RPCs over
//!   raw-pointer-accessed shared memory using a Dekker-ordered spin-before-
//!   futex handshake (`FUTEX_WAIT` / `FUTEX_WAKE`, zero `ptrace` on hot path).

use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::ffi::{c_int, c_void};
use core::mem::offset_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{
    SI_KERNEL, SIG_SETMASK, SIGBUS, SIGFPE, SIGILL, SIGKILL, SIGSEGV, SIGSYS, SIGTRAP,
};
use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, Timespec};
use rvisor_kernel_arch::x86_64::{
    FP_XSTATE_MAGIC1, FXSAVE_FP_LAYOUT, FpState, USER_CS, USER_DS, UserRegs, X86_64_LAYOUT, eflags,
    is_canonical_user_addr,
};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use super::SeccompTrapConfig;
use crate::host::{BackingRegistry, OwnedFd};
use crate::ptrace::{prot_to_linux, resolve_map_source, validate_guest_range};
use crate::sys;

// ---------------------------------------------------------------------------
// Stub virtual address layout inside X86_64_LAYOUT.stub_reserved
// ---------------------------------------------------------------------------

/// Base of `X86_64_LAYOUT.stub_reserved` (`[0x7f00_0000_0000, 0x8000_0000_0000)` = 1 TiB).
const STUB_RESERVED_START: u64 = X86_64_LAYOUT.stub_reserved.start;
/// 256 MiB stride (`1 << 28`) across the 1 TiB `stub_reserved` window (4096 aligned slots).
const STUB_BASE_STEP_SHIFT: u32 = 28;
const STUB_BASE_STEP: u64 = 1u64 << STUB_BASE_STEP_SHIFT;
const STUB_BASE_SLOTS: u64 = 4096;
const STUB_BASE_SLOT_MASK: u64 = STUB_BASE_SLOTS - 1;
/// Probe across every 256 MiB slot in `stub_reserved` before giving up.
const STUB_BASE_PROBES: u64 = STUB_BASE_SLOTS;

/// Total virtual footprint of one stub process inside `stub_reserved` (256 KiB).
const STUB_REGION_SIZE: u64 = 0x4_0000;
/// Offset/size of the sealed read+exec PIC stub code mapping (`+0x00000..+0x04000`).
const STUB_CODE_OFFSET: u64 = 0x0_0000;
const STUB_CODE_SIZE: u64 = 0x0_4000;
/// Offset/size of the stub read-only MM request & immutable config page (`+0x04000..+0x05000`).
const MM_REQ_OFFSET: u64 = 0x0_4000;
const MM_REQ_SIZE: usize = 0x0_1000;
/// Offset/size of the RW shared-memory control block (`+0x05000..+0x08000`).
const SHM_OFFSET: u64 = 0x0_5000;
const SHM_SIZE: usize = 0x0_3000;
/// 4 KiB `PROT_NONE` guard page (`+0x08000..+0x09000`) below `STUB_ALTSTACK`,
/// followed by the 64 KiB `sigaltstack` (`+0x09000..+0x19000`, generous for AVX-512/AMX XSAVE).
const STUB_ALTSTACK_OFFSET: u64 = 0x0_9000;
const STUB_ALTSTACK_SIZE: u64 = 0x1_0000;
/// 4 KiB `PROT_NONE` guard page (`+0x19000..+0x1a000`) below `STUB_MM_STACK`,
/// followed by the 32 KiB MM/bootstrap stack (`+0x1a000..+0x22000`).
const STUB_MM_STACK_OFFSET: u64 = 0x1_a000;
const STUB_MM_STACK_SIZE: u64 = 0x0_8000;
const STUB_MM_STACK_TOP: u64 = STUB_MM_STACK_OFFSET + STUB_MM_STACK_SIZE;
/// 4 KiB `PROT_NONE` guard page (`+0x22000..+0x23000`) below `STUB_VCPU_BOOT_STACK`,
/// followed by the 32 KiB vCPU bootstrap stack (`+0x23000..+0x2b000`).
const STUB_VCPU_BOOT_STACK_OFFSET: u64 = 0x2_3000;
const STUB_VCPU_BOOT_STACK_SIZE: u64 = 0x0_8000;
const STUB_VCPU_BOOT_STACK_TOP: u64 = STUB_VCPU_BOOT_STACK_OFFSET + STUB_VCPU_BOOT_STACK_SIZE;

/// Exclusive 47-bit Linux x86-64 `TASK_SIZE_MAX` (`(1 << 47) - 4096`).
const LINUX_TASK_SIZE_MAX: u64 = 0x0000_7fff_ffff_f000;

/// Fixed file descriptor number inside the stub process for the Unix socketpair.
const STUB_SOCK_FD: i32 = 3;

/// Raw-cloned spawner thread stack size (16 KiB).
const SPAWNER_STACK_SIZE: usize = 16 * 1024;
/// `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`.
const CLONE_THREAD_FLAGS: usize = sys::CLONE_VM
    | sys::CLONE_FS
    | sys::CLONE_FILES
    | sys::CLONE_SIGHAND
    | sys::CLONE_THREAD
    | sys::CLONE_SETTLS;

// Exhaustively verify every candidate slot inside `X86_64_LAYOUT.stub_reserved` at compile time:
// - strictly within `stub_reserved` and below `LINUX_TASK_SIZE_MAX`,
// - high 32 bits constant across `[code_start, code_end]` (so seccomp `ip_lo` never wraps 32 bits!),
// - guard pages strictly non-overlapping inside `STUB_REGION_SIZE`.
const _: () = {
    assert!(STUB_CODE_OFFSET == 0);
    assert!(STUB_CODE_OFFSET + STUB_CODE_SIZE == MM_REQ_OFFSET);
    assert!(MM_REQ_OFFSET + (MM_REQ_SIZE as u64) == SHM_OFFSET);
    assert!(SHM_OFFSET + (SHM_SIZE as u64) + 0x1000 == STUB_ALTSTACK_OFFSET);
    assert!(STUB_ALTSTACK_OFFSET + STUB_ALTSTACK_SIZE + 0x1000 == STUB_MM_STACK_OFFSET);
    assert!(STUB_MM_STACK_TOP + 0x1000 == STUB_VCPU_BOOT_STACK_OFFSET);
    assert!(STUB_VCPU_BOOT_STACK_TOP <= STUB_REGION_SIZE);
    assert!(STUB_BASE_SLOTS.is_power_of_two());
    assert!(
        STUB_BASE_SLOTS * STUB_BASE_STEP
            == X86_64_LAYOUT.stub_reserved.end - X86_64_LAYOUT.stub_reserved.start
    );

    let mut slot = 0u64;
    while slot < STUB_BASE_SLOTS {
        let cand = STUB_RESERVED_START + (slot << STUB_BASE_STEP_SHIFT);
        let code_start = cand + STUB_CODE_OFFSET;
        let code_end = code_start + STUB_CODE_SIZE;
        assert!(cand >= X86_64_LAYOUT.stub_reserved.start);
        assert!(cand + STUB_REGION_SIZE <= X86_64_LAYOUT.stub_reserved.end);
        assert!(cand + STUB_REGION_SIZE <= LINUX_TASK_SIZE_MAX);
        assert!((code_start >> 32) == ((code_end - 1) >> 32));
        assert!((code_start >> 32) == (code_end >> 32));
        assert!((code_start as u32) < (code_end as u32));
        slot += 1;
    }
};

// ---------------------------------------------------------------------------
// Shared-memory state machine & command opcodes
// ---------------------------------------------------------------------------

const STATE_BOOTING: u32 = 0;
const STATE_STUB_READY: u32 = 1;
const STATE_WARDEN_CMD: u32 = 2;
const STATE_STUB_RUNNING: u32 = 3;
const STATE_STUB_EXIT: u32 = 4;
const STATE_STUB_DEAD: u32 = 5;

/// Sentinel stored in `shm.mm_ack_seq` before Thread 0 finishes installing its MM seccomp filter.
const MM_ACK_BOOTING: u32 = u32::MAX;

// vCPU-thread commands (in `ShmControl::cmd`).
const CMD_RESUME: u32 = 1;
const CMD_GET_FP: u32 = 5;
const CMD_SET_FP: u32 = 6;
const CMD_DRAIN_KICK: u32 = 7;

// MM-thread commands (in RO `MmReqPage::mm_cmd`).
const CMD_MMAP: u32 = 2;
const CMD_MPROTECT: u32 = 3;
const CMD_MUNMAP: u32 = 4;

const EXIT_SYSCALL: u32 = 1;
const EXIT_FAULT: u32 = 2;
const EXIT_SIGNAL: u32 = 3;
const EXIT_KICKED: u32 = 4;

// ---------------------------------------------------------------------------
// Linux x86-64 ABI / syscall / BPF / sealing / ucontext constants
// ---------------------------------------------------------------------------

const SYS_SENDMSG: usize = 46;
const SYS_SOCKETPAIR: usize = 53;
const SYS_PRLIMIT64: usize = 302;
const SYS_PIDFD_SEND_SIGNAL: usize = 424;
const SYS_PIDFD_OPEN: usize = 434;

const MFD_ALLOW_SEALING: usize = 0x0002;
const F_ADD_SEALS: usize = 1033;
const F_SEAL_SEAL: usize = 0x0001;
const F_SEAL_SHRINK: usize = 0x0002;
const F_SEAL_GROW: usize = 0x0004;
const F_SEAL_WRITE: usize = 0x0008;

const MAP_FIXED_NOREPLACE: u32 = 0x10_0000;
const MAP_RESERVE_FLAGS: u32 = (MAP_PRIVATE | MAP_ANONYMOUS) | MAP_FIXED_NOREPLACE;
const MAP_SHARED_FIXED: u32 = MAP_SHARED | MAP_FIXED;
const MAP_ANON_FIXED: u32 = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
const PROT_R: u32 = PROT_READ;
const PROT_RX: u32 = PROT_READ | PROT_EXEC;
const PROT_RW: u32 = PROT_READ | PROT_WRITE;

const AF_UNIX: usize = 1;
const SOCK_SEQPACKET: usize = 5;
const SOCK_CLOEXEC: usize = 0x8_0000;
const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_NOSIGNAL: usize = 0x4000;

const FUTEX_WAIT: usize = 0;
const FUTEX_WAKE: usize = 1;

/// Per-iteration futex timeout (50 ms) so warden periodically checks stub liveness
/// and re-issues `FUTEX_WAKE` if a hostile guest cleared `mm_sleeping`/`stub_sleeping`.
const FUTEX_POLL_NS: i64 = 50_000_000;
/// Hard deadline (500 ms) for bounded internal stub RPCs (`STATE_STUB_READY`,
/// `mm_ack_seq`). Internal RPCs normally finish in ~2 µs; exceeding 500 ms
/// indicates a compromised or wedged stub, which warden kills and reaps fail-closed.
const INTERNAL_RPC_TIMEOUT_NS: u64 = 500_000_000;

const RLIMIT_NOFILE: usize = 7;
const FALLBACK_MAX_FD_CAP: u64 = 65_536;

const AT_NULL: usize = 0;
const AT_HWCAP2: usize = 26;
const HWCAP2_FSGSBASE: usize = 1 << 1;

/// x86-64 page fault trap vector (`#PF`).
const X86_TRAP_PF: u64 = 14;
/// x86-64 `#PF` error code bit 1: fault caused by a write access.
const X86_PF_WRITE: u64 = 1 << 1;
/// x86-64 `#PF` error code bit 4: fault caused by an instruction fetch (NX).
const X86_PF_INSTR: u64 = 1 << 4;

/// Linux `si_code` for seccomp-generated `SIGSYS`.
const SYS_SECCOMP: i32 = 1;

/// Asynchronous vCPU kick signal (`SIGRTMAX = 64`).
///
/// Using `SIGRTMAX (64)` ensures every synchronous fault/trap signal
/// (`SIGILL=4`, `SIGTRAP=5`, `SIGBUS=7`, `SIGFPE=8`, `SIGSEGV=11`, `SIGSYS=31`)
/// has BOTH `SYNCHRONOUS_MASK` priority AND a strictly lower signal number than
/// `KICK_SIG`, so an asynchronous kick can never preempt a synchronous fault or
/// syscall trap.
const KICK_SIG: i32 = 64;
const KICK_SIG_MASK: u64 = 1u64 << ((KICK_SIG - 1) as u32);
/// Sigmask with ONLY `KICK_SIG` unmasked (used on Thread 1 bootstrap).
const ONLY_KICK_UNMASKED: u64 = !KICK_SIG_MASK;

/// Bitmask of the 7 signals trapped by the stub while guest code executes:
/// `SIGILL(4) | SIGTRAP(5) | SIGBUS(7) | SIGFPE(8) | SIGSEGV(11) | SIGSYS(31) | KICK_SIG(64)`.
const TRAPPED_SIGMASK: u64 = (1u64 << (SIGILL - 1))
    | (1u64 << (SIGTRAP - 1))
    | (1u64 << (SIGBUS - 1))
    | (1u64 << (SIGFPE - 1))
    | (1u64 << (SIGSEGV - 1))
    | (1u64 << (SIGSYS - 1))
    | KICK_SIG_MASK;

/// `ucontext.uc_sigmask` loaded atomically on `rt_sigreturn`: unmasks ONLY the
/// 7 trapped signals and keeps all other maskable signals blocked so non-trapped
/// signals can never invoke unmapped or unexpected dispositions.
const GUEST_BLOCKED_SIGMASK: u64 = !TRAPPED_SIGMASK;

const _: () = {
    // Enforce signal-number ordering so every synchronous trap signal beats KICK_SIG.
    assert!(KICK_SIG == 64);
    assert!(KICK_SIG > SIGSYS);
    assert!(SIGSYS > SIGSEGV);
    assert!(SIGSEGV > SIGFPE);
    assert!(SIGFPE > SIGBUS);
    assert!(SIGBUS > SIGTRAP);
    assert!(SIGTRAP > SIGILL);
};

// Linux x86-64 `ucontext_t` byte offsets (verified against uapi/asm/ucontext.h & sys/ucontext.h).
const UC_R8: usize = 40;
const UC_R9: usize = 48;
const UC_R10: usize = 56;
const UC_R11: usize = 64;
const UC_R12: usize = 72;
const UC_R13: usize = 80;
const UC_R14: usize = 88;
const UC_R15: usize = 96;
const UC_RDI: usize = 104;
const UC_RSI: usize = 112;
const UC_RBP: usize = 120;
const UC_RBX: usize = 128;
const UC_RDX: usize = 136;
const UC_RAX: usize = 144;
const UC_RCX: usize = 152;
const UC_RSP: usize = 160;
const UC_RIP: usize = 168;
const UC_EFL: usize = 176;
const UC_CSGSFS: usize = 184;
const UC_ERR: usize = 192;
const UC_TRAPNO: usize = 200;
const UC_FPREGS: usize = 224;
const UC_SIGMASK: usize = 296;

// Classic BPF & seccomp constants (`uapi/linux/filter.h`, `uapi/linux/seccomp.h`).
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

const SECCOMP_DATA_NR: u32 = 0;
const SECCOMP_DATA_ARCH: u32 = 4;
const SECCOMP_DATA_IP_LO: u32 = 8;
const SECCOMP_DATA_IP_HI: u32 = 12;

const MAX_BPF_INSNS: usize = 32;

/// Minimal syscall allowlist for the vCPU thread when `FSGSBASE` is active
/// (no `mmap`, `mprotect`, `munmap`, `recvmsg`, `close`, or `arch_prctl`).
const VCPU_ALLOWED_SYSCALLS_FSGSBASE: &[u32] = &[
    15,  // rt_sigreturn
    202, // futex
    128, // rt_sigtimedwait (drain raced KICK_SIG)
    231, // exit_group
];

/// Minimal syscall allowlist for the vCPU thread when `FSGSBASE` is unavailable
/// (adds `arch_prctl` only for TLS base switching; still zero MM/fd syscalls).
const VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE: &[u32] = &[
    15,  // rt_sigreturn
    202, // futex
    128, // rt_sigtimedwait (drain raced KICK_SIG)
    158, // arch_prctl
    231, // exit_group
];

/// Minimal syscall allowlist for the dedicated MM thread (all signals blocked,
/// never executes guest code; any syscall outside `[mm_start+2..vcpu_start)` or
/// outside this list triggers `SECCOMP_RET_KILL_PROCESS`).
const MM_ALLOWED_SYSCALLS: &[u32] = &[
    202, // futex
    9,   // mmap
    10,  // mprotect
    11,  // munmap
    47,  // recvmsg
    3,   // close
    231, // exit_group
];

// ---------------------------------------------------------------------------
// Kernel ABI structs & shared-memory control layout
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct SockFprog {
    len: u16,
    _pad: [u16; 3],
    filter: u64,
}

#[repr(C)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    _pad0: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
    _pad1: c_int,
}

#[repr(C, align(8))]
struct CmsgFdBuf {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
    fd: c_int,
    _pad: c_int,
}

#[repr(C)]
struct RLimit {
    rlim_cur: u64,
    rlim_max: u64,
}

/// Warden-writable, stub-read-only page (`MM_REQ_SIZE = 4 KiB`) mapped
/// `MAP_SHARED | PROT_READ` (via an `O_RDONLY` fd so `VM_MAYWRITE` is cleared)
/// in the stub process at `stub_base + MM_REQ_OFFSET`.
///
/// Holding MM RPC arguments (`mm_seq`, `mm_cmd`, `mm_arg0..4`) and immutable
/// stub config (`has_fsgsbase`, `spin_tsc`) here guarantees untrusted guest
/// code on the vCPU thread can never forge an MM request or tamper with spin
/// timeouts. Accessed exclusively through raw pointers — never `&MmReqPage` or
/// `&mut MmReqPage`.
#[repr(C, align(4096))]
struct MmReqPage {
    mm_seq: AtomicU32,
    mm_cmd: u32,
    has_fsgsbase: u32,
    _pad0: u32,
    spin_tsc: u64,
    mm_arg0: u64,
    mm_arg1: u64,
    mm_arg2: u64,
    mm_arg3: u64,
    mm_arg4: u64,
}

/// Shared-memory control block mapped RW in both warden and stub (`SHM_SIZE = 12 KiB`).
///
/// Accessed exclusively through raw pointers (`&raw const`/`&raw mut` + volatile
/// reads/writes for non-atomic fields, and `&*(&raw const (*ptr).field)` for
/// atomic words) — never via `&mut ShmControl` or `&ShmControl`.
#[repr(C, align(4096))]
struct ShmControl {
    // Cache line 0: vCPU synchronization & cached bases (0x000..0x040)
    state: AtomicU32,
    stub_sleeping: AtomicU32,
    warden_sleeping: AtomicU32,
    cmd: u32,
    stub_base: u64,
    cached_fs_base: u64,
    cached_gs_base: u64,
    rpc_ret: i64,
    stub_err: i64,
    _pad_hdr: u64,

    // Cache line 1: MM-thread response channel (0x040..0x080, disjoint cache line)
    mm_ack_seq: AtomicU32,
    mm_sleeping: AtomicU32,
    mm_warden_sleeping: AtomicU32,
    _pad_mm0: u32,
    mm_ret: i64,
    mm_err: i64,
    _pad_mm1: [u64; 4],

    // Cache line 2: signal / fault details (0x080..0x0c0)
    sig_exit_kind: u32,
    sig_signo: i32,
    sig_code: i32,
    _pad_sig0: u32,
    sig_addr: u64,
    sig_err: u64,
    sig_trapno: u64,
    _pad_sig1: [u64; 3],

    // Guest general registers (0x0c0..0x198, 216 bytes)
    regs: UserRegs,
    _pad_after_regs: [u8; 0x200 - (0x0c0 + UserRegs::SIZE)],

    // 512-byte FXSAVE transfer buffer (0x200..0x400, 64-byte aligned)
    fp_buf: [u8; 512],

    // Pre-built seccomp BPF programs installed during bootstrap (0x400..0x620).
    // Linux copies each filter into kernel memory at `prctl(PR_SET_SECCOMP)` before
    // any guest instruction executes, so guest writes to this region have zero effect.
    vcpu_bpf_fprog: SockFprog,
    vcpu_bpf_filters: [SockFilter; MAX_BPF_INSNS],
    mm_bpf_fprog: SockFprog,
    mm_bpf_filters: [SockFilter; MAX_BPF_INSNS],
}

/// Request block shared between callers and the raw-cloned process-lifetime
/// stub spawner thread (`__rvisor_systrap_spawner_loop`).
#[repr(C)]
struct SpawnRequest {
    /// Futex state: `0` = idle, `1` = spawn requested.
    state: AtomicU32,
    warden_pid: i32,
    code_fd: i32,
    mm_req_fd: i32,
    shm_fd: i32,
    parent_sock_fd: i32,
    child_sock_fd: i32,
    max_fd_fallback: u32,
    probe_start_slot: u64,
    entry_off: u64,
    result: isize,
}

const _: () = {
    assert!(core::mem::size_of::<SockFilter>() == 8);
    assert!(core::mem::size_of::<SockFprog>() == 16);
    assert!(core::mem::size_of::<MsgHdr>() == 56);
    assert!(core::mem::size_of::<CmsgFdBuf>() == 24);
    assert!(core::mem::size_of::<MmReqPage>() == MM_REQ_SIZE);
    assert!(offset_of!(MmReqPage, mm_seq) == 0x000);
    assert!(offset_of!(MmReqPage, mm_cmd) == 0x004);
    assert!(offset_of!(MmReqPage, has_fsgsbase) == 0x008);
    assert!(offset_of!(MmReqPage, spin_tsc) == 0x010);
    assert!(offset_of!(MmReqPage, mm_arg0) == 0x018);

    assert!(core::mem::size_of::<ShmControl>() <= SHM_SIZE);
    assert!(offset_of!(ShmControl, state) == 0x000);
    assert!(offset_of!(ShmControl, mm_ack_seq) == 0x040);
    assert!(offset_of!(ShmControl, sig_exit_kind) == 0x080);
    assert!(offset_of!(ShmControl, regs) == 0x0c0);
    assert!(offset_of!(ShmControl, fp_buf) == 0x200);
    assert!(offset_of!(ShmControl, vcpu_bpf_fprog) == 0x400);
    assert!(offset_of!(ShmControl, vcpu_bpf_filters) == 0x410);
    assert!(offset_of!(ShmControl, mm_bpf_fprog) == 0x510);
    assert!(offset_of!(ShmControl, mm_bpf_filters) == 0x520);
    assert!(VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE.len() + 11 <= MAX_BPF_INSNS);
    assert!(MM_ALLOWED_SYSCALLS.len() + 10 <= MAX_BPF_INSNS);

    assert!(offset_of!(SpawnRequest, state) == 0);
    assert!(offset_of!(SpawnRequest, warden_pid) == 4);
    assert!(offset_of!(SpawnRequest, code_fd) == 8);
    assert!(offset_of!(SpawnRequest, mm_req_fd) == 12);
    assert!(offset_of!(SpawnRequest, shm_fd) == 16);
    assert!(offset_of!(SpawnRequest, parent_sock_fd) == 20);
    assert!(offset_of!(SpawnRequest, child_sock_fd) == 24);
    assert!(offset_of!(SpawnRequest, max_fd_fallback) == 28);
    assert!(offset_of!(SpawnRequest, probe_start_slot) == 32);
    assert!(offset_of!(SpawnRequest, entry_off) == 40);
    assert!(offset_of!(SpawnRequest, result) == 48);
    assert!(core::mem::size_of::<SpawnRequest>() == 56);
};

unsafe extern "C" {
    static __rvisor_stub_code_start: u8;
    static __rvisor_stub_entry: u8;
    static __rvisor_stub_mm_start: u8;
    static __rvisor_stub_vcpu_start: u8;
    static __rvisor_stub_code_end: u8;
    fn __rvisor_systrap_spawner_loop() -> !;
}

// ---------------------------------------------------------------------------
// Position-independent x86-64 stub machine code (copied into sealed memfd)
// ---------------------------------------------------------------------------
//
// Everything between `__rvisor_stub_code_start` and `__rvisor_stub_code_end` is
// copied verbatim into the sealed `code_memfd` and mapped `MAP_SHARED | PROT_READ | PROT_EXEC`
// at `stub_base + 0x00000` inside `X86_64_LAYOUT.stub_reserved`. Every memory
// reference inside this blob is strictly RIP-relative or relative to `rbx`
// (`stub_base`) / `r12` (`shm`), with zero references to warden symbols, GOT
// entries, TLS, or stack canaries.

global_asm!(
    ".pushsection .text.rvisor_systrap_stub,\"ax\",@progbits",
    ".balign 16",
    ".globl __rvisor_stub_code_start",
    "__rvisor_stub_code_start:",

    // =======================================================================
    // SECTION 1: Bootstrap-only code (`__rvisor_stub_code_start .. __rvisor_stub_mm_start`)
    // Never included in either runtime seccomp BPF IP allowlist.
    // =======================================================================

    // -----------------------------------------------------------------------
    // __rvisor_stub_entry(rdi = stub_base)
    // Entered on Thread 0's `STUB_MM_STACK` immediately after pure-asm child
    // bootstrap. Clears `%fs`/`%gs`, blocks all maskable signals, unmaps all
    // warden memory outside `[stub_base, stub_base + STUB_REGION_SIZE)`,
    // resets signals 1..=64 to `SIG_DFL`, installs `rt_sigaction` for the 7
    // trapped signals (including `KICK_SIG = 64`), raw-clones Thread 1 (vCPU),
    // then installs Thread 0's MM-only seccomp BPF filter and jumps into
    // `__rvisor_stub_mm_start`.
    // -----------------------------------------------------------------------
    ".globl __rvisor_stub_entry",
    "__rvisor_stub_entry:",
    "cld",
    "mov rbx, rdi",
    "lea r12, [rbx + {SHM_OFFSET}]",
    "lea r15, [rbx + {MM_REQ_OFFSET}]",

    // 1. Zero hardware fs_base / gs_base in pure asm (never touches compiled Rust code).
    "mov eax, 158",                 // SYS_ARCH_PRCTL
    "mov edi, 0x1002",              // ARCH_SET_FS
    "xor esi, esi",
    "syscall",
    "mov eax, 158",                 // SYS_ARCH_PRCTL
    "mov edi, 0x1001",              // ARCH_SET_GS
    "xor esi, esi",
    "syscall",

    // 2. Block all maskable signals before unmapping parent VMAs.
    //    Thread 0 keeps ALL maskable signals blocked for its entire lifetime.
    "sub rsp, 64",
    "mov qword ptr [rsp + 32], -1",
    "mov eax, 14",                  // SYS_RT_SIGPROCMASK
    "mov edi, 2",                   // SIG_SETMASK
    "lea rsi, [rsp + 32]",
    "xor edx, edx",
    "mov r10d, 8",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    // 3. Unmap [0, stub_base) (all guest/warden lower mappings).
    "mov eax, 11",                  // SYS_MUNMAP
    "xor edi, edi",
    "mov rsi, rbx",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    // 4. Unmap [stub_base + STUB_REGION_SIZE, LINUX_TASK_SIZE_MAX).
    "lea rdi, [rbx + {STUB_REGION_SIZE}]",
    "mov rsi, {TASK_SIZE_MAX}",
    "sub rsi, rdi",
    "jbe .Lst_entry_upper_done",
    "mov eax, 11",                  // SYS_MUNMAP
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    ".Lst_entry_upper_done:",

    // 5. Reset all signals 1..=64 (except SIGKILL=9, SIGSTOP=19) to SIG_DFL so no
    //    inherited warden signal handler pointers remain in the kernel table.
    "mov qword ptr [rsp + 0], 0",
    "mov qword ptr [rsp + 8], 0",
    "mov qword ptr [rsp + 16], 0",
    "mov qword ptr [rsp + 24], 0",
    "mov r13d, 1",
    ".Lst_reset_sig_loop:",
    "cmp r13d, 64",
    "ja .Lst_reset_sig_done",
    "cmp r13d, 9",
    "je .Lst_reset_sig_next",
    "cmp r13d, 19",
    "je .Lst_reset_sig_next",
    "mov eax, 13",                  // SYS_RT_SIGACTION
    "mov edi, r13d",
    "mov rsi, rsp",
    "xor edx, edx",
    "mov r10d, 8",
    "syscall",
    ".Lst_reset_sig_next:",
    "inc r13d",
    "jmp .Lst_reset_sig_loop",
    ".Lst_reset_sig_done:",

    // 6. Install process-wide rt_sigaction for SIGSYS(31), SIGSEGV(11), SIGBUS(7),
    //    SIGFPE(8), SIGILL(4), SIGTRAP(5), and KICK_SIG(64 = SIGRTMAX).
    //    sa_flags = SA_SIGINFO(0x4) | SA_ONSTACK(0x08000000) | SA_RESTORER(0x04000000)
    //    sa_mask  = -1 (blocks all maskable signals, including KICK_SIG, for the entire
    //               duration of __rvisor_stub_sighandler and __rvisor_stub_sigrestorer).
    "lea rax, [rip + __rvisor_stub_sighandler]",
    "mov qword ptr [rsp + 0], rax",
    "mov qword ptr [rsp + 8], 0x0c000004",
    "lea rax, [rip + __rvisor_stub_sigrestorer]",
    "mov qword ptr [rsp + 16], rax",
    "mov qword ptr [rsp + 24], -1",

    "mov edi, 31",                  // SIGSYS
    "call .Lst_install_sigact",
    "mov edi, 11",                  // SIGSEGV
    "call .Lst_install_sigact",
    "mov edi, 7",                   // SIGBUS
    "call .Lst_install_sigact",
    "mov edi, 8",                   // SIGFPE
    "call .Lst_install_sigact",
    "mov edi, 4",                   // SIGILL
    "call .Lst_install_sigact",
    "mov edi, 5",                   // SIGTRAP
    "call .Lst_install_sigact",
    "mov edi, {KICK_SIG}",          // SIGRTMAX (64)
    "call .Lst_install_sigact",

    // 7. Raw-clone Thread 1 (vCPU thread) BEFORE installing Thread 0's MM seccomp filter,
    //    so Thread 1 starts with zero inherited seccomp filter, rseq == NULL, fs_base == 0,
    //    and all maskable signals blocked.
    "mov eax, 56",                  // SYS_CLONE
    "mov edi, {CLONE_THREAD_FLAGS}",
    "lea rsi, [rbx + {VCPU_BOOT_STACK_TOP}]",
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    "jz .Lst_boot_vcpu_thread",

    // 8. Thread 0 (MM thread): install MM-only seccomp BPF filter and jump into MM loop.
    "mov eax, 157",                 // SYS_PRCTL
    "mov edi, 38",                  // PR_SET_NO_NEW_PRIVS
    "mov esi, 1",
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    "mov eax, 157",                 // SYS_PRCTL
    "mov edi, 22",                  // PR_SET_SECCOMP
    "mov esi, 2",                   // SECCOMP_MODE_FILTER
    "lea rdx, [r12 + {OFF_MM_BPF_FPROG}]",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    "add rsp, 64",
    "jmp __rvisor_stub_mm_start",

    // Helper: install KernelSigAction at [rsp + 8] (caller's [rsp]) for signo in edi.
    ".Lst_install_sigact:",
    "mov eax, 13",                  // SYS_RT_SIGACTION
    "lea rsi, [rsp + 8]",
    "xor edx, edx",
    "mov r10d, 8",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    "ret",

    // -----------------------------------------------------------------------
    // Thread 1 (vCPU thread) bootstrap: configure sigaltstack, unmask ONLY
    // KICK_SIG (64), and tgkill(pid, tid, 64) to enter __rvisor_stub_sighandler
    // on sigaltstack.
    // -----------------------------------------------------------------------
    ".Lst_boot_vcpu_thread:",
    "sub rsp, 64",
    "lea rax, [rbx + {ALTSTACK_OFF}]",
    "mov qword ptr [rsp + 0], rax",
    "mov qword ptr [rsp + 8], 0",
    "mov qword ptr [rsp + 16], {ALTSTACK_SIZE}",
    "mov eax, 131",                 // SYS_SIGALTSTACK
    "mov rdi, rsp",
    "xor esi, esi",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    // Unmask ONLY KICK_SIG (64) (`!(1 << 63) == 0x7fff_ffff_ffff_ffff`).
    "mov rax, {ONLY_KICK_UNMASKED}",
    "mov qword ptr [rsp + 32], rax",
    "mov eax, 14",                  // SYS_RT_SIGPROCMASK
    "mov edi, 2",                   // SIG_SETMASK
    "lea rsi, [rsp + 32]",
    "xor edx, edx",
    "mov r10d, 8",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    "mov eax, 39",                  // SYS_GETPID
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    "mov r13, rax",
    "mov eax, 186",                 // SYS_GETTID
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    "mov rsi, rax",                 // tid
    "mov rdi, r13",                 // tgid
    "mov edx, {KICK_SIG}",          // SIGRTMAX (64)
    "mov eax, 234",                 // SYS_TGKILL
    "syscall",
    "mov rax, -1001",
    "jmp .Lst_boot_fatal",

    // --- Thread 1 signal-handler bootstrap (runs BEFORE vCPU seccomp filter!) ---
    // Placed in Section 1 so bootstrap `arch_prctl`/`prctl` syscalls stay strictly
    // outside the vCPU runtime seccomp IP window.
    ".Lst_sig_bootstrap:",
    "cmp dword ptr [rbx + {MM_REQ_HAS_FSGSBASE}], 0",
    "je .Lst_boot_arch_prctl",
    "rdfsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",
    "rdgsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    "jmp .Lst_boot_vcpu_seccomp",

    ".Lst_boot_arch_prctl:",
    "sub rsp, 16",
    "mov eax, 158",                 // SYS_ARCH_PRCTL
    "mov edi, 0x1003",              // ARCH_GET_FS
    "mov rsi, rsp",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    "mov rax, qword ptr [rsp]",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",
    "mov eax, 158",                 // SYS_ARCH_PRCTL
    "mov edi, 0x1004",              // ARCH_GET_GS
    "mov rsi, rsp",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    "mov rax, qword ptr [rsp]",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    "add rsp, 16",

    ".Lst_boot_vcpu_seccomp:",
    "mov eax, 157",                 // SYS_PRCTL
    "mov edi, 38",                  // PR_SET_NO_NEW_PRIVS
    "mov esi, 1",
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    "mov eax, 157",                 // SYS_PRCTL
    "mov edi, 22",                  // PR_SET_SECCOMP
    "mov esi, 2",                   // SECCOMP_MODE_FILTER
    "lea rdx, [r12 + {OFF_VCPU_BPF_FPROG}]",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    // vCPU seccomp filter is now active; jump into Section 3 (vCPU runtime).
    "jmp .Lst_sig_bootstrap_done",

    // Pre-seccomp fatal error path (still in Section 1).
    ".Lst_boot_fatal:",
    "mov qword ptr [r12 + {OFF_STUB_ERR}], rax",
    "mov eax, {STATE_STUB_DEAD}",
    "xchg dword ptr [r12 + {OFF_STATE}], eax",
    "mov eax, 202",                 // SYS_FUTEX wake state
    "lea rdi, [r12 + {OFF_STATE}]",
    "mov esi, 1",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov eax, 202",                 // SYS_FUTEX wake mm_ack_seq
    "lea rdi, [r12 + {OFF_MM_ACK_SEQ}]",
    "mov esi, 1",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov eax, 231",                 // SYS_EXIT_GROUP
    "mov edi, 127",
    "syscall",
    "ud2",

    // =======================================================================
    // SECTION 2: MM-thread runtime (`__rvisor_stub_mm_start .. __rvisor_stub_vcpu_start`)
    // Executed exclusively by Thread 0 under `mm_bpf_filters`.
    // Registers: rbx = stub_base, r12 = shm (RW), r15 = mm_req (RO), r14d = last_seq.
    // Allowed syscalls ONLY: futex(202), mmap(9), mprotect(10), munmap(11),
    // recvmsg(47), close(3), exit_group(231).
    // =======================================================================
    ".balign 16",
    ".globl __rvisor_stub_mm_start",
    "__rvisor_stub_mm_start:",
    "xor r14d, r14d",               // last_seq = 0 (matches initial mm_req.mm_seq = 0)
    "jmp .Lst_mm_publish_ack",      // signal warden that MM seccomp filter is active

    ".Lst_mm_wait_start:",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_dispatch",

    // Spin phase (reads immutable spin_tsc from stub-RO MmReqPage).
    "mov r8, qword ptr [r15 + {OFF_MM_SPIN_TSC}]",
    "test r8, r8",
    "jz .Lst_mm_futex_loop",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "add r8, rax",
    ".Lst_mm_spin_outer:",
    "mov ecx, 16",
    ".Lst_mm_spin_inner:",
    "pause",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_dispatch",
    "dec ecx",
    "jnz .Lst_mm_spin_inner",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "sub rax, r8",
    "js .Lst_mm_spin_outer",

    // Futex sleep phase on RO `mm_req.mm_seq` (Dekker-ordered against warden).
    ".Lst_mm_futex_loop:",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_dispatch",
    "mov edx, 1",
    "xchg dword ptr [r12 + {OFF_MM_SLEEPING}], edx",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_clear_sleep_dispatch",
    "mov eax, 202",                 // SYS_FUTEX
    "lea rdi, [r15 + {OFF_MM_SEQ}]",
    "xor esi, esi",                 // FUTEX_WAIT (shared, read-only uaddr)
    "mov edx, r14d",                // expected == last_seq
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov dword ptr [r12 + {OFF_MM_SLEEPING}], 0",
    "cmp rax, -14",                 // -EFAULT (fail closed if kernel rejects RO futex)
    "je .Lst_mm_fatal",
    "jmp .Lst_mm_futex_loop",

    ".Lst_mm_clear_sleep_dispatch:",
    "mov dword ptr [r12 + {OFF_MM_SLEEPING}], 0",

    ".Lst_mm_dispatch:",
    "mov r14d, eax",                // latch new sequence number in register
    "mov eax, dword ptr [r15 + {OFF_MM_CMD}]",
    "cmp eax, {CMD_MMAP}",
    "je .Lst_mm_cmd_mmap",
    "cmp eax, {CMD_MPROTECT}",
    "je .Lst_mm_cmd_mprotect",
    "cmp eax, {CMD_MUNMAP}",
    "je .Lst_mm_cmd_munmap",
    "mov qword ptr [r12 + {OFF_MM_RET}], -22",      // -EINVAL
    "jmp .Lst_mm_publish_ack",

    // --- CMD_MMAP: recvmsg(fd=3) SCM_RIGHTS fd, mmap, close(fd) ---
    ".Lst_mm_cmd_mmap:",
    "sub rsp, 128",
    ".Lst_mm_mmap_recv:",
    "mov rdi, rsp",
    "xor eax, eax",
    "mov ecx, 14",
    "rep stosq",
    "lea rax, [rsp + 104]",
    "mov qword ptr [rsp + 64], rax",                // iov.iov_base
    "mov qword ptr [rsp + 72], 1",                  // iov.iov_len = 1
    "lea rax, [rsp + 64]",
    "mov qword ptr [rsp + 16], rax",                // msg.msg_iov
    "mov qword ptr [rsp + 24], 1",                  // msg.msg_iovlen = 1
    "lea rax, [rsp + 80]",
    "mov qword ptr [rsp + 32], rax",                // msg.msg_control
    "mov qword ptr [rsp + 40], 24",                 // msg.msg_controllen = CMSG_SPACE(4)

    "mov eax, 47",                                  // SYS_RECVMSG
    "mov edi, {STUB_SOCK_FD}",
    "mov rsi, rsp",
    "mov edx, 0x40000000",                          // MSG_CMSG_CLOEXEC
    "syscall",
    "cmp rax, -4",                                  // -EINTR
    "je .Lst_mm_mmap_recv",
    "test rax, rax",
    "jle .Lst_mm_mmap_recv_err",

    "cmp qword ptr [rsp + 40], 20",                 // msg_controllen >= CMSG_LEN(4)
    "jb .Lst_mm_mmap_bad_cmsg",
    "cmp qword ptr [rsp + 80], 20",                 // cmsg_len >= CMSG_LEN(4)
    "jb .Lst_mm_mmap_bad_cmsg",
    "cmp dword ptr [rsp + 88], 1",                  // cmsg_level == SOL_SOCKET
    "jne .Lst_mm_mmap_bad_cmsg",
    "cmp dword ptr [rsp + 92], 1",                  // cmsg_type == SCM_RIGHTS
    "jne .Lst_mm_mmap_bad_cmsg",
    "mov r13d, dword ptr [rsp + 96]",               // hold received fd in callee-saved r13d (never spill to RW stack)
    "mov r8d, r13d",

    "mov eax, 9",                                   // SYS_MMAP
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG0}]",     // addr (from RO MmReqPage)
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG1}]",     // len
    "mov rdx, qword ptr [r15 + {OFF_MM_ARG2}]",     // prot
    "mov r10, qword ptr [r15 + {OFF_MM_ARG3}]",     // flags
    // r8 already holds fd
    "mov r9,  qword ptr [r15 + {OFF_MM_ARG4}]",     // offset
    "syscall",
    "mov qword ptr [r12 + {OFF_MM_RET}], rax",

    "mov eax, 3",                                   // SYS_CLOSE
    "mov edi, r13d",
    "syscall",
    "add rsp, 128",
    "jmp .Lst_mm_publish_ack",

    ".Lst_mm_mmap_recv_err:",
    "test rax, rax",
    "jnz .Lst_mm_mmap_store_err",
    "mov rax, -5",                                  // -EIO on EOF
    ".Lst_mm_mmap_store_err:",
    "mov qword ptr [r12 + {OFF_MM_RET}], rax",
    "add rsp, 128",
    "jmp .Lst_mm_publish_ack",

    ".Lst_mm_mmap_bad_cmsg:",
    "mov qword ptr [r12 + {OFF_MM_RET}], -5",       // -EIO
    "add rsp, 128",
    "jmp .Lst_mm_publish_ack",

    // --- CMD_MPROTECT ---
    ".Lst_mm_cmd_mprotect:",
    "mov eax, 10",                                  // SYS_MPROTECT
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG0}]",
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG1}]",
    "mov rdx, qword ptr [r15 + {OFF_MM_ARG2}]",
    "syscall",
    "mov qword ptr [r12 + {OFF_MM_RET}], rax",
    "jmp .Lst_mm_publish_ack",

    // --- CMD_MUNMAP ---
    ".Lst_mm_cmd_munmap:",
    "mov eax, 11",                                  // SYS_MUNMAP
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG0}]",
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG1}]",
    "syscall",
    "mov qword ptr [r12 + {OFF_MM_RET}], rax",

    ".Lst_mm_publish_ack:",
    "mov eax, r14d",
    "xchg dword ptr [r12 + {OFF_MM_ACK_SEQ}], eax",
    "cmp dword ptr [r12 + {OFF_MM_WARDEN_SLEEPING}], 0",
    "je .Lst_mm_wait_start",
    "mov eax, 202",                                 // SYS_FUTEX
    "lea rdi, [r12 + {OFF_MM_ACK_SEQ}]",
    "mov esi, 1",                                   // FUTEX_WAKE (shared)
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "jmp .Lst_mm_wait_start",

    ".Lst_mm_fatal:",
    "mov qword ptr [r12 + {OFF_MM_ERR}], rax",
    "mov qword ptr [r12 + {OFF_STUB_ERR}], rax",
    "mov eax, {STATE_STUB_DEAD}",
    "xchg dword ptr [r12 + {OFF_STATE}], eax",
    "mov eax, 202",                                 // SYS_FUTEX wake state
    "lea rdi, [r12 + {OFF_STATE}]",
    "mov esi, 1",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov eax, 202",                                 // SYS_FUTEX wake mm_ack_seq
    "lea rdi, [r12 + {OFF_MM_ACK_SEQ}]",
    "mov esi, 1",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov eax, 231",                                 // SYS_EXIT_GROUP
    "mov edi, 126",
    "syscall",
    "ud2",

    // =======================================================================
    // SECTION 3: vCPU-thread runtime (`__rvisor_stub_vcpu_start .. __rvisor_stub_code_end`)
    // Executed by Thread 1 under `vcpu_bpf_filters`.
    // Allowed syscalls ONLY: rt_sigreturn(15), futex(202), rt_sigtimedwait(128),
    // exit_group(231) (plus arch_prctl(158) ONLY when FSGSBASE is unavailable).
    // ZERO mmap/mprotect/munmap/recvmsg/close syscalls exist in this window.
    // =======================================================================
    ".balign 16",
    ".globl __rvisor_stub_vcpu_start",
    "__rvisor_stub_vcpu_start:",

    // -----------------------------------------------------------------------
    // __rvisor_stub_sigrestorer: exact SA_RESTORER trampoline inside vCPU window
    // -----------------------------------------------------------------------
    "__rvisor_stub_sigrestorer:",
    "mov eax, 15",                  // SYS_RT_SIGRETURN
    "syscall",
    "ud2",

    // -----------------------------------------------------------------------
    // __rvisor_stub_sighandler(edi = signo, rsi = siginfo, rdx = ucontext)
    // Always executes on `sigaltstack` with all maskable signals blocked by
    // `sa_mask = -1`, so `r13` (`ucontext_t*`) is always valid and `KICK_SIG`
    // can never interrupt stub execution.
    // -----------------------------------------------------------------------
    ".balign 16",
    "__rvisor_stub_sighandler:",
    "cld",
    "lea rbx, [rip + __rvisor_stub_code_start]",
    "lea r12, [rbx + {SHM_OFFSET}]",
    "mov r13, rdx",                 // ucontext_t*
    "mov r14, rsi",                 // siginfo_t*
    "mov r15d, edi",                // signo

    // First-time bootstrap? (jumps into Section 1 before vCPU seccomp is active).
    // Fail-closed invariant: if a hostile guest writes `STATE_BOOTING` into RW SHM
    // after bootstrap, jumping back to `.Lst_sig_bootstrap` hits `prctl` outside the
    // vCPU BPF window with `sa_mask = -1` (SIGSYS blocked), causing the Linux kernel
    // to force-kill the entire stub process (`force_sig_seccomp`).
    "cmp dword ptr [r12 + {OFF_STATE}], {STATE_BOOTING}",
    "je .Lst_sig_bootstrap",
    "jmp .Lst_sig_guest_trap",

    ".Lst_sig_bootstrap_done:",
    "mov edi, {STATE_STUB_READY}",
    "call .Lst_publish_and_wake_warden",
    "call .Lst_stub_cmd_loop",
    "jmp .Lst_sig_resume_guest",

    // --- Normal guest trap (SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG) ---
    ".Lst_sig_guest_trap:",
    // Save GPRs from ucontext_t (r13) -> shm.regs (r12 + OFF_REGS).
    "mov rax, qword ptr [r13 + {UC_R15}];    mov qword ptr [r12 + {OFF_REGS_R15}], rax",
    "mov rax, qword ptr [r13 + {UC_R14}];    mov qword ptr [r12 + {OFF_REGS_R14}], rax",
    "mov rax, qword ptr [r13 + {UC_R13}];    mov qword ptr [r12 + {OFF_REGS_R13}], rax",
    "mov rax, qword ptr [r13 + {UC_R12}];    mov qword ptr [r12 + {OFF_REGS_R12}], rax",
    "mov rax, qword ptr [r13 + {UC_RBP}];    mov qword ptr [r12 + {OFF_REGS_RBP}], rax",
    "mov rax, qword ptr [r13 + {UC_RBX}];    mov qword ptr [r12 + {OFF_REGS_RBX}], rax",
    "mov rax, qword ptr [r13 + {UC_R11}];    mov qword ptr [r12 + {OFF_REGS_R11}], rax",
    "mov rax, qword ptr [r13 + {UC_R10}];    mov qword ptr [r12 + {OFF_REGS_R10}], rax",
    "mov rax, qword ptr [r13 + {UC_R9}];     mov qword ptr [r12 + {OFF_REGS_R9}], rax",
    "mov rax, qword ptr [r13 + {UC_R8}];     mov qword ptr [r12 + {OFF_REGS_R8}], rax",
    "mov rax, qword ptr [r13 + {UC_RAX}];    mov qword ptr [r12 + {OFF_REGS_RAX}], rax",
    "mov rax, qword ptr [r13 + {UC_RCX}];    mov qword ptr [r12 + {OFF_REGS_RCX}], rax",
    "mov rax, qword ptr [r13 + {UC_RDX}];    mov qword ptr [r12 + {OFF_REGS_RDX}], rax",
    "mov rax, qword ptr [r13 + {UC_RSI}];    mov qword ptr [r12 + {OFF_REGS_RSI}], rax",
    "mov rax, qword ptr [r13 + {UC_RDI}];    mov qword ptr [r12 + {OFF_REGS_RDI}], rax",
    "mov rax, qword ptr [r13 + {UC_RIP}];    mov qword ptr [r12 + {OFF_REGS_RIP}], rax",
    "mov rax, qword ptr [r13 + {UC_EFL}];    mov qword ptr [r12 + {OFF_REGS_EFLAGS}], rax",
    "mov rax, qword ptr [r13 + {UC_RSP}];    mov qword ptr [r12 + {OFF_REGS_RSP}], rax",

    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 0]; mov qword ptr [r12 + {OFF_REGS_CS}], rax",
    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 2]; mov qword ptr [r12 + {OFF_REGS_GS}], rax",
    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 4]; mov qword ptr [r12 + {OFF_REGS_FS}], rax",
    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 6]; mov qword ptr [r12 + {OFF_REGS_SS}], rax",
    "mov qword ptr [r12 + {OFF_REGS_DS}], 0x2b",
    "mov qword ptr [r12 + {OFF_REGS_ES}], 0x2b",

    // Capture live fs_base/gs_base (reads immutable has_fsgsbase from RO MmReqPage).
    "cmp dword ptr [rbx + {MM_REQ_HAS_FSGSBASE}], 0",
    "je .Lst_sig_read_cached_bases",
    "rdfsbase rax",
    "mov qword ptr [r12 + {OFF_REGS_FS_BASE}], rax",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",
    "rdgsbase rax",
    "mov qword ptr [r12 + {OFF_REGS_GS_BASE}], rax",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    "jmp .Lst_sig_bases_done",
    ".Lst_sig_read_cached_bases:",
    "mov rax, qword ptr [r12 + {OFF_CACHED_FS_BASE}]",
    "mov qword ptr [r12 + {OFF_REGS_FS_BASE}], rax",
    "mov rax, qword ptr [r12 + {OFF_CACHED_GS_BASE}]",
    "mov qword ptr [r12 + {OFF_REGS_GS_BASE}], rax",
    ".Lst_sig_bases_done:",

    // Save siginfo & fault details.
    "mov dword ptr [r12 + {OFF_SIG_SIGNO}], r15d",
    "mov eax, dword ptr [r14 + 8]",                 // si_code
    "mov dword ptr [r12 + {OFF_SIG_CODE}], eax",
    "mov rax, qword ptr [r14 + 16]",                // si_addr
    "mov qword ptr [r12 + {OFF_SIG_ADDR}], rax",
    "mov rax, qword ptr [r13 + {UC_ERR}]",
    "mov qword ptr [r12 + {OFF_SIG_ERR}], rax",
    "mov rax, qword ptr [r13 + {UC_TRAPNO}]",
    "mov qword ptr [r12 + {OFF_SIG_TRAPNO}], rax",

    // Classify signo (M6: strict SIGSYS si_code/si_arch and SIGSEGV trapno == #PF checks).
    "cmp r15d, 31",                                 // SIGSYS
    "jne .Lst_sig_not_sys",
    "cmp dword ptr [r14 + 8], {SYS_SECCOMP}",       // si_code == SYS_SECCOMP (1)
    "jne .Lst_sig_sys_as_signal",
    "mov eax, {AUDIT_ARCH_X86_64}",
    "cmp dword ptr [r14 + 28], eax",                // si_arch == AUDIT_ARCH_X86_64
    "jne .Lst_sig_sys_as_signal",
    "mov rax, qword ptr [r13 + {UC_RAX}]",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], rax",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_SYSCALL}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_sys_as_signal:",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], -1",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_SIGNAL}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_not_sys:",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], -1",
    "cmp r15d, 11",                                 // SIGSEGV
    "jne .Lst_sig_not_segv",
    "cmp qword ptr [r13 + {UC_TRAPNO}], {X86_TRAP_PF}", // only #PF (14) -> Exit::Fault; #GP (13) -> Exit::Signal
    "jne .Lst_sig_other_signal",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_FAULT}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_not_segv:",
    "cmp r15d, {KICK_SIG}",                         // SIGRTMAX (64)
    "jne .Lst_sig_other_signal",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_KICKED}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_other_signal:",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_SIGNAL}",

    ".Lst_sig_publish_exit:",
    "mov edi, {STATE_STUB_EXIT}",
    "call .Lst_publish_and_wake_warden",
    "call .Lst_stub_cmd_loop",

    // --- Restore guest registers into ucontext_t (r13) and rt_sigreturn ---
    ".Lst_sig_resume_guest:",
    "call .Lst_sync_fs_gs_bases",

    "mov rax, qword ptr [r12 + {OFF_REGS_R15}];    mov qword ptr [r13 + {UC_R15}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R14}];    mov qword ptr [r13 + {UC_R14}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R13}];    mov qword ptr [r13 + {UC_R13}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R12}];    mov qword ptr [r13 + {UC_R12}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RBP}];    mov qword ptr [r13 + {UC_RBP}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RBX}];    mov qword ptr [r13 + {UC_RBX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R11}];    mov qword ptr [r13 + {UC_R11}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R10}];    mov qword ptr [r13 + {UC_R10}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R9}];     mov qword ptr [r13 + {UC_R9}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R8}];     mov qword ptr [r13 + {UC_R8}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RAX}];    mov qword ptr [r13 + {UC_RAX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RCX}];    mov qword ptr [r13 + {UC_RCX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RDX}];    mov qword ptr [r13 + {UC_RDX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RSI}];    mov qword ptr [r13 + {UC_RSI}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RDI}];    mov qword ptr [r13 + {UC_RDI}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RIP}];    mov qword ptr [r13 + {UC_RIP}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_EFLAGS}]; mov qword ptr [r13 + {UC_EFL}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RSP}];    mov qword ptr [r13 + {UC_RSP}], rax",

    // Unmask ONLY the 7 trapped signals atomically on rt_sigreturn; keep all other
    // maskable signals blocked so non-trapped signals can never disrupt the stub.
    "mov rax, {GUEST_BLOCKED_SIGMASK}",
    "mov qword ptr [r13 + {UC_SIGMASK}], rax",
    "mov dword ptr [r12 + {OFF_STATE}], {STATE_STUB_RUNNING}",
    "ret",

    // -----------------------------------------------------------------------
    // vCPU command loop: .Lst_stub_cmd_loop (rbx = stub_base, r12 = shm, r13 = ucontext_t*)
    // Spins briefly (`spin_tsc` from RO MmReqPage) then sleeps on `futex(FUTEX_WAIT)`.
    // Executes ONLY vCPU commands (RESUME, GET_FP, SET_FP, DRAIN_KICK); MM RPCs
    // run exclusively on Thread 0.
    // -----------------------------------------------------------------------
    ".balign 16",
    ".Lst_stub_cmd_loop:",
    ".Lst_cmd_wait_start:",
    "cmp dword ptr [r12 + {OFF_STATE}], {STATE_WARDEN_CMD}",
    "je .Lst_cmd_dispatch",

    // Spin phase (reads immutable spin_tsc from RO MmReqPage).
    "mov r8, qword ptr [rbx + {MM_REQ_SPIN_TSC}]",
    "test r8, r8",
    "jz .Lst_cmd_futex_loop",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "add r8, rax",                  // r8 = deadline tsc
    ".Lst_cmd_spin_outer:",
    "mov ecx, 16",
    ".Lst_cmd_spin_inner:",
    "pause",
    "cmp dword ptr [r12 + {OFF_STATE}], {STATE_WARDEN_CMD}",
    "je .Lst_cmd_dispatch",
    "dec ecx",
    "jnz .Lst_cmd_spin_inner",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "sub rax, r8",                  // wraparound-safe signed (now - deadline) < 0
    "js .Lst_cmd_spin_outer",

    // Futex sleep phase (Dekker-ordered against warden's SeqCst store + load).
    ".Lst_cmd_futex_loop:",
    "mov edx, dword ptr [r12 + {OFF_STATE}]",
    "cmp edx, {STATE_WARDEN_CMD}",
    "je .Lst_cmd_dispatch",
    "mov eax, 1",
    "xchg dword ptr [r12 + {OFF_STUB_SLEEPING}], eax",
    "mov edx, dword ptr [r12 + {OFF_STATE}]",
    "cmp edx, {STATE_WARDEN_CMD}",
    "je .Lst_cmd_clear_sleep_dispatch",
    "mov eax, 202",                 // SYS_FUTEX
    "lea rdi, [r12 + {OFF_STATE}]",
    "xor esi, esi",                 // FUTEX_WAIT (shared across processes)
    // edx already holds expected state value
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov dword ptr [r12 + {OFF_STUB_SLEEPING}], 0",
    "jmp .Lst_cmd_futex_loop",

    ".Lst_cmd_clear_sleep_dispatch:",
    "mov dword ptr [r12 + {OFF_STUB_SLEEPING}], 0",

    ".Lst_cmd_dispatch:",
    "mov eax, dword ptr [r12 + {OFF_CMD}]",
    "cmp eax, {CMD_RESUME}",
    "je .Lst_cmd_return_resume",
    "cmp eax, {CMD_GET_FP}",
    "je .Lst_cmd_get_fp",
    "cmp eax, {CMD_SET_FP}",
    "je .Lst_cmd_set_fp",
    "cmp eax, {CMD_DRAIN_KICK}",
    "je .Lst_cmd_drain_kick",
    "mov qword ptr [r12 + {OFF_RPC_RET}], -22",     // -EINVAL
    "jmp .Lst_cmd_reply_ready",

    ".Lst_cmd_return_resume:",
    "ret",

    // --- CMD_GET_FP ---
    ".Lst_cmd_get_fp:",
    "mov r9, qword ptr [r13 + {UC_FPREGS}]",
    "test r9, r9",
    "jz .Lst_cmd_get_fp_default",

    // Copy 416 bytes (fcw..xmm15) from ucontext->fpstate into shm.fp_buf, zero bytes 416..512.
    "mov rsi, r9",
    "lea rdi, [r12 + {OFF_FP_BUF}]",
    "mov ecx, 52",                                  // 52 * 8 = 416 bytes
    "rep movsq",
    "xor eax, eax",
    "mov ecx, 12",                                  // 12 * 8 = 96 bytes (_reserved + sw_reserved)
    "rep stosq",

    // If XSAVE frame (`magic1 == FP_XSTATE_MAGIC1`), inspect `xstate_bv` at +512:
    // clear SSE/x87 regions that are in architectural init state.
    "cmp dword ptr [r9 + 464], {FP_XSTATE_MAGIC1}",
    "jne .Lst_cmd_get_fp_ok",
    "mov r8, qword ptr [r9 + 512]",                 // xstate_bv
    "test r8, 2",                                   // XFEATURE_MASK_SSE
    "jnz .Lst_cmd_get_fp_check_x87",
    "lea rdi, [r12 + {OFF_FP_BUF} + 160]",
    "xor eax, eax",
    "mov ecx, 32",                                  // 16 * 16 = 256 bytes xmm_space
    "rep stosq",
    ".Lst_cmd_get_fp_check_x87:",
    "test r8, 1",                                   // XFEATURE_MASK_FP
    "jnz .Lst_cmd_get_fp_ok",
    "mov qword ptr [r12 + {OFF_FP_BUF} + 0], 0x037f",
    "mov qword ptr [r12 + {OFF_FP_BUF} + 8], 0",
    "mov qword ptr [r12 + {OFF_FP_BUF} + 16], 0",
    "lea rdi, [r12 + {OFF_FP_BUF} + 32]",
    "xor eax, eax",
    "mov ecx, 16",                                  // 8 * 16 = 128 bytes st_space
    "rep stosq",
    "jmp .Lst_cmd_get_fp_ok",

    ".Lst_cmd_get_fp_default:",
    "lea rdi, [r12 + {OFF_FP_BUF}]",
    "xor eax, eax",
    "mov ecx, 64",
    "rep stosq",
    "mov word ptr [r12 + {OFF_FP_BUF} + 0], 0x037f",
    "mov dword ptr [r12 + {OFF_FP_BUF} + 24], 0x1f80",
    "mov dword ptr [r12 + {OFF_FP_BUF} + 28], 0xffff",

    ".Lst_cmd_get_fp_ok:",
    "mov qword ptr [r12 + {OFF_RPC_RET}], 0",
    "jmp .Lst_cmd_reply_ready",

    // --- CMD_SET_FP ---
    ".Lst_cmd_set_fp:",
    "mov r9, qword ptr [r13 + {UC_FPREGS}]",
    "test r9, r9",
    "jz .Lst_cmd_set_fp_err",

    // Preserve hardware mxcsr_mask and Linux _fpx_sw_bytes (464..512).
    "mov r8d, dword ptr [r9 + 28]",
    "test r8d, r8d",
    "jnz .Lst_cmd_set_fp_copy",
    "mov r8d, 0xffbf",
    ".Lst_cmd_set_fp_copy:",
    "lea rsi, [r12 + {OFF_FP_BUF}]",
    "mov rdi, r9",
    "mov ecx, 52",                                  // 416 bytes (fcw..xmm15)
    "rep movsq",
    "and dword ptr [r9 + 24], r8d",                 // clamp mxcsr to hw mxcsr_mask
    "mov dword ptr [r9 + 28], r8d",                 // keep hw mxcsr_mask
    // M5: If XSAVE frame, overwrite `xstate_bv = 3` (FP | SSE) — NOT `or ..., 3` —
    // so XRSTOR cleanly initializes upper YMM/ZMM/K extended vector registers
    // instead of leaking the previous vCPU's AVX/AVX-512 state.
    "cmp dword ptr [r9 + 464], {FP_XSTATE_MAGIC1}",
    "jne .Lst_cmd_set_fp_ok",
    "mov qword ptr [r9 + 512], 3",
    ".Lst_cmd_set_fp_ok:",
    "mov qword ptr [r12 + {OFF_RPC_RET}], 0",
    "jmp .Lst_cmd_reply_ready",

    ".Lst_cmd_set_fp_err:",
    "mov qword ptr [r12 + {OFF_RPC_RET}], -22",
    "jmp .Lst_cmd_reply_ready",

    // --- CMD_DRAIN_KICK: drain ALL queued KICK_SIG(64) via rt_sigtimedwait loop ---
    ".Lst_cmd_drain_kick:",
    "sub rsp, 32",
    "mov rax, {KICK_SIG_MASK}",                     // 1u64 << 63 = {SIGRTMAX}
    "mov qword ptr [rsp + 0], rax",
    "mov qword ptr [rsp + 8], 0",                   // tv_sec = 0
    "mov qword ptr [rsp + 16], 0",                  // tv_nsec = 0
    ".Lst_cmd_drain_kick_loop:",
    "mov eax, 128",                                 // SYS_RT_SIGTIMEDWAIT
    "mov rdi, rsp",
    "xor esi, esi",
    "lea rdx, [rsp + 8]",
    "mov r10d, 8",
    "syscall",
    "test rax, rax",
    "jg .Lst_cmd_drain_kick_loop",                  // drained one queued RT kick; drain any more
    "cmp rax, -4",                                  // -EINTR
    "je .Lst_cmd_drain_kick_loop",
    "add rsp, 32",
    "mov qword ptr [r12 + {OFF_RPC_RET}], 0",
    "jmp .Lst_cmd_reply_ready",

    ".Lst_cmd_reply_ready:",
    "mov edi, {STATE_STUB_READY}",
    "call .Lst_publish_and_wake_warden",
    "jmp .Lst_cmd_wait_start",

    // -----------------------------------------------------------------------
    // Helper: .Lst_sync_fs_gs_bases (rbx = stub_base, r12 = shm)
    // Lazily updates hardware fs_base / gs_base ONLY when changed.
    // On non-FSGSBASE hosts, checks `arch_prctl` return before updating cache.
    // -----------------------------------------------------------------------
    ".Lst_sync_fs_gs_bases:",
    "mov rax, qword ptr [r12 + {OFF_REGS_FS_BASE}]",
    "cmp rax, qword ptr [r12 + {OFF_CACHED_FS_BASE}]",
    "je .Lst_sync_gs",
    "cmp dword ptr [rbx + {MM_REQ_HAS_FSGSBASE}], 0",
    "je .Lst_sync_fs_prctl",
    "wrfsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",
    "jmp .Lst_sync_gs",
    ".Lst_sync_fs_prctl:",
    "mov rsi, rax",
    "mov edi, 0x1002",                              // ARCH_SET_FS
    "mov eax, 158",                                 // SYS_ARCH_PRCTL
    "syscall",
    "test rax, rax",
    "js .Lst_sync_gs",
    "mov rax, qword ptr [r12 + {OFF_REGS_FS_BASE}]",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",

    ".Lst_sync_gs:",
    "mov rax, qword ptr [r12 + {OFF_REGS_GS_BASE}]",
    "cmp rax, qword ptr [r12 + {OFF_CACHED_GS_BASE}]",
    "je .Lst_sync_done",
    "cmp dword ptr [rbx + {MM_REQ_HAS_FSGSBASE}], 0",
    "je .Lst_sync_gs_prctl",
    "wrgsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    "jmp .Lst_sync_done",
    ".Lst_sync_gs_prctl:",
    "mov rsi, rax",
    "mov edi, 0x1001",                              // ARCH_SET_GS
    "mov eax, 158",                                 // SYS_ARCH_PRCTL
    "syscall",
    "test rax, rax",
    "js .Lst_sync_done",
    "mov rax, qword ptr [r12 + {OFF_REGS_GS_BASE}]",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    ".Lst_sync_done:",
    "ret",

    // -----------------------------------------------------------------------
    // Helper: .Lst_publish_and_wake_warden(edi = new_state, r12 = shm)
    // -----------------------------------------------------------------------
    ".Lst_publish_and_wake_warden:",
    "mov eax, edi",
    "xchg dword ptr [r12 + {OFF_STATE}], eax",
    "cmp dword ptr [r12 + {OFF_WARDEN_SLEEPING}], 0",
    "je .Lst_pub_done",
    "mov eax, 202",                                 // SYS_FUTEX
    "lea rdi, [r12 + {OFF_STATE}]",
    "mov esi, 1",                                   // FUTEX_WAKE (shared)
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    ".Lst_pub_done:",
    "ret",

    // Explicit trailing `ud2` so no `syscall` inside Section 3 can ever yield
    // `seccomp_data.instruction_pointer == __rvisor_stub_code_end`.
    "ud2",

    ".globl __rvisor_stub_code_end",
    "__rvisor_stub_code_end:",
    ".popsection",

    // -----------------------------------------------------------------------
    // Dedicated raw-cloned process-lifetime spawner loop (`rseq == NULL`,
    // `robust_list == NULL`, `fs_base == 0`, all maskable signals blocked).
    // Entered with r15 = &SpawnRequest.
    // -----------------------------------------------------------------------
    ".pushsection .text,\"ax\",@progbits",
    ".p2align 4",
    ".globl __rvisor_systrap_spawner_loop",
    ".hidden __rvisor_systrap_spawner_loop",
    "__rvisor_systrap_spawner_loop:",
    ".Lsystrap_spawner_wait:",
    "mov eax, dword ptr [r15 + {REQ_STATE}]",
    "cmp eax, 1",
    "je .Lsystrap_spawner_clone",
    "mov eax, 202",                                 // SYS_FUTEX
    "mov rdi, r15",
    "mov esi, 128",                                 // FUTEX_WAIT_PRIVATE
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "jmp .Lsystrap_spawner_wait",

    ".Lsystrap_spawner_clone:",
    "mov eax, 56",                                  // SYS_CLONE
    "mov edi, 17",                                  // SIGCHLD
    "xor esi, esi",
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "jz .Lsystrap_spawner_child",

    // Parent (spawner thread): store pid/-errno, release state=0, wake caller.
    "mov qword ptr [r15 + {REQ_RESULT}], rax",
    "xor eax, eax",
    "xchg dword ptr [r15 + {REQ_STATE}], eax",
    "mov eax, 202",                                 // SYS_FUTEX
    "mov rdi, r15",
    "mov esi, 129",                                 // FUTEX_WAKE_PRIVATE
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "jmp .Lsystrap_spawner_wait",

    // Child process: pure-asm bootstrap (zero Rust code, zero glibc/rseq/TLS).
    ".Lsystrap_spawner_child:",
    // 1. PR_SET_PDEATHSIG(SIGKILL) + verify ppid == warden_pid.
    "mov eax, 157",                                 // SYS_PRCTL
    "mov edi, 1",                                   // PR_SET_PDEATHSIG
    "mov esi, 9",                                   // SIGKILL
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "jnz .Lst_child_die_101",

    "mov eax, 110",                                 // SYS_GETPPID
    "syscall",
    "movsxd rdx, dword ptr [r15 + {REQ_WARDEN_PID}]",
    "cmp rax, rdx",
    "jne .Lst_child_die_102",

    // 2. Probe a free 256 KiB slot inside X86_64_LAYOUT.stub_reserved (256 MiB stride).
    "xor r13d, r13d",
    "mov r12, qword ptr [r15 + {REQ_PROBE_START_SLOT}]",
    ".Lst_child_probe_loop:",
    "cmp r13, {STUB_BASE_PROBES}",
    "jae .Lst_child_die_103",
    "mov rax, r12",
    "add rax, r13",
    "and rax, {STUB_BASE_SLOT_MASK}",
    "shl rax, {STUB_BASE_STEP_SHIFT}",
    "mov rbp, {STUB_RESERVED_START}",
    "add rbp, rax",

    "mov eax, 9",                                   // SYS_MMAP
    "mov rdi, rbp",
    "mov rsi, {STUB_REGION_SIZE}",
    "xor edx, edx",                                 // PROT_NONE reservation
    "mov r10d, {MAP_RESERVE_FLAGS}",                // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE
    "mov r8, -1",
    "xor r9d, r9d",
    "syscall",
    "cmp rax, rbp",
    "je .Lst_child_probe_ok",
    "inc r13",
    "jmp .Lst_child_probe_loop",

    ".Lst_child_probe_ok:",
    "mov rbx, rbp",                                 // rbx = stub_base

    // 3. Map sealed PIC code RX at stub_base + STUB_CODE_OFFSET (`MAP_SHARED | MAP_FIXED`).
    //    Because `code_fd` carries `F_SEAL_WRITE`, Linux clears `VM_MAYWRITE` and rejects
    //    any guest `mprotect(..., PROT_WRITE)` with `EACCES`.
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {STUB_CODE_OFFSET}]",
    "mov rsi, {STUB_CODE_SIZE}",
    "mov edx, {PROT_RX}",
    "mov r10d, {MAP_SHARED_FIXED}",
    "movsxd r8, dword ptr [r15 + {REQ_CODE_FD}]",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {STUB_CODE_OFFSET}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_104",

    // 4. Map `MmReqPage` READ-ONLY at stub_base + MM_REQ_OFFSET (`O_RDONLY` fd -> no VM_MAYWRITE).
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {MM_REQ_OFFSET}]",
    "mov rsi, {MM_REQ_SIZE}",
    "mov edx, {PROT_R}",
    "mov r10d, {MAP_SHARED_FIXED}",
    "movsxd r8, dword ptr [r15 + {REQ_MM_REQ_FD}]",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {MM_REQ_OFFSET}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_108",

    // 5. Map RW shared-memory control block at stub_base + SHM_OFFSET.
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {SHM_OFFSET}]",
    "mov rsi, {SHM_SIZE}",
    "mov edx, {PROT_RW}",
    "mov r10d, {MAP_SHARED_FIXED}",
    "movsxd r8, dword ptr [r15 + {REQ_SHM_FD}]",
    "xor r9d, r9d",
    "syscall",
    "lea r12, [rbx + {SHM_OFFSET}]",
    "cmp rax, r12",
    "jne .Lst_child_die_105",

    // 6. Map 64 KiB sigaltstack RW at stub_base + STUB_ALTSTACK_OFFSET (4 KiB guard below).
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {ALTSTACK_OFF}]",
    "mov rsi, {ALTSTACK_SIZE}",
    "mov edx, {PROT_RW}",
    "mov r10d, {MAP_ANON_FIXED}",
    "mov r8, -1",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {ALTSTACK_OFF}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_106",

    // 7. Map 32 KiB MM/bootstrap stack RW at stub_base + STUB_MM_STACK_OFFSET (4 KiB guard below).
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {MM_STACK_OFF}]",
    "mov rsi, {MM_STACK_SIZE}",
    "mov edx, {PROT_RW}",
    "mov r10d, {MAP_ANON_FIXED}",
    "mov r8, -1",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {MM_STACK_OFF}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_107",

    // 8. Map 32 KiB vCPU bootstrap stack RW at stub_base + STUB_VCPU_BOOT_STACK_OFFSET (4 KiB guard below).
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {VCPU_BOOT_STACK_OFF}]",
    "mov rsi, {VCPU_BOOT_STACK_SIZE}",
    "mov edx, {PROT_RW}",
    "mov r10d, {MAP_ANON_FIXED}",
    "mov r8, -1",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {VCPU_BOOT_STACK_OFF}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_110",

    // 9. Record chosen `stub_base` and patch `stub_hi` / `stub_lo` offsets + `fprog.filter`
    //    in BOTH the vCPU and MM seccomp BPF templates (relative offsets pre-populated by warden).
    "mov qword ptr [r12 + {OFF_STUB_BASE}], rbx",
    "mov rax, rbx",
    "shr rax, 32",
    "mov dword ptr [r12 + {OFF_VCPU_BPF_F1_K}], eax",
    "add dword ptr [r12 + {OFF_VCPU_BPF_F3_K}], ebx",
    "add dword ptr [r12 + {OFF_VCPU_BPF_F4_K}], ebx",
    "lea rcx, [r12 + {OFF_VCPU_BPF_FILTERS}]",
    "mov qword ptr [r12 + {OFF_VCPU_BPF_FPROG_FILTER}], rcx",

    "mov dword ptr [r12 + {OFF_MM_BPF_F1_K}], eax",
    "add dword ptr [r12 + {OFF_MM_BPF_F3_K}], ebx",
    "add dword ptr [r12 + {OFF_MM_BPF_F4_K}], ebx",
    "lea rcx, [r12 + {OFF_MM_BPF_FILTERS}]",
    "mov qword ptr [r12 + {OFF_MM_BPF_FPROG_FILTER}], rcx",

    // 10. Place child socket at STUB_SOCK_FD (3) and close ALL other inherited fds
    //     including 0, 1, 2 (M4), falling back to a bounded close loop if close_range fails.
    "movsxd rdi, dword ptr [r15 + {REQ_CHILD_SOCK_FD}]",
    "cmp edi, {STUB_SOCK_FD}",
    "je .Lst_child_sock_ready",
    "mov eax, 33",                                  // SYS_DUP2
    "mov esi, {STUB_SOCK_FD}",
    "syscall",
    "test rax, rax",
    "js .Lst_child_die_109",
    ".Lst_child_sock_ready:",

    "mov eax, 3",                                   // close(0)
    "xor edi, edi",
    "syscall",
    "mov eax, 3",                                   // close(1)
    "mov edi, 1",
    "syscall",
    "mov eax, 3",                                   // close(2)
    "mov edi, 2",
    "syscall",

    "mov eax, 436",                                 // SYS_CLOSE_RANGE
    "mov edi, {STUB_SOCK_FD_NEXT}",
    "mov esi, 0xffffffff",
    "xor edx, edx",
    "syscall",
    "test rax, rax",
    "jz .Lst_child_fds_done",

    // Fallback when close_range is unavailable (ENOSYS/EPERM): close 4..max_fd_fallback
    // plus any explicitly passed fd >= max_fd_fallback.
    "mov r13d, {STUB_SOCK_FD_NEXT}",
    "mov r14d, dword ptr [r15 + {REQ_MAX_FD_FALLBACK}]",
    ".Lst_child_close_loop:",
    "cmp r13d, r14d",
    "jae .Lst_child_close_explicit",
    "mov eax, 3",                                   // SYS_CLOSE
    "mov edi, r13d",
    "syscall",
    "inc r13d",
    "jmp .Lst_child_close_loop",

    ".Lst_child_close_explicit:",
    "mov edi, dword ptr [r15 + {REQ_CODE_FD}]",
    "cmp edi, r14d",
    "jb 2f",
    "mov eax, 3",
    "syscall",
    "2:",
    "mov edi, dword ptr [r15 + {REQ_MM_REQ_FD}]",
    "cmp edi, r14d",
    "jb 3f",
    "mov eax, 3",
    "syscall",
    "3:",
    "mov edi, dword ptr [r15 + {REQ_SHM_FD}]",
    "cmp edi, r14d",
    "jb 4f",
    "mov eax, 3",
    "syscall",
    "4:",
    "mov edi, dword ptr [r15 + {REQ_PARENT_SOCK_FD}]",
    "cmp edi, r14d",
    "jb 5f",
    "mov eax, 3",
    "syscall",
    "5:",
    "mov edi, dword ptr [r15 + {REQ_CHILD_SOCK_FD}]",
    "cmp edi, r14d",
    "jb .Lst_child_fds_done",
    "mov eax, 3",
    "syscall",

    ".Lst_child_fds_done:",
    // 11. Pivot stack into stub_reserved and jump to PIC __rvisor_stub_entry(rdi = stub_base).
    "mov rax, qword ptr [r15 + {REQ_ENTRY_OFF}]",
    "add rax, rbx",
    "lea rsp, [rbx + {MM_STACK_TOP}]",
    "xor ebp, ebp",
    "mov rdi, rbx",
    "jmp rax",

    ".Lst_child_die_101: mov edi, 101; jmp .Lst_child_die",
    ".Lst_child_die_102: mov edi, 102; jmp .Lst_child_die",
    ".Lst_child_die_103: mov edi, 103; jmp .Lst_child_die",
    ".Lst_child_die_104: mov edi, 104; jmp .Lst_child_die",
    ".Lst_child_die_105: mov edi, 105; jmp .Lst_child_die",
    ".Lst_child_die_106: mov edi, 106; jmp .Lst_child_die",
    ".Lst_child_die_107: mov edi, 107; jmp .Lst_child_die",
    ".Lst_child_die_108: mov edi, 108; jmp .Lst_child_die",
    ".Lst_child_die_109: mov edi, 109; jmp .Lst_child_die",
    ".Lst_child_die_110: mov edi, 110; jmp .Lst_child_die",
    ".Lst_child_die:",
    "mov eax, 231",                                 // SYS_EXIT_GROUP
    "syscall",
    "ud2",
    ".popsection",

    MM_REQ_OFFSET = const MM_REQ_OFFSET,
    MM_REQ_SIZE = const MM_REQ_SIZE,
    SHM_OFFSET = const SHM_OFFSET,
    SHM_SIZE = const SHM_SIZE,
    STUB_RESERVED_START = const STUB_RESERVED_START,
    STUB_BASE_PROBES = const STUB_BASE_PROBES,
    STUB_BASE_SLOT_MASK = const STUB_BASE_SLOT_MASK,
    STUB_BASE_STEP_SHIFT = const STUB_BASE_STEP_SHIFT,
    STUB_REGION_SIZE = const STUB_REGION_SIZE,
    STUB_CODE_OFFSET = const STUB_CODE_OFFSET,
    STUB_CODE_SIZE = const STUB_CODE_SIZE,
    TASK_SIZE_MAX = const LINUX_TASK_SIZE_MAX,
    ALTSTACK_OFF = const STUB_ALTSTACK_OFFSET,
    ALTSTACK_SIZE = const STUB_ALTSTACK_SIZE,
    MM_STACK_OFF = const STUB_MM_STACK_OFFSET,
    MM_STACK_SIZE = const STUB_MM_STACK_SIZE,
    MM_STACK_TOP = const STUB_MM_STACK_TOP,
    VCPU_BOOT_STACK_OFF = const STUB_VCPU_BOOT_STACK_OFFSET,
    VCPU_BOOT_STACK_SIZE = const STUB_VCPU_BOOT_STACK_SIZE,
    VCPU_BOOT_STACK_TOP = const STUB_VCPU_BOOT_STACK_TOP,
    CLONE_THREAD_FLAGS = const CLONE_THREAD_FLAGS,
    STUB_SOCK_FD = const STUB_SOCK_FD,
    STUB_SOCK_FD_NEXT = const (STUB_SOCK_FD + 1),
    FP_XSTATE_MAGIC1 = const FP_XSTATE_MAGIC1,
    AUDIT_ARCH_X86_64 = const AUDIT_ARCH_X86_64,
    SYS_SECCOMP = const SYS_SECCOMP,
    X86_TRAP_PF = const X86_TRAP_PF,
    KICK_SIG = const KICK_SIG,
    KICK_SIG_MASK = const KICK_SIG_MASK,
    ONLY_KICK_UNMASKED = const ONLY_KICK_UNMASKED,
    GUEST_BLOCKED_SIGMASK = const GUEST_BLOCKED_SIGMASK,
    MAP_RESERVE_FLAGS = const MAP_RESERVE_FLAGS,
    MAP_SHARED_FIXED = const MAP_SHARED_FIXED,
    MAP_ANON_FIXED = const MAP_ANON_FIXED,
    PROT_R = const PROT_R,
    PROT_RX = const PROT_RX,
    PROT_RW = const PROT_RW,

    STATE_BOOTING = const STATE_BOOTING,
    STATE_STUB_READY = const STATE_STUB_READY,
    STATE_WARDEN_CMD = const STATE_WARDEN_CMD,
    STATE_STUB_RUNNING = const STATE_STUB_RUNNING,
    STATE_STUB_EXIT = const STATE_STUB_EXIT,
    STATE_STUB_DEAD = const STATE_STUB_DEAD,

    CMD_RESUME = const CMD_RESUME,
    CMD_MMAP = const CMD_MMAP,
    CMD_MPROTECT = const CMD_MPROTECT,
    CMD_MUNMAP = const CMD_MUNMAP,
    CMD_GET_FP = const CMD_GET_FP,
    CMD_SET_FP = const CMD_SET_FP,
    CMD_DRAIN_KICK = const CMD_DRAIN_KICK,

    EXIT_SYSCALL = const EXIT_SYSCALL,
    EXIT_FAULT = const EXIT_FAULT,
    EXIT_SIGNAL = const EXIT_SIGNAL,
    EXIT_KICKED = const EXIT_KICKED,

    UC_R8 = const UC_R8,
    UC_R9 = const UC_R9,
    UC_R10 = const UC_R10,
    UC_R11 = const UC_R11,
    UC_R12 = const UC_R12,
    UC_R13 = const UC_R13,
    UC_R14 = const UC_R14,
    UC_R15 = const UC_R15,
    UC_RDI = const UC_RDI,
    UC_RSI = const UC_RSI,
    UC_RBP = const UC_RBP,
    UC_RBX = const UC_RBX,
    UC_RDX = const UC_RDX,
    UC_RAX = const UC_RAX,
    UC_RCX = const UC_RCX,
    UC_RSP = const UC_RSP,
    UC_RIP = const UC_RIP,
    UC_EFL = const UC_EFL,
    UC_CSGSFS = const UC_CSGSFS,
    UC_ERR = const UC_ERR,
    UC_TRAPNO = const UC_TRAPNO,
    UC_FPREGS = const UC_FPREGS,
    UC_SIGMASK = const UC_SIGMASK,

    OFF_MM_SEQ = const offset_of!(MmReqPage, mm_seq),
    OFF_MM_CMD = const offset_of!(MmReqPage, mm_cmd),
    OFF_MM_SPIN_TSC = const offset_of!(MmReqPage, spin_tsc),
    OFF_MM_ARG0 = const offset_of!(MmReqPage, mm_arg0),
    OFF_MM_ARG1 = const offset_of!(MmReqPage, mm_arg1),
    OFF_MM_ARG2 = const offset_of!(MmReqPage, mm_arg2),
    OFF_MM_ARG3 = const offset_of!(MmReqPage, mm_arg3),
    OFF_MM_ARG4 = const offset_of!(MmReqPage, mm_arg4),
    MM_REQ_HAS_FSGSBASE = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, has_fsgsbase)),
    MM_REQ_SPIN_TSC = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, spin_tsc)),

    OFF_STATE = const offset_of!(ShmControl, state),
    OFF_STUB_SLEEPING = const offset_of!(ShmControl, stub_sleeping),
    OFF_WARDEN_SLEEPING = const offset_of!(ShmControl, warden_sleeping),
    OFF_CMD = const offset_of!(ShmControl, cmd),
    OFF_STUB_BASE = const offset_of!(ShmControl, stub_base),
    OFF_CACHED_FS_BASE = const offset_of!(ShmControl, cached_fs_base),
    OFF_CACHED_GS_BASE = const offset_of!(ShmControl, cached_gs_base),
    OFF_RPC_RET = const offset_of!(ShmControl, rpc_ret),
    OFF_STUB_ERR = const offset_of!(ShmControl, stub_err),
    OFF_MM_ACK_SEQ = const offset_of!(ShmControl, mm_ack_seq),
    OFF_MM_SLEEPING = const offset_of!(ShmControl, mm_sleeping),
    OFF_MM_WARDEN_SLEEPING = const offset_of!(ShmControl, mm_warden_sleeping),
    OFF_MM_RET = const offset_of!(ShmControl, mm_ret),
    OFF_MM_ERR = const offset_of!(ShmControl, mm_err),
    OFF_SIG_EXIT_KIND = const offset_of!(ShmControl, sig_exit_kind),
    OFF_SIG_SIGNO = const offset_of!(ShmControl, sig_signo),
    OFF_SIG_CODE = const offset_of!(ShmControl, sig_code),
    OFF_SIG_ADDR = const offset_of!(ShmControl, sig_addr),
    OFF_SIG_ERR = const offset_of!(ShmControl, sig_err),
    OFF_SIG_TRAPNO = const offset_of!(ShmControl, sig_trapno),
    OFF_FP_BUF = const offset_of!(ShmControl, fp_buf),
    OFF_VCPU_BPF_FPROG = const offset_of!(ShmControl, vcpu_bpf_fprog),
    OFF_VCPU_BPF_FPROG_FILTER = const (offset_of!(ShmControl, vcpu_bpf_fprog) + offset_of!(SockFprog, filter)),
    OFF_VCPU_BPF_FILTERS = const offset_of!(ShmControl, vcpu_bpf_filters),
    OFF_VCPU_BPF_F1_K = const (offset_of!(ShmControl, vcpu_bpf_filters) + core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_VCPU_BPF_F3_K = const (offset_of!(ShmControl, vcpu_bpf_filters) + 3 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_VCPU_BPF_F4_K = const (offset_of!(ShmControl, vcpu_bpf_filters) + 4 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_FPROG = const offset_of!(ShmControl, mm_bpf_fprog),
    OFF_MM_BPF_FPROG_FILTER = const (offset_of!(ShmControl, mm_bpf_fprog) + offset_of!(SockFprog, filter)),
    OFF_MM_BPF_FILTERS = const offset_of!(ShmControl, mm_bpf_filters),
    OFF_MM_BPF_F1_K = const (offset_of!(ShmControl, mm_bpf_filters) + core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F3_K = const (offset_of!(ShmControl, mm_bpf_filters) + 3 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F4_K = const (offset_of!(ShmControl, mm_bpf_filters) + 4 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),

    OFF_REGS_R15 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r15)),
    OFF_REGS_R14 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r14)),
    OFF_REGS_R13 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r13)),
    OFF_REGS_R12 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r12)),
    OFF_REGS_RBP = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rbp)),
    OFF_REGS_RBX = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rbx)),
    OFF_REGS_R11 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r11)),
    OFF_REGS_R10 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r10)),
    OFF_REGS_R9 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r9)),
    OFF_REGS_R8 = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, r8)),
    OFF_REGS_RAX = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rax)),
    OFF_REGS_RCX = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rcx)),
    OFF_REGS_RDX = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rdx)),
    OFF_REGS_RSI = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rsi)),
    OFF_REGS_RDI = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rdi)),
    OFF_REGS_ORIG_RAX = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, orig_rax)),
    OFF_REGS_RIP = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rip)),
    OFF_REGS_CS = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, cs)),
    OFF_REGS_EFLAGS = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, eflags)),
    OFF_REGS_RSP = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, rsp)),
    OFF_REGS_SS = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, ss)),
    OFF_REGS_FS_BASE = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, fs_base)),
    OFF_REGS_GS_BASE = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, gs_base)),
    OFF_REGS_DS = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, ds)),
    OFF_REGS_ES = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, es)),
    OFF_REGS_FS = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, fs)),
    OFF_REGS_GS = const (offset_of!(ShmControl, regs) + offset_of!(UserRegs, gs)),

    REQ_STATE = const offset_of!(SpawnRequest, state),
    REQ_WARDEN_PID = const offset_of!(SpawnRequest, warden_pid),
    REQ_CODE_FD = const offset_of!(SpawnRequest, code_fd),
    REQ_MM_REQ_FD = const offset_of!(SpawnRequest, mm_req_fd),
    REQ_SHM_FD = const offset_of!(SpawnRequest, shm_fd),
    REQ_PARENT_SOCK_FD = const offset_of!(SpawnRequest, parent_sock_fd),
    REQ_CHILD_SOCK_FD = const offset_of!(SpawnRequest, child_sock_fd),
    REQ_MAX_FD_FALLBACK = const offset_of!(SpawnRequest, max_fd_fallback),
    REQ_PROBE_START_SLOT = const offset_of!(SpawnRequest, probe_start_slot),
    REQ_ENTRY_OFF = const offset_of!(SpawnRequest, entry_off),
    REQ_RESULT = const offset_of!(SpawnRequest, result),
);

// ---------------------------------------------------------------------------
// Host calibration, auxv detection, and sealed read-only stub code memfd
// ---------------------------------------------------------------------------

#[inline]
fn errno_to_platform_error(errno: i32) -> PlatformError {
    match errno {
        e if e == Errno::ENOMEM.raw() => PlatformError::OutOfMemory,
        e if e == Errno::EINVAL.raw() => PlatformError::InvalidArgument,
        other => PlatformError::Backend(other),
    }
}

/// Reinterpret a raw `*const AtomicU32` field pointer (obtained via `&raw const (*base).field`)
/// as `&AtomicU32` without ever constructing an intermediate `&Parent` reference.
///
/// # Safety
/// `p` must point to a valid, properly aligned `AtomicU32` that remains mapped for `'a`.
#[inline]
unsafe fn raw_atomic<'a>(p: *const AtomicU32) -> &'a AtomicU32 {
    // SAFETY: Caller guarantees validity, alignment, and lifetime `'a`.
    unsafe { &*p }
}

/// Safely decode a stub RPC return value without ever panicking on hostile values
/// (e.g. `i64::MIN` written by an untrusted guest into `shm.rpc_ret` or `shm.mm_ret`).
#[inline]
fn decode_rpc_i64(ret: i64) -> Result<u64, PlatformError> {
    if (-4095..0).contains(&ret) {
        Err(errno_to_platform_error((-ret) as i32))
    } else if ret < 0 {
        Err(PlatformError::Backend(Errno::EIO.raw()))
    } else {
        Ok(ret as u64)
    }
}

/// Safely decode `shm.stub_err` without panicking on hostile values (e.g. `i64::MIN`).
#[inline]
fn decode_stub_dead_error(code: i64) -> PlatformError {
    let errno = if (-4095..0).contains(&code) {
        (-code) as i32
    } else {
        Errno::EIO.raw()
    };
    errno_to_platform_error(errno)
}

#[inline]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is an unprivileged x86-64 instruction with no memory operands.
    unsafe {
        asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack, preserves_flags)
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn monotonic_nanos() -> u64 {
    let Ok(ts) = sys::clock_gettime(CLOCK_MONOTONIC) else {
        return 0;
    };
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// Calibrated fixed-point TSC ticks per nanosecond (scaled by 2^16).
static TSC_TICKS_PER_NS_Q16: OnceLock<u64> = OnceLock::new();

fn tsc_ticks_per_ns_q16() -> u64 {
    *TSC_TICKS_PER_NS_Q16.get_or_init(|| {
        let t0 = monotonic_nanos();
        let c0 = rdtsc();
        // Short 200 µs spin to calibrate constant_tsc accurately without slowing startup.
        let target = t0.saturating_add(200_000);
        while monotonic_nanos() < target {
            core::hint::spin_loop();
        }
        let t1 = monotonic_nanos();
        let c1 = rdtsc();
        let dt = t1.saturating_sub(t0).max(1);
        let dc = c1.saturating_sub(c0).max(1);
        // Scale by 65536; clamp to a reasonable range (0.5 GHz..10 GHz).
        let q16 = ((dc as u128) << 16) / (dt as u128);
        (q16 as u64).clamp(32_768, 655_360)
    })
}

fn ns_to_tsc(ns: u64) -> u64 {
    if ns == 0 {
        return 0;
    }
    let q16 = tsc_ticks_per_ns_q16() as u128;
    let ticks = ((ns as u128) * q16) >> 16;
    // Clamp below 2^62 so signed wraparound arithmetic (`now - deadline < 0`) is always exact.
    u64::try_from(ticks)
        .unwrap_or(1u64 << 62)
        .clamp(1, 1u64 << 62)
}

/// Detect kernel-enabled `CR4.FSGSBASE` from `/proc/self/auxv` (`AT_HWCAP2`).
fn has_kernel_fsgsbase() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let Ok(fd) = sys::openat(
            sys::AT_FDCWD,
            b"/proc/self/auxv\0",
            sys::O_RDONLY | sys::O_CLOEXEC,
            0,
        ) else {
            return false;
        };
        let mut buf = [0u8; 512];
        let mut off = 0u64;
        let mut found = false;
        'outer: loop {
            match sys::pread64(fd, &mut buf, off) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let pair_size = 2 * core::mem::size_of::<usize>();
                    let pairs = n / pair_size;
                    if pairs == 0 {
                        break;
                    }
                    for i in 0..pairs {
                        let base = i * pair_size;
                        let key = usize::from_ne_bytes(
                            buf[base..base + core::mem::size_of::<usize>()]
                                .try_into()
                                .unwrap(),
                        );
                        let val = usize::from_ne_bytes(
                            buf[base + core::mem::size_of::<usize>()..base + pair_size]
                                .try_into()
                                .unwrap(),
                        );
                        if key == AT_NULL {
                            break 'outer;
                        }
                        if key == AT_HWCAP2 {
                            found = (val & HWCAP2_FSGSBASE) != 0;
                            break 'outer;
                        }
                    }
                    off = off.saturating_add((pairs * pair_size) as u64);
                }
            }
        }
        let _ = sys::close(fd);
        found
    })
}

/// Detect host hardware `MXCSR_MASK` via `fxsave64` so `set_fp_state` can never `#GP`.
fn host_mxcsr_mask() -> u32 {
    static CACHED: OnceLock<u32> = OnceLock::new();
    *CACHED.get_or_init(|| {
        #[repr(C, align(16))]
        struct FxBuf([u8; 512]);
        let mut buf = FxBuf([0u8; 512]);
        // SAFETY: `buf` is 16-byte aligned and 512 bytes long, matching `fxsave64`.
        unsafe {
            asm!(
                "fxsave64 [{}]",
                in(reg) buf.0.as_mut_ptr(),
                options(nostack, preserves_flags)
            );
        }
        let mask = u32::from_le_bytes([buf.0[28], buf.0[29], buf.0[30], buf.0[31]]);
        if mask == 0 {
            FpState::FALLBACK_MXCSR_MASK
        } else {
            mask
        }
    })
}

/// Allocate and size a `memfd` of `size` bytes with `flags`.
fn create_memfd(name_nul: &[u8], flags: usize, size: usize) -> Result<OwnedFd, PlatformError> {
    let raw_fd = sys::memfd_create(name_nul, flags).map_err(errno_to_platform_error)?;
    let fd = OwnedFd::new(raw_fd);
    loop {
        match sys::ftruncate(fd.as_raw_fd(), size as i64) {
            Ok(()) => break,
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
    Ok(fd)
}

/// Shared sealed read-only `memfd` holding the PIC stub assembly blob (created once per process).
///
/// Sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` BEFORE
/// any stub maps it `MAP_SHARED | PROT_READ | PROT_EXEC`, preventing any guest
/// `mprotect(..., PROT_WRITE)` (returns `EACCES`) or cross-space code injection (B1).
fn stub_code_memfd() -> Result<&'static OwnedFd, PlatformError> {
    static CODE_FD: OnceLock<OwnedFd> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());
    if let Some(fd) = CODE_FD.get() {
        return Ok(fd);
    }
    let _guard = INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(fd) = CODE_FD.get() {
        return Ok(fd);
    }

    let start = (&raw const __rvisor_stub_code_start) as usize;
    let end = (&raw const __rvisor_stub_code_end) as usize;
    let len = end.checked_sub(start).ok_or(PlatformError::Backend(0))?;
    // m3: require strict room for trailing `ud2` so a trailing `syscall` can never
    // yield `seccomp_data.instruction_pointer == stub_code_end`.
    assert!(
        len > 0 && len + 2 <= STUB_CODE_SIZE as usize,
        "stub code blob ({len} bytes) must leave room for trailing ud2 within STUB_CODE_SIZE ({STUB_CODE_SIZE})"
    );

    // Populate a private buffer and write(2) it into the memfd instead of creating a
    // temporary `MAP_SHARED | PROT_WRITE` mapping. A concurrent `fork()`/`clone()` in
    // another thread (e.g., another stub spawn or test process) can inherit a live shared
    // writable VMA and cause `F_ADD_SEALS(F_SEAL_WRITE)` to fail with `EBUSY` (errno 16).
    let mut image = vec![0xccu8; STUB_CODE_SIZE as usize];
    // SAFETY: `start..end` is immutable `.text` embedded in this binary (`len + 2 <= STUB_CODE_SIZE`).
    unsafe {
        core::ptr::copy_nonoverlapping(start as *const u8, image.as_mut_ptr(), len);
    }
    image[len] = 0x0f;
    image[len + 1] = 0x0b; // trailing `ud2`

    let fd = create_memfd(
        b"rvisor-systrap-code\0",
        sys::MFD_CLOEXEC | MFD_ALLOW_SEALING,
        STUB_CODE_SIZE as usize,
    )?;
    sys::write_all(fd.as_raw_fd(), &image).map_err(errno_to_platform_error)?;

    // Seal permanently before exposing `fd` to any stub process. Because `fd` has never
    // been mapped `MAP_SHARED | PROT_WRITE`, `i_mmap_writable == 0` is guaranteed even
    // under concurrent `fork()`/`clone()` in other threads.
    let seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL;
    // SAFETY: `fd` is a live `MFD_ALLOW_SEALING` memfd with zero writable mappings.
    sys::decode_ret(unsafe {
        sys::syscall3(
            sys::SYS_FCNTL,
            fd.as_raw_fd() as isize as usize,
            F_ADD_SEALS,
            seals,
        )
    })
    .map_err(errno_to_platform_error)?;

    let _ = CODE_FD.set(fd);
    Ok(CODE_FD.get().expect("stub code memfd initialized"))
}

fn stub_section_offsets() -> (u64, u64, u64, u64) {
    let start = (&raw const __rvisor_stub_code_start) as usize;
    let entry = (&raw const __rvisor_stub_entry) as usize;
    let mm_start = (&raw const __rvisor_stub_mm_start) as usize;
    let vcpu_start = (&raw const __rvisor_stub_vcpu_start) as usize;
    let end = (&raw const __rvisor_stub_code_end) as usize;
    assert!(entry >= start && mm_start > entry);
    assert!(vcpu_start > mm_start + 2);
    assert!(end > vcpu_start + 2);
    assert!(end - start + 2 <= STUB_CODE_SIZE as usize);
    (
        (entry - start) as u64,
        (mm_start - start) as u64,
        (vcpu_start - start) as u64,
        (end - start) as u64,
    )
}

/// Build the vCPU-thread classic BPF seccomp program for `[base + vcpu_start_off .. base + vcpu_end_off)`.
///
/// - Any syscall whose `seccomp_data.instruction_pointer` falls outside
///   `[base + vcpu_start_off + 2 .. base + vcpu_end_off)` (including guest code,
///   Section 1 bootstrap code, Section 2 MM runtime code, and trailing trap fill)
///   returns `SECCOMP_RET_TRAP` (`SIGSYS`).
/// - Any syscall inside `[base + vcpu_start_off + 2 .. base + vcpu_end_off)`
///   MUST have `arch == AUDIT_ARCH_X86_64` and `nr` in the minimal vCPU
///   allowlist (`rt_sigreturn`, `futex`, `rt_sigtimedwait`, `exit_group`, plus
///   `arch_prctl` ONLY when `!has_fsgsbase`), otherwise `SECCOMP_RET_KILL_PROCESS`.
///
/// When `base == 0`, the returned array stores relative offsets in `filters[3].k`
/// and `filters[4].k` so child bootstrap patches only `filters[1].k = stub_hi`
/// and adds `stub_lo` to `filters[3].k` and `filters[4].k`.
fn build_vcpu_bpf(
    base: u64,
    vcpu_start_off: u32,
    vcpu_end_off: u32,
    has_fsgsbase: bool,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let allowed = if has_fsgsbase {
        VCPU_ALLOWED_SYSCALLS_FSGSBASE
    } else {
        VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE
    };
    let n = allowed.len();
    let kill_idx = 8 + n;
    let trap_idx = kill_idx + 1;
    let allow_idx = trap_idx + 1;
    let total = allow_idx + 1;
    assert!(total <= MAX_BPF_INSNS);

    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let ip_lo_start = lo.wrapping_add(vcpu_start_off + 2);
    let ip_lo_end = lo.wrapping_add(vcpu_end_off);

    let mut f = [SockFilter::default(); MAX_BPF_INSNS];
    // 0: A = seccomp_data.instruction_pointer (high 32 bits)
    f[0] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_HI,
    };
    // 1: if ip_hi != stub_hi -> TRAP (3-insn fast path for all guest syscalls)
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (trap_idx - 2) as u8,
        k: hi,
    };
    // 2: A = seccomp_data.instruction_pointer (low 32 bits)
    f[2] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_LO,
    };
    // 3: if ip_lo < stub_lo + vcpu_start_off + 2 -> TRAP
    f[3] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (trap_idx - 4) as u8,
        k: ip_lo_start,
    };
    // 4: if ip_lo >= stub_lo + vcpu_end_off -> TRAP
    f[4] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (trap_idx - 5) as u8,
        jf: 0,
        k: ip_lo_end,
    };
    // 5: Inside vCPU runtime window: require AUDIT_ARCH_X86_64 else KILL_PROCESS.
    f[5] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARCH,
    };
    f[6] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 7) as u8,
        k: AUDIT_ARCH_X86_64,
    };
    // 7: A = seccomp_data.nr
    f[7] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_NR,
    };
    // 8..8+n: allowlisted vCPU runtime syscalls ONLY
    for (i, &nr) in allowed.iter().enumerate() {
        let idx = 8 + i;
        f[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (allow_idx - idx - 1) as u8,
            jf: 0,
            k: nr,
        };
    }
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    f[trap_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, total as u16)
}

/// Build the dedicated MM-thread classic BPF seccomp program for
/// `[base + mm_start_off .. base + mm_end_off)`.
///
/// The MM thread never executes guest code: ANY syscall outside
/// `[base + mm_start_off + 2 .. base + mm_end_off)`, any wrong architecture,
/// or any syscall outside `MM_ALLOWED_SYSCALLS` returns `SECCOMP_RET_KILL_PROCESS`.
fn build_mm_bpf(
    base: u64,
    mm_start_off: u32,
    mm_end_off: u32,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let m = MM_ALLOWED_SYSCALLS.len();
    let kill_idx = 8 + m;
    let allow_idx = kill_idx + 1;
    let total = allow_idx + 1;
    assert!(total <= MAX_BPF_INSNS);

    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let ip_lo_start = lo.wrapping_add(mm_start_off + 2);
    let ip_lo_end = lo.wrapping_add(mm_end_off);

    let mut f = [SockFilter::default(); MAX_BPF_INSNS];
    f[0] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_HI,
    };
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 2) as u8,
        k: hi,
    };
    f[2] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_LO,
    };
    f[3] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (kill_idx - 4) as u8,
        k: ip_lo_start,
    };
    f[4] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (kill_idx - 5) as u8,
        jf: 0,
        k: ip_lo_end,
    };
    f[5] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARCH,
    };
    f[6] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 7) as u8,
        k: AUDIT_ARCH_X86_64,
    };
    f[7] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_NR,
    };
    for (i, &nr) in MM_ALLOWED_SYSCALLS.iter().enumerate() {
        let idx = 8 + i;
        f[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (allow_idx - idx - 1) as u8,
            jf: 0,
            k: nr,
        };
    }
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, total as u16)
}

/// Pre-populate both the vCPU and MM seccomp BPF templates into `shm` before spawning a stub.
///
/// The child's pure-asm bootstrap patches only `filters[1].k = stub_hi`, adds
/// `stub_lo` to `filters[3].k` / `filters[4].k`, and sets `fprog.filter`.
fn init_seccomp_bpf_templates(shm: *mut ShmControl, has_fsgsbase: bool) {
    let (_, mm_start, vcpu_start, code_end) = stub_section_offsets();
    let (vcpu_filters, vcpu_len) =
        build_vcpu_bpf(0, vcpu_start as u32, code_end as u32, has_fsgsbase);
    let (mm_filters, mm_len) = build_mm_bpf(0, mm_start as u32, vcpu_start as u32);

    let vcpu_fprog = SockFprog {
        len: vcpu_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };
    let mm_fprog = SockFprog {
        len: mm_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };

    // SAFETY: `shm` is our writable `ShmControl` mapping, accessed before stub clone.
    unsafe {
        core::ptr::write_volatile(&raw mut (*shm).vcpu_bpf_filters, vcpu_filters);
        core::ptr::write_volatile(&raw mut (*shm).vcpu_bpf_fprog, vcpu_fprog);
        core::ptr::write_volatile(&raw mut (*shm).mm_bpf_filters, mm_filters);
        core::ptr::write_volatile(&raw mut (*shm).mm_bpf_fprog, mm_fprog);
    }
}

/// Re-open an existing memfd as `O_RDONLY | O_CLOEXEC` via `/proc/self/fd/<fd>`
/// so mapping it `MAP_SHARED | PROT_READ` in the stub clears `VM_MAYWRITE`.
/// Fails closed if `/proc/self/fd/<fd>` cannot be opened read-only.
fn open_readonly_memfd(fd: i32) -> Result<OwnedFd, PlatformError> {
    let path = format!("/proc/self/fd/{fd}\0");
    sys::openat(
        sys::AT_FDCWD,
        path.as_bytes(),
        sys::O_RDONLY | sys::O_CLOEXEC,
        0,
    )
    .map(OwnedFd::new)
    .map_err(errno_to_platform_error)
}

fn random_probe_start_slot() -> u64 {
    let mut bytes = [0u8; 8];
    if sys::getrandom(&mut bytes, 0).is_ok() {
        u64::from_ne_bytes(bytes) & STUB_BASE_SLOT_MASK
    } else {
        rdtsc() & STUB_BASE_SLOT_MASK
    }
}

fn fallback_max_close_fd() -> u32 {
    let mut rl = RLimit {
        rlim_cur: FALLBACK_MAX_FD_CAP,
        rlim_max: FALLBACK_MAX_FD_CAP,
    };
    // SAFETY: `prlimit64(0, RLIMIT_NOFILE, NULL, &mut rl)` queries current soft fd limit.
    let rc = unsafe { sys::syscall4(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, 0, (&raw mut rl) as usize) };
    if rc == 0 {
        rl.rlim_cur
            .clamp((STUB_SOCK_FD + 1) as u64, FALLBACK_MAX_FD_CAP) as u32
    } else {
        FALLBACK_MAX_FD_CAP as u32
    }
}

// ---------------------------------------------------------------------------
// Futex, pidfd, socketpair & SCM_RIGHTS helpers (warden side)
// ---------------------------------------------------------------------------

#[inline]
fn futex_wake_shared(word: &AtomicU32, count: u32) {
    // SAFETY: `word` is a 4-byte aligned live `AtomicU32` inside shared memory.
    unsafe {
        let _ = sys::syscall6(
            sys::SYS_FUTEX,
            core::ptr::from_ref(word) as usize,
            FUTEX_WAKE,
            count as usize,
            0,
            0,
            0,
        );
    }
}

/// Wait on shared `futex(FUTEX_WAIT)` with a bounded timeout so a dead stub can never hang forever.
#[inline]
fn futex_wait_timeout(word: &AtomicU32, expected: u32, timeout_ns: i64) -> i32 {
    let ts = Timespec {
        tv_sec: timeout_ns / 1_000_000_000,
        tv_nsec: timeout_ns % 1_000_000_000,
    };
    // SAFETY: `word` is a 4-byte aligned live `AtomicU32` and `ts` is a valid `Timespec`.
    match sys::decode_ret(unsafe {
        sys::syscall6(
            sys::SYS_FUTEX,
            core::ptr::from_ref(word) as usize,
            FUTEX_WAIT,
            expected as usize,
            (&raw const ts) as usize,
            0,
            0,
        )
    }) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

fn try_pidfd_open(pid: i32) -> Option<OwnedFd> {
    // SAFETY: `pidfd_open(pid, 0)` takes integer arguments and sets `O_CLOEXEC` automatically.
    sys::decode_ret(unsafe { sys::syscall2(SYS_PIDFD_OPEN, pid as isize as usize, 0) })
        .ok()
        .map(|fd| OwnedFd::new(fd as i32))
}

#[inline]
fn pidfd_send_signal(pidfd: i32, sig: i32) -> Result<(), i32> {
    // SAFETY: `pidfd_send_signal(pidfd, sig, NULL, 0)` validates the kernel process handle
    // so signals can never be delivered to a recycled PID.
    sys::decode_ret(unsafe {
        sys::syscall4(
            SYS_PIDFD_SEND_SIGNAL,
            pidfd as isize as usize,
            sig as isize as usize,
            0,
            0,
        )
    })
    .map(|_| ())
}

fn create_socketpair() -> Result<(OwnedFd, OwnedFd), PlatformError> {
    let mut sv = [-1 as c_int; 2];
    // SAFETY: `sv` is a valid writable 2-element `c_int` array.
    sys::decode_ret(unsafe {
        sys::syscall4(
            SYS_SOCKETPAIR,
            AF_UNIX,
            SOCK_SEQPACKET | SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr() as usize,
        )
    })
    .map_err(errno_to_platform_error)?;
    Ok((OwnedFd::new(sv[0]), OwnedFd::new(sv[1])))
}

fn send_fd_over_socket(sock_fd: i32, fd_to_send: i32) -> Result<(), PlatformError> {
    let mut byte = [0x55u8; 1];
    let mut iov = IoVec {
        iov_base: byte.as_mut_ptr().cast::<c_void>(),
        iov_len: 1,
    };
    let mut cmsg = CmsgFdBuf {
        cmsg_len: 20, // CMSG_LEN(sizeof(int))
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
        fd: fd_to_send,
        _pad: 0,
    };
    let msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control: (&raw mut cmsg).cast::<c_void>(),
        msg_controllen: core::mem::size_of::<CmsgFdBuf>(),
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock_fd` is a live `AF_UNIX` `SOCK_SEQPACKET` fd and `msg` points to valid stack structs.
        match sys::decode_ret(unsafe {
            sys::syscall3(
                SYS_SENDMSG,
                sock_fd as isize as usize,
                (&raw const msg) as usize,
                MSG_NOSIGNAL,
            )
        }) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(PlatformError::Backend(Errno::EIO.raw())),
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
}

fn decode_x86_fault_access(trapno: u64, err: u64) -> Access {
    if trapno != X86_TRAP_PF {
        return Access::UNKNOWN;
    }
    if (err & X86_PF_INSTR) != 0 {
        Access::EXEC
    } else if (err & X86_PF_WRITE) != 0 {
        Access::WRITE
    } else {
        Access::READ
    }
}

// ---------------------------------------------------------------------------
// Dedicated process-lifetime raw-cloned spawner thread (M4)
// ---------------------------------------------------------------------------

struct StubSpawner {
    lock: Mutex<()>,
    req: UnsafeCell<SpawnRequest>,
}

// SAFETY: Access to `req` is serialized on the caller side by `lock` and synchronized
// with the raw-cloned spawner thread via `req.state` futex Acquire/Release ordering.
unsafe impl Sync for StubSpawner {}

static STUB_SPAWNER: OnceLock<Result<&'static StubSpawner, PlatformError>> = OnceLock::new();

fn global_spawner() -> Result<&'static StubSpawner, PlatformError> {
    *STUB_SPAWNER.get_or_init(init_stub_spawner)
}

fn init_stub_spawner() -> Result<&'static StubSpawner, PlatformError> {
    // SAFETY: Private anonymous stack mapping owned for the lifetime of the warden process.
    let stack_base = unsafe {
        sys::mmap(
            0,
            SPAWNER_STACK_SIZE,
            (PROT_READ | PROT_WRITE) as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }
    .map_err(errno_to_platform_error)?;
    let stack_top = (stack_base + SPAWNER_STACK_SIZE) & !0xf;

    let spawner: &'static StubSpawner = Box::leak(Box::new(StubSpawner {
        lock: Mutex::new(()),
        req: UnsafeCell::new(SpawnRequest {
            state: AtomicU32::new(0),
            warden_pid: 0,
            code_fd: -1,
            mm_req_fd: -1,
            shm_fd: -1,
            parent_sock_fd: -1,
            child_sock_fd: -1,
            max_fd_fallback: FALLBACK_MAX_FD_CAP as u32,
            probe_start_slot: 0,
            entry_off: 0,
            result: 0,
        }),
    }));

    // Temporarily mask ALL maskable signals across raw `SYS_CLONE` so the spawner thread
    // (and every stub child it forks) starts with all maskable signals blocked from instruction 0.
    let all_masked = !0u64;
    let mut old_mask = 0u64;
    let masked = sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask)).is_ok();

    let req_ptr = spawner.req.get() as usize;
    let entry_ptr = __rvisor_systrap_spawner_loop as *const () as usize;
    let mut tid: isize;

    // SAFETY:
    // - `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`
    //   with `r8 (tls) = 0` spawns a raw kernel thread inside the current process with
    //   `rseq == NULL`, `robust_list == NULL`, `fs_base == 0`, and all signals masked.
    // - In the child thread (`rax == 0`), `rsp` is already `stack_top` and execution
    //   jumps straight to pure-asm `__rvisor_systrap_spawner_loop` with `r15 = req_ptr`.
    // - In the parent (`rax != 0`), control jumps to `2:` without clobbering registers.
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "jmp r14",
            "2:",
            inlateout("rax") sys::SYS_CLONE as isize => tid,
            in("rdi") CLONE_THREAD_FLAGS,
            in("rsi") stack_top,
            in("rdx") 0usize,
            in("r10") 0usize,
            in("r8") 0usize,
            in("r14") entry_ptr,
            in("r15") req_ptr,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }

    if masked {
        let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);
    }

    if let Err(err) = sys::decode_ret(tid) {
        // SAFETY: `stack_base` was mapped above and no spawner thread started.
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_STACK_SIZE) };
        return Err(errno_to_platform_error(err));
    }

    Ok(spawner)
}

impl StubSpawner {
    fn spawn_stub(
        &self,
        code_fd: i32,
        mm_req_fd: i32,
        shm_fd: i32,
        parent_sock_fd: i32,
        child_sock_fd: i32,
    ) -> Result<i32, PlatformError> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req_ptr = self.req.get();
        let (entry_off, _, _, _) = stub_section_offsets();

        // SAFETY: Caller holds `self.lock` and spawner thread is parked waiting for `state == 1`.
        // Raw pointer projection `&*(&raw const (*req_ptr).state)` never forms `&SpawnRequest`.
        let state_word = unsafe {
            core::ptr::write_volatile(&raw mut (*req_ptr).warden_pid, sys::getpid());
            core::ptr::write_volatile(&raw mut (*req_ptr).code_fd, code_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).mm_req_fd, mm_req_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).shm_fd, shm_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).parent_sock_fd, parent_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).child_sock_fd, child_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).max_fd_fallback, fallback_max_close_fd());
            core::ptr::write_volatile(
                &raw mut (*req_ptr).probe_start_slot,
                random_probe_start_slot(),
            );
            core::ptr::write_volatile(&raw mut (*req_ptr).entry_off, entry_off);
            core::ptr::write_volatile(&raw mut (*req_ptr).result, 0);
            raw_atomic(&raw const (*req_ptr).state)
        };

        state_word.store(1, Ordering::Release);
        sys::futex_wake_private(state_word, 1);

        while state_word.load(Ordering::Acquire) != 0 {
            sys::futex_wait_private(state_word, 1);
        }

        // SAFETY: Spawner published `state = 0` with full-barrier `xchg` after writing `result`.
        let raw_pid = unsafe { core::ptr::read_volatile(&raw const (*req_ptr).result) };
        sys::decode_ret(raw_pid)
            .map(|pid| pid as i32)
            .map_err(errno_to_platform_error)
    }
}

// ---------------------------------------------------------------------------
// Per-space stub process (B1 sealed code, B5 reap_lock + pidfd, M2 raw shm,
// RO MmReqPage + dedicated MM thread with split vCPU/MM seccomp filters)
// ---------------------------------------------------------------------------

struct StubMmapArgs {
    addr: u64,
    len: u64,
    prot: u64,
    flags: u64,
    fd: i32,
    offset: u64,
}

struct StubInner {
    /// Which vCPU's live FP state currently resides on this stub's signal stack.
    current_fp_owner: Option<VcpuId>,
    /// Monotonic sequence number of the last MM RPC submitted to Thread 0.
    mm_seq: u32,
}

struct StubProcess {
    pid: i32,
    /// Chosen base address of this stub inside `X86_64_LAYOUT.stub_reserved`.
    stub_base: u64,
    /// Kernel process handle (Linux 5.3+) preventing PID-reuse signal delivery even
    /// at the kernel level; always combined with `reap_lock`.
    pidfd: Option<OwnedFd>,
    /// Gates ALL `kill`/`pidfd_send_signal` and `wait4` operations on `pid` so
    /// `kick()`, `poll_stub_exited()`, and `terminate_and_reap()` can never race
    /// on or signal a reaped PID (B5).
    reap_lock: Mutex<bool>,
    spin_tsc: u64,
    parent_sock: OwnedFd,
    _mm_req_fd: OwnedFd,
    mm_req_ptr: *mut MmReqPage,
    _shm_fd: OwnedFd,
    shm_ptr: *mut ShmControl,
    rpc_lock: Mutex<StubInner>,
}

// SAFETY: `mm_req_ptr` and `shm_ptr` stay mapped for the lifetime of `StubProcess`;
// all non-atomic IPC accesses are serialized by `rpc_lock` and performed via raw
// volatile pointers without forming `&MmReqPage` / `&ShmControl` references.
unsafe impl Send for StubProcess {}
unsafe impl Sync for StubProcess {}

impl StubProcess {
    fn spawn(config: SeccompTrapConfig) -> Result<Self, PlatformError> {
        let code_fd = stub_code_memfd()?;
        let spawner = global_spawner()?;
        let mm_req_fd = create_memfd(b"rvisor-systrap-mmreq\0", sys::MFD_CLOEXEC, MM_REQ_SIZE)?;
        let shm_fd = create_memfd(b"rvisor-systrap-shm\0", sys::MFD_CLOEXEC, SHM_SIZE)?;

        // SAFETY: Map `mm_req_fd` RW in warden (stub maps it `PROT_READ` via `O_RDONLY` fd).
        let mm_req_raw = unsafe {
            sys::mmap(
                0,
                MM_REQ_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                mm_req_fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;
        let mm_req_ptr = mm_req_raw as *mut MmReqPage;

        // SAFETY: Map `shm_fd` RW in warden.
        let shm_raw = match unsafe {
            sys::mmap(
                0,
                SHM_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                shm_fd.as_raw_fd(),
                0,
            )
        } {
            Ok(ptr) => ptr,
            Err(e) => {
                // SAFETY: Clean up `mm_req_raw` on partial failure.
                unsafe {
                    let _ = sys::munmap(mm_req_raw, MM_REQ_SIZE);
                }
                return Err(errno_to_platform_error(e));
            }
        };
        let shm_ptr = shm_raw as *mut ShmControl;

        let (parent_sock, child_sock) = match create_socketpair() {
            Ok(pair) => pair,
            Err(e) => {
                // SAFETY: Clean up mappings on partial failure.
                unsafe {
                    let _ = sys::munmap(shm_raw, SHM_SIZE);
                    let _ = sys::munmap(mm_req_raw, MM_REQ_SIZE);
                }
                return Err(e);
            }
        };

        // Open a read-only file description for `mm_req_fd` so the stub's mapping has
        // `VM_MAYWRITE` cleared at the kernel level (fails closed if unavailable).
        let mm_req_ro = match open_readonly_memfd(mm_req_fd.as_raw_fd()) {
            Ok(fd) => fd,
            Err(e) => {
                // SAFETY: Clean up mappings on partial failure.
                unsafe {
                    let _ = sys::munmap(shm_raw, SHM_SIZE);
                    let _ = sys::munmap(mm_req_raw, MM_REQ_SIZE);
                }
                return Err(e);
            }
        };
        let child_mm_req_fd = mm_req_ro.as_raw_fd();

        let spin_tsc = ns_to_tsc(config.spin_ns);
        let has_fsgsbase = has_kernel_fsgsbase();
        let fsgsbase_u32 = u32::from(has_fsgsbase);

        // Initialize RO MM request page, RW shared control block, and both seccomp BPF templates.
        // SAFETY: Both pages are uniquely accessed by warden before `clone`.
        unsafe {
            raw_atomic(&raw const (*mm_req_ptr).mm_seq).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mm_cmd, 0);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).has_fsgsbase, fsgsbase_u32);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).spin_tsc, spin_tsc);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mm_arg0, 0);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mm_arg1, 0);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mm_arg2, 0);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mm_arg3, 0);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mm_arg4, 0);

            raw_atomic(&raw const (*shm_ptr).state).store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).stub_sleeping).store(0, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).warden_sleeping).store(0, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).mm_ack_seq).store(MM_ACK_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).mm_sleeping).store(0, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).mm_warden_sleeping).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*shm_ptr).stub_base, 0);
            core::ptr::write_volatile(&raw mut (*shm_ptr).stub_err, 0);
            core::ptr::write_volatile(&raw mut (*shm_ptr).mm_err, 0);
        }
        init_seccomp_bpf_templates(shm_ptr, has_fsgsbase);

        let pid = match spawner.spawn_stub(
            code_fd.as_raw_fd(),
            child_mm_req_fd,
            shm_fd.as_raw_fd(),
            parent_sock.as_raw_fd(),
            child_sock.as_raw_fd(),
        ) {
            Ok(pid) => pid,
            Err(e) => {
                // SAFETY: Clean up mappings on spawn failure.
                unsafe {
                    let _ = sys::munmap(shm_raw, SHM_SIZE);
                    let _ = sys::munmap(mm_req_raw, MM_REQ_SIZE);
                }
                return Err(e);
            }
        };
        // Parent no longer needs the child's socket end or the temporary RO fd.
        drop(child_sock);
        drop(mm_req_ro);

        // Open `pidfd` immediately while `pid` is owned by us and unreaped.
        let pidfd = try_pidfd_open(pid);

        let mut stub = Self {
            pid,
            stub_base: 0,
            pidfd,
            reap_lock: Mutex::new(false),
            spin_tsc,
            parent_sock,
            _mm_req_fd: mm_req_fd,
            mm_req_ptr,
            _shm_fd: shm_fd,
            shm_ptr,
            rpc_lock: Mutex::new(StubInner {
                current_fp_owner: None,
                mm_seq: 0,
            }),
        };

        // Wait until BOTH threads finish seccomp installation and enter their runtime loops:
        // - Thread 1 (vCPU) publishes `STATE_STUB_READY` after installing `vcpu_bpf_filters`.
        // - Thread 0 (MM) publishes `mm_ack_seq == 0` after installing `mm_bpf_filters`.
        if let Err(e) = stub.wait_for_stub_ready() {
            stub.terminate_and_reap();
            return Err(e);
        }
        if let Err(e) = stub.wait_for_mm_ack(0) {
            stub.terminate_and_reap();
            return Err(e);
        }

        // SAFETY: Stub published `STATE_STUB_READY` with Release semantics after writing `stub_base`.
        let stub_base = unsafe { core::ptr::read_volatile(&raw const (*stub.shm_ptr).stub_base) };
        if !X86_64_LAYOUT
            .stub_reserved
            .contains_range(stub_base, STUB_REGION_SIZE)
        {
            stub.terminate_and_reap();
            return Err(PlatformError::InvalidAddress);
        }
        stub.stub_base = stub_base;

        Ok(stub)
    }

    #[inline]
    fn mm_req_seq(&self) -> &AtomicU32 {
        // SAFETY: `mm_req_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&MmReqPage`.
        unsafe { raw_atomic(&raw const (*self.mm_req_ptr).mm_seq) }
    }

    #[inline]
    fn shm_state(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&ShmControl`.
        unsafe { raw_atomic(&raw const (*self.shm_ptr).state) }
    }

    #[inline]
    fn shm_stub_sleeping(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&ShmControl`.
        unsafe { raw_atomic(&raw const (*self.shm_ptr).stub_sleeping) }
    }

    #[inline]
    fn shm_warden_sleeping(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&ShmControl`.
        unsafe { raw_atomic(&raw const (*self.shm_ptr).warden_sleeping) }
    }

    #[inline]
    fn shm_mm_ack_seq(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&ShmControl`.
        unsafe { raw_atomic(&raw const (*self.shm_ptr).mm_ack_seq) }
    }

    #[inline]
    fn shm_mm_sleeping(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&ShmControl`.
        unsafe { raw_atomic(&raw const (*self.shm_ptr).mm_sleeping) }
    }

    #[inline]
    fn shm_mm_warden_sleeping(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&ShmControl`.
        unsafe { raw_atomic(&raw const (*self.shm_ptr).mm_warden_sleeping) }
    }

    /// Publish `STATE_WARDEN_CMD` (SeqCst) and wake vCPU thread via `FUTEX_WAKE` only if sleeping.
    #[inline]
    fn signal_cmd_to_stub(&self) {
        let state = self.shm_state();
        state.store(STATE_WARDEN_CMD, Ordering::SeqCst);
        if self.shm_stub_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(state, 1);
        }
    }

    /// Publish `next_seq` in RO `MmReqPage::mm_seq` (SeqCst) and wake MM thread only if sleeping.
    #[inline]
    fn signal_mm_to_stub(&self, next_seq: u32) {
        let seq = self.mm_req_seq();
        seq.store(next_seq, Ordering::SeqCst);
        if self.shm_mm_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(seq, 1);
        }
    }

    /// Wait (unbounded, until guest traps/kicks or stub dies) for Thread 1 to publish `STATE_STUB_EXIT`.
    ///
    /// On `STATE_STUB_DEAD` (including forged `STATE_STUB_DEAD` by a hostile guest),
    /// kills and reaps the stub immediately before returning `Err`.
    fn wait_for_guest_exit(&self) -> Result<(), PlatformError> {
        self.wait_for_state_inner(STATE_STUB_EXIT, None)
    }

    /// Bounded internal RPC wait for Thread 1 to publish `STATE_STUB_READY`.
    ///
    /// - On each 50 ms `ETIMEDOUT`, unconditionally re-issues `FUTEX_WAKE` if `state == STATE_WARDEN_CMD`,
    ///   defeating hostile guest clearing of `shm.stub_sleeping`.
    /// - Enforces [`INTERNAL_RPC_TIMEOUT_NS`]; if a compromised stub fails to reply in time
    ///   (e.g., forged `STATE_STUB_EXIT` while spinning in guest code), kills and reaps the stub
    ///   fail-closed and returns `Err(EIO)`.
    fn wait_for_stub_ready(&self) -> Result<(), PlatformError> {
        self.wait_for_state_inner(STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS))
    }

    /// Wait for Thread 1 (vCPU) to transition `shm.state` to `expected` (spin-before-futex).
    fn wait_for_state_inner(
        &self,
        expected: u32,
        max_wait_ns: Option<u64>,
    ) -> Result<(), PlatformError> {
        let state = self.shm_state();
        let warden_sleeping = self.shm_warden_sleeping();

        // Fast check before even reading TSC.
        let cur = state.load(Ordering::Acquire);
        if cur == expected {
            return Ok(());
        }
        if cur == STATE_STUB_DEAD {
            let err = self.stub_dead_error();
            self.terminate_and_reap();
            return Err(err);
        }

        // Spin phase (skipped immediately when `spin_tsc == 0`).
        if self.spin_tsc != 0 {
            let deadline = rdtsc().wrapping_add(self.spin_tsc);
            loop {
                for _ in 0..16 {
                    core::hint::spin_loop();
                    let s = state.load(Ordering::Acquire);
                    if s == expected {
                        return Ok(());
                    }
                    if s == STATE_STUB_DEAD {
                        let err = self.stub_dead_error();
                        self.terminate_and_reap();
                        return Err(err);
                    }
                }
                if rdtsc().wrapping_sub(deadline) < (1u64 << 63) {
                    break;
                }
            }
        }

        // Futex sleep phase (Dekker-ordered against stub's xchg + load).
        let wait_start_ns = max_wait_ns.map(|_| monotonic_nanos());
        loop {
            let s = state.load(Ordering::Acquire);
            if s == expected {
                return Ok(());
            }
            if s == STATE_STUB_DEAD {
                let err = self.stub_dead_error();
                self.terminate_and_reap();
                return Err(err);
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let s2 = state.load(Ordering::SeqCst);
            if s2 == expected {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if s2 == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                let err = self.stub_dead_error();
                self.terminate_and_reap();
                return Err(err);
            }

            let err = futex_wait_timeout(state, s2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            // Re-check completion immediately after wakeup so a healthy RPC returns
            // without extra `clock_gettime` calls and cannot be falsely timed out.
            let s3 = state.load(Ordering::Acquire);
            if s3 == expected {
                return Ok(());
            }
            if s3 == STATE_STUB_DEAD {
                let dead_err = self.stub_dead_error();
                self.terminate_and_reap();
                return Err(dead_err);
            }

            // m3 + B1: on `ETIMEDOUT` or `EINTR`, check stub exit and unconditionally
            // wake Thread 1 if our command is still unconsumed (`stub_sleeping = 0` defense).
            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                if s3 == STATE_WARDEN_CMD {
                    futex_wake_shared(state, 1);
                }
            }

            // B2: unconditional deadline check regardless of `err` (`ETIMEDOUT`, `EINTR`,
            // `EAGAIN` from hostile SHM state toggling, or `0` from `FUTEX_WAKE` spam).
            if let (Some(limit_ns), Some(start_ns)) = (max_wait_ns, wait_start_ns)
                && monotonic_nanos().saturating_sub(start_ns) >= limit_ns
            {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Bounded internal RPC wait for Thread 0 (MM) to publish `shm.mm_ack_seq == expected_seq`.
    ///
    /// - On every 50 ms `ETIMEDOUT` or `EINTR`, unconditionally re-issues `FUTEX_WAKE` on
    ///   `mm_req.mm_seq`, defeating hostile guest clearing of `shm.mm_sleeping = 0` (B1).
    /// - Unconditionally enforces [`INTERNAL_RPC_TIMEOUT_NS`] across all futex outcomes
    ///   (`ETIMEDOUT`, `EINTR`, `EAGAIN` toggle, `FUTEX_WAKE` spam); on expiry, kills
    ///   and reaps the stub fail-closed and returns `Err(EIO)` (B2).
    fn wait_for_mm_ack(&self, expected_seq: u32) -> Result<(), PlatformError> {
        let ack = self.shm_mm_ack_seq();
        let state = self.shm_state();
        let warden_sleeping = self.shm_mm_warden_sleeping();

        if ack.load(Ordering::Acquire) == expected_seq {
            return Ok(());
        }
        if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
            let err = self.stub_dead_error();
            self.terminate_and_reap();
            return Err(err);
        }

        if self.spin_tsc != 0 {
            let deadline = rdtsc().wrapping_add(self.spin_tsc);
            loop {
                for _ in 0..16 {
                    core::hint::spin_loop();
                    if ack.load(Ordering::Acquire) == expected_seq {
                        return Ok(());
                    }
                    if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
                        let err = self.stub_dead_error();
                        self.terminate_and_reap();
                        return Err(err);
                    }
                }
                if rdtsc().wrapping_sub(deadline) < (1u64 << 63) {
                    break;
                }
            }
        }

        let wait_start_ns = monotonic_nanos();
        loop {
            let cur = ack.load(Ordering::Acquire);
            if cur == expected_seq {
                return Ok(());
            }
            if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
                let err = self.stub_dead_error();
                self.terminate_and_reap();
                return Err(err);
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let cur2 = ack.load(Ordering::SeqCst);
            if cur2 == expected_seq {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if state.load(Ordering::SeqCst) == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                let err = self.stub_dead_error();
                self.terminate_and_reap();
                return Err(err);
            }

            let err = futex_wait_timeout(ack, cur2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            if ack.load(Ordering::Acquire) == expected_seq {
                return Ok(());
            }
            if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
                let dead_err = self.stub_dead_error();
                self.terminate_and_reap();
                return Err(dead_err);
            }

            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                // B1: unconditionally wake Thread 0 even if a hostile guest cleared `mm_sleeping`.
                futex_wake_shared(self.mm_req_seq(), 1);
            }

            // B2: unconditional deadline check regardless of `err` (`ETIMEDOUT`, `EINTR`,
            // `EAGAIN` toggle, or `FUTEX_WAKE` spam).
            if monotonic_nanos().saturating_sub(wait_start_ns) >= INTERNAL_RPC_TIMEOUT_NS {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    fn stub_dead_error(&self) -> PlatformError {
        // SAFETY: Stub wrote `stub_err` before publishing `STATE_STUB_DEAD`.
        let code = unsafe { core::ptr::read_volatile(&raw const (*self.shm_ptr).stub_err) };
        decode_stub_dead_error(code)
    }

    /// Send `sig` to the stub child under `reap_lock` (using `pidfd_send_signal` when
    /// available) so a signal can never be delivered to a reaped or reused PID (B5).
    ///
    /// Thread 0 (MM) keeps all maskable signals permanently blocked (`-1`), so
    /// process-directed `KICK_SIG (64)` is delivered exclusively to Thread 1 (vCPU).
    fn send_signal(&self, sig: i32) -> Result<(), i32> {
        let reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return Err(Errno::ESRCH.raw());
        }
        if let Some(ref pidfd) = self.pidfd {
            pidfd_send_signal(pidfd.as_raw_fd(), sig)
        } else {
            sys::kill(self.pid, sig)
        }
    }

    /// Non-blocking check whether the stub child has exited; reaps under `reap_lock` (B5).
    fn poll_stub_exited(&self) -> bool {
        let mut reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return true;
        }
        match sys::wait4(self.pid, sys::WNOHANG) {
            Ok((rc, _)) if rc == self.pid => {
                *reaped = true;
                true
            }
            Err(e) if e == Errno::ECHILD.raw() => {
                *reaped = true;
                true
            }
            _ => false,
        }
    }

    fn write_resume_cmd(&self, guest_regs: &UserRegs) {
        // SAFETY: Caller holds `rpc_lock` and stub is parked waiting for a command.
        // Uses raw volatile pointers exclusively — never `&mut ShmControl` (M2).
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).regs, *guest_regs);
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).cmd, CMD_RESUME);
        }
    }

    fn read_exit_state(&self) -> (UserRegs, u32, i32, i32, u64, u64, u64) {
        // SAFETY: Stub published `STATE_STUB_EXIT` with Release semantics after writing
        // `regs` and `sig_*`; raw volatile reads avoid forming shared references over IPC memory.
        unsafe {
            (
                core::ptr::read_volatile(&raw const (*self.shm_ptr).regs),
                core::ptr::read_volatile(&raw const (*self.shm_ptr).sig_exit_kind),
                core::ptr::read_volatile(&raw const (*self.shm_ptr).sig_signo),
                core::ptr::read_volatile(&raw const (*self.shm_ptr).sig_code),
                core::ptr::read_volatile(&raw const (*self.shm_ptr).sig_addr),
                core::ptr::read_volatile(&raw const (*self.shm_ptr).sig_err),
                core::ptr::read_volatile(&raw const (*self.shm_ptr).sig_trapno),
            )
        }
    }

    fn rpc_mmap_locked(
        &self,
        guard: &mut StubInner,
        req: StubMmapArgs,
    ) -> Result<(), PlatformError> {
        let prev_seq = guard.mm_seq;
        let next_seq = prev_seq.wrapping_add(1);
        // Reset `mm_ack_seq` to `prev_seq != next_seq` while Thread 1 is parked under `rpc_lock`,
        // defeating any pre-written `mm_ack_seq` left in RW SHM by a hostile guest.
        self.shm_mm_ack_seq().store(prev_seq, Ordering::Relaxed);
        // SAFETY: Caller holds `rpc_lock`; Thread 0 is parked waiting on `mm_req.mm_seq != prev_seq`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).mm_ret, -(Errno::EIO.raw() as i64));
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_cmd, CMD_MMAP);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg0, req.addr);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg1, req.len);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg2, req.prot);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg3, req.flags);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg4, req.offset);
        }
        send_fd_over_socket(self.parent_sock.as_raw_fd(), req.fd)?;
        guard.mm_seq = next_seq;
        self.signal_mm_to_stub(next_seq);
        self.wait_for_mm_ack(next_seq)?;
        // SAFETY: Thread 0 published `mm_ack_seq == next_seq` with full barrier after writing `mm_ret`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*self.shm_ptr).mm_ret) };
        let mapped = decode_rpc_i64(ret)?;
        if mapped != req.addr {
            return Err(PlatformError::InvalidAddress);
        }
        Ok(())
    }

    fn rpc_mprotect_locked(
        &self,
        guard: &mut StubInner,
        addr: u64,
        len: u64,
        prot: u64,
    ) -> Result<(), PlatformError> {
        let prev_seq = guard.mm_seq;
        let next_seq = prev_seq.wrapping_add(1);
        self.shm_mm_ack_seq().store(prev_seq, Ordering::Relaxed);
        // SAFETY: Caller holds `rpc_lock`; Thread 0 is parked waiting on `mm_req.mm_seq != prev_seq`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).mm_ret, -(Errno::EIO.raw() as i64));
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_cmd, CMD_MPROTECT);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg0, addr);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg1, len);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg2, prot);
        }
        guard.mm_seq = next_seq;
        self.signal_mm_to_stub(next_seq);
        self.wait_for_mm_ack(next_seq)?;
        // SAFETY: Thread 0 published `mm_ack_seq == next_seq` after writing `mm_ret`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*self.shm_ptr).mm_ret) };
        decode_rpc_i64(ret)?;
        Ok(())
    }

    fn rpc_munmap_locked(
        &self,
        guard: &mut StubInner,
        addr: u64,
        len: u64,
    ) -> Result<(), PlatformError> {
        let prev_seq = guard.mm_seq;
        let next_seq = prev_seq.wrapping_add(1);
        self.shm_mm_ack_seq().store(prev_seq, Ordering::Relaxed);
        // SAFETY: Caller holds `rpc_lock`; Thread 0 is parked waiting on `mm_req.mm_seq != prev_seq`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).mm_ret, -(Errno::EIO.raw() as i64));
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_cmd, CMD_MUNMAP);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg0, addr);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg1, len);
        }
        guard.mm_seq = next_seq;
        self.signal_mm_to_stub(next_seq);
        self.wait_for_mm_ack(next_seq)?;
        // SAFETY: Thread 0 published `mm_ack_seq == next_seq` after writing `mm_ret`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*self.shm_ptr).mm_ret) };
        decode_rpc_i64(ret)?;
        Ok(())
    }

    fn rpc_get_fp_locked(&self, _guard: &mut StubInner) -> Result<FpState, PlatformError> {
        // SAFETY: Caller holds `rpc_lock` and Thread 1 is parked in command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).cmd, CMD_GET_FP);
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).rpc_ret, 0);
        }
        self.signal_cmd_to_stub();
        self.wait_for_stub_ready()?;
        // SAFETY: Stub published `STATE_STUB_READY` after writing `fp_buf`.
        let (ret, fp_bytes) = unsafe {
            (
                core::ptr::read_volatile(&raw const (*self.shm_ptr).rpc_ret),
                core::ptr::read_volatile(&raw const (*self.shm_ptr).fp_buf),
            )
        };
        decode_rpc_i64(ret)?;
        Ok(FpState::from_le_bytes(&fp_bytes))
    }

    fn rpc_set_fp_locked(&self, _guard: &mut StubInner, fp: &FpState) -> Result<(), PlatformError> {
        let mut sanitized = *fp;
        sanitized.sanitize_mxcsr();
        sanitized.mxcsr &= host_mxcsr_mask();
        sanitized._reserved = [0; 12];
        sanitized.sw_reserved = [0; 12];
        // SAFETY: Caller holds `rpc_lock` and Thread 1 is parked in command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).fp_buf, sanitized.to_le_bytes());
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).cmd, CMD_SET_FP);
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).rpc_ret, 0);
        }
        self.signal_cmd_to_stub();
        self.wait_for_stub_ready()?;
        // SAFETY: Stub published `STATE_STUB_READY` after writing `rpc_ret`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*self.shm_ptr).rpc_ret) };
        decode_rpc_i64(ret)?;
        Ok(())
    }

    fn rpc_drain_kick_locked(&self, _guard: &mut StubInner) -> Result<(), PlatformError> {
        // SAFETY: Caller holds `rpc_lock` and Thread 1 is parked in command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).cmd, CMD_DRAIN_KICK);
            core::ptr::write_volatile(&raw mut (*self.shm_ptr).rpc_ret, 0);
        }
        self.signal_cmd_to_stub();
        self.wait_for_stub_ready()?;
        Ok(())
    }

    /// Kill (`SIGKILL`) and synchronously reap (`wait4`) the stub child under `reap_lock`. Idempotent (B5).
    fn terminate_and_reap(&self) {
        let mut reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return;
        }
        if let Some(ref pidfd) = self.pidfd {
            let _ = pidfd_send_signal(pidfd.as_raw_fd(), SIGKILL);
        } else {
            let _ = sys::kill(self.pid, SIGKILL);
        }
        loop {
            match sys::wait4(self.pid, 0) {
                Ok((rc, _)) if rc == self.pid => break,
                Err(e) if e == Errno::EINTR.raw() => continue,
                _ => break,
            }
        }
        *reaped = true;
    }
}

impl Drop for StubProcess {
    fn drop(&mut self) {
        self.terminate_and_reap();
        // SAFETY: `shm_ptr` and `mm_req_ptr` came from successful `mmap`s owned by `StubProcess`.
        unsafe {
            let _ = sys::munmap(self.shm_ptr as usize, SHM_SIZE);
            let _ = sys::munmap(self.mm_req_ptr as usize, MM_REQ_SIZE);
        }
    }
}

// ---------------------------------------------------------------------------
// Per-vCPU state (movable across OS threads, race-free kick under contention)
// ---------------------------------------------------------------------------

struct VcpuKickState {
    /// True if a kick is pending (either pre-latched before `run()` or fired during `run()`).
    pending: bool,
    /// True while a thread is currently inside `Platform::run` for this vCPU.
    running: bool,
    /// Stub currently executing this vCPU. Populated ONLY after acquiring `stub.rpc_lock`
    /// and ALWAYS cleared before releasing `stub.rpc_lock` (B5 + M1).
    active_stub: Option<Arc<StubProcess>>,
}

struct VcpuInner {
    fp: FpState,
    fp_dirty_to_stub: bool,
    live_space: Option<SpaceId>,
}

struct VcpuState {
    /// Lock order: `stub.rpc_lock` -> `vcpu.kick_mu` -> `stub.reap_lock`.
    kick_mu: Mutex<VcpuKickState>,
    /// Leaf lock: never acquires any other lock while held.
    inner: Mutex<VcpuInner>,
}

impl VcpuState {
    fn new() -> Self {
        Self {
            kick_mu: Mutex::new(VcpuKickState {
                pending: false,
                running: false,
                active_stub: None,
            }),
            inner: Mutex::new(VcpuInner {
                fp: FpState::default_user(),
                fp_dirty_to_stub: false,
                live_space: None,
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// SeccompTrapPlatform
// ---------------------------------------------------------------------------

/// White-box virtual layout of a live stub process inside `stub_reserved`.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StubLayout {
    pub stub_base: u64,
    pub code_start: u64,
    pub mm_code_start: u64,
    pub vcpu_code_start: u64,
    pub code_end: u64,
    pub code_map_end: u64,
    pub mm_req_addr: u64,
    pub shm_addr: u64,
    pub has_fsgsbase: bool,
}

/// Linux x86-64 `SECCOMP_RET_TRAP` execution platform implementing [`Platform`].
pub struct SeccompTrapPlatform {
    registry: Arc<BackingRegistry>,
    config: SeccompTrapConfig,
    next_space_id: AtomicU64,
    next_vcpu_id: AtomicU32,
    spaces: RwLock<HashMap<SpaceId, Arc<StubProcess>>>,
    vcpus: RwLock<HashMap<VcpuId, Arc<VcpuState>>>,
}

impl SeccompTrapPlatform {
    /// Create a new x86-64 [`SeccompTrapPlatform`] with the global
    /// [`BackingRegistry`] and default [`SeccompTrapConfig`] (`spin_ns = 50_000`).
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), SeccompTrapConfig::default())
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] with a custom [`SeccompTrapConfig`].
    pub fn with_config(config: SeccompTrapConfig) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), config)
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(registry, SeccompTrapConfig::default())
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] using a specific
    /// [`BackingRegistry`] and [`SeccompTrapConfig`].
    pub fn with_registry_and_config(
        registry: Arc<BackingRegistry>,
        config: SeccompTrapConfig,
    ) -> Result<Self, PlatformError> {
        // Guest 4 KiB `X86_64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != X86_64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        // Warm up sealed stub code memfd, raw-cloned spawner, TSC calibration,
        // MXCSR mask, and FSGSBASE capability once up front.
        let _ = stub_code_memfd()?;
        let _ = global_spawner()?;
        if config.spin_ns != 0 {
            let _ = tsc_ticks_per_ns_q16();
        }
        let _ = host_mxcsr_mask();
        let _ = has_kernel_fsgsbase();

        Ok(Self {
            registry,
            config,
            next_space_id: AtomicU64::new(1),
            next_vcpu_id: AtomicU32::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
        })
    }

    /// Return the active [`SeccompTrapConfig`].
    pub fn config(&self) -> SeccompTrapConfig {
        self.config
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Return the OS PID of the stub process backing `space`, if it is still alive.
    pub fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        let guard = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(&space).map(|s| s.pid)
    }

    /// Return the exact stub virtual layout and PIC section boundaries for `space`.
    /// Intended for white-box sandbox-boundary and adversarial tests.
    #[doc(hidden)]
    pub fn debug_stub_layout(&self, space: SpaceId) -> Option<StubLayout> {
        let stub = {
            let guard = self
                .spaces
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.get(&space).cloned()?
        };
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        Some(StubLayout {
            stub_base: stub.stub_base,
            code_start: stub.stub_base + STUB_CODE_OFFSET,
            mm_code_start: stub.stub_base + mm_off,
            vcpu_code_start: stub.stub_base + vcpu_off,
            code_end: stub.stub_base + end_off,
            code_map_end: stub.stub_base + STUB_CODE_SIZE,
            mm_req_addr: stub.stub_base + MM_REQ_OFFSET,
            shm_addr: stub.stub_base + SHM_OFFSET,
            has_fsgsbase: has_kernel_fsgsbase(),
        })
    }

    fn get_space(&self, space: SpaceId) -> Result<Arc<StubProcess>, PlatformError> {
        let guard = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(&space)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn get_vcpu(&self, vcpu: VcpuId) -> Result<Arc<VcpuState>, PlatformError> {
        let guard = self
            .vcpus
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }
}

impl Drop for SeccompTrapPlatform {
    fn drop(&mut self) {
        // Kill and synchronously reap all remaining stub processes.
        let remaining: Vec<Arc<StubProcess>> = {
            let mut guard = self
                .spaces
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().map(|(_, s)| s).collect()
        };
        for stub in remaining {
            stub.terminate_and_reap();
        }
    }
}

impl Platform for SeccompTrapPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: FXSAVE_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let stub = Arc::new(StubProcess::spawn(self.config)?);
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        let mut spaces = self
            .spaces
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spaces.insert(id, stub);
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let removed = {
            let mut spaces = self
                .spaces
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            spaces.remove(&space)
        };
        let Some(stub) = removed else {
            return Err(PlatformError::InvalidArgument);
        };

        // If a vCPU's live FP state sits on this stub's signal stack, pull it out before killing.
        // Skip the RPC immediately if the stub is already dead/reaped; otherwise `rpc_get_fp_locked`
        // enforces `INTERNAL_RPC_TIMEOUT_NS` so a hostile guest can never wedge teardown (B2).
        let owner_to_save = {
            let mut inner = stub
                .rpc_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let owner = inner.current_fp_owner.take();
            let can_pull = owner.is_some()
                && stub.shm_state().load(Ordering::Acquire) != STATE_STUB_DEAD
                && !stub.poll_stub_exited();
            let fp_opt = if can_pull {
                stub.rpc_get_fp_locked(&mut inner).ok()
            } else {
                None
            };
            (owner, fp_opt)
        };
        if let (Some(vcpu_id), Some(fp)) = owner_to_save
            && let Ok(vcpu) = self.get_vcpu(vcpu_id)
        {
            let mut vi = vcpu
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if vi.live_space == Some(space) {
                if !vi.fp_dirty_to_stub {
                    vi.fp = fp;
                }
                vi.live_space = None;
            }
        }

        stub.terminate_and_reap();
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let mut vcpus = self
            .vcpus
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = if cfg.id.0 != 0 {
            if vcpus.contains_key(&cfg.id) {
                return Err(PlatformError::InvalidArgument);
            }
            cfg.id
        } else {
            loop {
                let cand = VcpuId(self.next_vcpu_id.fetch_add(1, Ordering::Relaxed));
                if cand.0 != 0 && !vcpus.contains_key(&cand) {
                    break cand;
                }
            }
        };
        vcpus.insert(id, Arc::new(VcpuState::new()));
        Ok(id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let removed = {
            let mut vcpus = self
                .vcpus
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vcpus.remove(&vcpu)
        };
        let Some(state) = removed else {
            return Err(PlatformError::InvalidArgument);
        };
        let live_space = state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_space
            .take();
        if let Some(space_id) = live_space
            && let Ok(stub) = self.get_space(space_id)
        {
            let mut inner = stub
                .rpc_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.current_fp_owner == Some(vcpu) {
                inner.current_fp_owner = None;
            }
        }
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        // Keep `resolved._fd_guard` alive across `sendmsg(SCM_RIGHTS)` and the stub `mmap` RPC!
        let resolved = resolve_map_source(&self.registry, &X86_64_LAYOUT, at, src)?;
        let linux_prot = prot_to_linux(prot) as u64;
        let linux_flags = resolved.flags as u64;

        let mut inner = stub
            .rpc_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = stub.rpc_mmap_locked(
            &mut inner,
            StubMmapArgs {
                addr: at.start,
                len: at.len,
                prot: linux_prot,
                flags: linux_flags,
                fd: resolved.fd,
                offset: resolved.file_offset,
            },
        );
        drop(resolved);
        res
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        let mut inner = stub
            .rpc_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        stub.rpc_mprotect_locked(&mut inner, at.start, at.len, prot_to_linux(prot) as u64)
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        let mut inner = stub
            .rpc_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        stub.rpc_munmap_locked(&mut inner, at.start, at.len)
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        let stub = self.get_space(space)?;

        // 1. Mark vCPU running & consume pre-latched kick BEFORE blocking on `stub.rpc_lock`
        //    (without publishing `active_stub` yet, preventing cross-vCPU spurious kicks — M1).
        {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ks.running {
                return Err(PlatformError::InvalidArgument);
            }
            if ks.pending {
                ks.pending = false;
                return Ok(Exit::Kicked);
            }
            ks.running = true;
        }
        struct RunningGuard<'a>(&'a VcpuState);
        impl Drop for RunningGuard<'_> {
            fn drop(&mut self) {
                let mut ks = self
                    .0
                    .kick_mu
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                ks.active_stub = None;
                ks.running = false;
            }
        }
        let _running_guard = RunningGuard(&vcpu_state);

        // 2. Validate guest registers before touching the stub (M3):
        //    - Reject non-canonical / >= TASK_SIZE_MAX `fs_base` or `gs_base` cleanly.
        if regs.fs_base >= LINUX_TASK_SIZE_MAX || regs.gs_base >= LINUX_TASK_SIZE_MAX {
            return Err(PlatformError::InvalidArgument);
        }
        //    - Non-canonical or kernel `rip` raises `#GP` (`SIGSEGV`, `SI_KERNEL`, `addr=0`).
        if !is_canonical_user_addr(regs.rip) {
            return Ok(Exit::Signal(SignalInfo {
                signo: SIGSEGV,
                code: SI_KERNEL,
                addr: 0,
            }));
        }
        //    - `rip` inside Rule H2 `stub_reserved` is unmapped from the guest's perspective.
        if X86_64_LAYOUT.stub_reserved.contains(regs.rip) {
            return Ok(Exit::Fault {
                addr: regs.rip,
                access: Access::EXEC,
            });
        }

        // 3. B6 fix: pull `vcpu`'s live FP state from any previous space BEFORE acquiring
        //    `stub.rpc_lock` so two `rpc_lock`s are never held simultaneously!
        self.pull_fp_from_other_space(vcpu, &vcpu_state, space)?;

        // 4. Execute inside target `stub`.
        self.run_in_stub(vcpu, &vcpu_state, space, &stub, regs)
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let sz = FXSAVE_FP_LAYOUT.size as usize;
        if out.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let (live_space, dirty, cached_fp) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.live_space, vi.fp_dirty_to_stub, vi.fp)
        };

        let fp = if let Some(space_id) = live_space
            && !dirty
            && let Ok(stub) = self.get_space(space_id)
        {
            let mut inner = stub
                .rpc_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.current_fp_owner == Some(vcpu) {
                let live_fp = stub.rpc_get_fp_locked(&mut inner)?;
                vcpu_state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .fp = live_fp;
                live_fp
            } else {
                vcpu_state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .fp
            }
        } else {
            cached_fp
        };

        out[..sz].copy_from_slice(&fp.to_le_bytes());
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let sz = FXSAVE_FP_LAYOUT.size as usize;
        if data.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let fp_arr: &[u8; FpState::FXSAVE_SIZE] = data[..sz]
            .try_into()
            .map_err(|_| PlatformError::InvalidArgument)?;
        let mut fp = FpState::from_le_bytes(fp_arr);
        fp.sanitize_mxcsr();
        fp.mxcsr &= host_mxcsr_mask();
        fp._reserved = [0; 12];
        fp.sw_reserved = [0; 12];

        let mut vi = vcpu_state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vi.fp = fp;
        vi.fp_dirty_to_stub = true;
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        // Hold `kick_mu` across `stub.send_signal(KICK_SIG)` (lock order: `kick_mu` -> `reap_lock`)
        // so `run()` exit + `rpc_drain_kick_locked()` can never run before `KICK_SIG` is enqueued,
        // and `stub.send_signal()` under `reap_lock` + `pidfd` can never signal a reaped PID (B5 + M1).
        let mut ks = vcpu_state
            .kick_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ks.pending {
            return Ok(());
        }
        ks.pending = true;
        if let Some(ref stub) = ks.active_stub {
            match stub.send_signal(KICK_SIG) {
                Ok(()) => {}
                Err(e) if e == Errno::ESRCH.raw() => {}
                Err(e) => return Err(errno_to_platform_error(e)),
            }
        }
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

impl SeccompTrapPlatform {
    /// Pull `vcpu`'s live FP state out of a different space BEFORE acquiring the target
    /// space's `rpc_lock`, eliminating AB-BA deadlocks during concurrent A<->B migrations (B6).
    fn pull_fp_from_other_space(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        let (dirty, prev_space) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.fp_dirty_to_stub, vi.live_space)
        };
        if dirty {
            return Ok(());
        }
        let Some(other_space) = prev_space else {
            return Ok(());
        };
        if other_space == target_space {
            return Ok(());
        }
        let Ok(other_stub) = self.get_space(other_space) else {
            return Ok(());
        };

        let pulled_opt = {
            let mut other_inner = other_stub
                .rpc_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if other_inner.current_fp_owner == Some(vcpu) {
                let pulled = other_stub.rpc_get_fp_locked(&mut other_inner)?;
                other_inner.current_fp_owner = None;
                Some(pulled)
            } else {
                None
            }
        };

        if let Some(pulled) = pulled_opt {
            let mut vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if vi.live_space == Some(other_space) {
                if !vi.fp_dirty_to_stub {
                    vi.fp = pulled;
                }
                vi.live_space = None;
            }
        }
        Ok(())
    }

    fn run_in_stub(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &Arc<StubProcess>,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let mut inner = stub
            .rpc_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Re-check pending kick immediately after acquiring `stub.rpc_lock` (M1).
        {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ks.pending {
                ks.pending = false;
                return Ok(Exit::Kicked);
            }
        }

        // Lazily synchronize FP state on target `stub` ONLY on vCPU switch or explicit `set_fp_state`.
        self.sync_fp_on_target_stub(vcpu, vcpu_state, space, stub, &mut inner)?;

        // Publish `active_stub` ONLY now that we own `stub.rpc_lock` and are entering the stub;
        // re-check `pending` atomically under `kick_mu` so no kick during FP sync is ever lost (M1).
        {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ks.pending {
                ks.pending = false;
                return Ok(Exit::Kicked);
            }
            ks.active_stub = Some(Arc::clone(stub));
        }

        // Prepare sanitized guest registers in shared memory.
        let mut guest_regs = *regs;
        guest_regs.eflags =
            eflags::sanitize_for_sigreturn(eflags::DEFAULT_USER_EFLAGS, guest_regs.eflags);
        guest_regs.cs = USER_CS;
        guest_regs.ss = USER_DS;
        guest_regs.ds = USER_DS;
        guest_regs.es = USER_DS;

        stub.write_resume_cmd(&guest_regs);
        stub.signal_cmd_to_stub();
        let wait_res = stub.wait_for_guest_exit();

        let result = match wait_res {
            Ok(()) => {
                let (out_regs, exit_kind, signo, code, addr, err, trapno) = stub.read_exit_state();
                *regs = out_regs;
                match exit_kind {
                    EXIT_SYSCALL => Ok(Exit::Syscall),
                    EXIT_FAULT => Ok(Exit::Fault {
                        addr,
                        access: decode_x86_fault_access(trapno, err),
                    }),
                    EXIT_SIGNAL => Ok(Exit::Signal(SignalInfo { signo, code, addr })),
                    EXIT_KICKED => Ok(Exit::Kicked),
                    _ => {
                        // Invalid `sig_exit_kind` indicates corrupted/forged SHM; kill fail-closed.
                        stub.terminate_and_reap();
                        Err(PlatformError::Backend(Errno::EIO.raw()))
                    }
                }
            }
            Err(e) => Err(e),
        };

        // Clear `active_stub` BEFORE releasing `stub.rpc_lock` (B5 + M1).
        // If `kick()` raced with a non-Kicked exit, leave `ks.pending = true` so the next `run()`
        // returns `Exit::Kicked` and drain any queued `KICK_SIG (64)` on this stub before releasing `rpc_lock`.
        let kick_fired = {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ks.active_stub = None;
            let was_pending = ks.pending;
            if matches!(result, Ok(Exit::Kicked)) {
                ks.pending = false;
            }
            was_pending
        };

        if kick_fired && !matches!(result, Ok(Exit::Kicked)) && result.is_ok() {
            let _ = stub.rpc_drain_kick_locked(&mut inner);
        }

        result
    }

    fn sync_fp_on_target_stub(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
        inner: &mut StubInner,
    ) -> Result<(), PlatformError> {
        let current_owner = inner.current_fp_owner;
        let (dirty, fp_to_load) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.fp_dirty_to_stub, vi.fp)
        };

        // Hot path: same vCPU, same space, FP untouched by warden -> zero syscalls, zero copies!
        if current_owner == Some(vcpu) && !dirty {
            return Ok(());
        }

        // 1. If a DIFFERENT vCPU currently owns this stub's FPU, save its live FP state first.
        if let Some(other_id) = current_owner
            && other_id != vcpu
        {
            let saved = stub.rpc_get_fp_locked(inner)?;
            inner.current_fp_owner = None;
            if let Ok(other_vcpu) = self.get_vcpu(other_id) {
                let mut ovi = other_vcpu
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if ovi.live_space == Some(space) {
                    if !ovi.fp_dirty_to_stub {
                        ovi.fp = saved;
                    }
                    ovi.live_space = None;
                }
            }
        }

        // 2. Push `vcpu`'s FP state into this stub (overwriting `xstate_bv = 3` cleanly).
        if dirty || inner.current_fp_owner != Some(vcpu) {
            stub.rpc_set_fp_locked(inner, &fp_to_load)?;
        }

        inner.current_fp_owner = Some(vcpu);
        let mut vi = vcpu_state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vi.fp = fp_to_load;
        vi.fp_dirty_to_stub = false;
        vi.live_space = Some(space);
        Ok(())
    }
}

// Keep unused-signal-constant warnings away while documenting handled signal set.
const _: [i32; 7] = [SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG];

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact classic-BPF evaluator matching Linux `seccomp_run_filters` for `seccomp_data`.
    fn eval_bpf(prog: &[SockFilter], nr: u32, arch: u32, ip: u64) -> u32 {
        let mut acc: u32 = 0;
        let mut pc: usize = 0;
        let ip_lo = ip as u32;
        let ip_hi = (ip >> 32) as u32;
        loop {
            let insn = prog[pc];
            match insn.code {
                BPF_LD_W_ABS => {
                    acc = match insn.k {
                        SECCOMP_DATA_NR => nr,
                        SECCOMP_DATA_ARCH => arch,
                        SECCOMP_DATA_IP_LO => ip_lo,
                        SECCOMP_DATA_IP_HI => ip_hi,
                        other => panic!("unexpected BPF_LD_W_ABS offset {other}"),
                    };
                    pc += 1;
                }
                BPF_JMP_JEQ_K => {
                    pc += 1 + if acc == insn.k {
                        insn.jt as usize
                    } else {
                        insn.jf as usize
                    };
                }
                BPF_JMP_JGE_K => {
                    pc += 1 + if acc >= insn.k {
                        insn.jt as usize
                    } else {
                        insn.jf as usize
                    };
                }
                BPF_RET_K => return insn.k,
                other => panic!("unexpected BPF opcode {other:#x}"),
            }
        }
    }

    #[test]
    fn decode_rpc_i64_and_stub_dead_error_handle_hostile_extremes() {
        assert_eq!(decode_rpc_i64(0), Ok(0));
        assert_eq!(decode_rpc_i64(1), Ok(1));
        assert_eq!(decode_rpc_i64(i64::MAX), Ok(i64::MAX as u64));
        assert_eq!(
            decode_rpc_i64(-(Errno::ENOMEM.raw() as i64)),
            Err(PlatformError::OutOfMemory)
        );
        assert_eq!(
            decode_rpc_i64(-(Errno::EINVAL.raw() as i64)),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(decode_rpc_i64(-1), Err(PlatformError::Backend(1)));
        assert_eq!(decode_rpc_i64(-4095), Err(PlatformError::Backend(4095)));
        assert_eq!(
            decode_rpc_i64(-4096),
            Err(PlatformError::Backend(Errno::EIO.raw()))
        );
        assert_eq!(
            decode_rpc_i64(i64::MIN),
            Err(PlatformError::Backend(Errno::EIO.raw()))
        );

        assert_eq!(
            decode_stub_dead_error(-(Errno::ENOMEM.raw() as i64)),
            PlatformError::OutOfMemory
        );
        assert_eq!(
            decode_stub_dead_error(-(Errno::EINVAL.raw() as i64)),
            PlatformError::InvalidArgument
        );
        assert_eq!(
            decode_stub_dead_error(0),
            PlatformError::Backend(Errno::EIO.raw())
        );
        assert_eq!(
            decode_stub_dead_error(123),
            PlatformError::Backend(Errno::EIO.raw())
        );
        assert_eq!(
            decode_stub_dead_error(-4096),
            PlatformError::Backend(Errno::EIO.raw())
        );
        assert_eq!(
            decode_stub_dead_error(i64::MIN),
            PlatformError::Backend(Errno::EIO.raw())
        );
    }

    #[test]
    fn drain_kick_loop_drains_multiple_queued_rt_kicks_in_one_rpc() {
        let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let stub = plat.get_space(space).expect("get_space");

        // Enqueue 3 real-time KICK_SIG (64) signals on the parked stub (Linux queues all 3
        // without coalescing), then invoke `rpc_drain_kick_locked` ONCE.
        for _ in 0..3 {
            stub.send_signal(KICK_SIG).expect("send KICK_SIG");
        }
        {
            let mut inner = stub
                .rpc_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stub.rpc_drain_kick_locked(&mut inner)
                .expect("rpc_drain_kick_locked");
        }

        // Now run a single guest `SYS_GETPID`; if any of the 3 queued `KICK_SIG` instances
        // survived `.Lst_cmd_drain_kick_loop`, `run()` would return `Exit::Kicked` instead!
        use rvisor_kernel_core::Host;
        let host = crate::LinuxHost::with_registry(plat.registry());
        let mem = host.alloc_backing(4096).expect("alloc_backing");
        let code_va = 0x00d0_0000u64;
        // mov eax, 39 (SYS_GETPID); syscall
        let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `mem.base` points to 4096 writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), mem.base as *mut u8, code.len());
        }
        plat.map(
            space,
            GuestRange::new(code_va, 4096),
            MapSource::Extents(rvisor_kernel_core::ExtentRun {
                region: mem.id,
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let mut regs =
            <rvisor_kernel_arch::x86_64::X86_64 as rvisor_kernel_arch::Arch>::init_user_regs(
                code_va,
                code_va + 4096,
            );
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Syscall),
            "all 3 queued SIGRTMAX (64) kicks must be drained in a single CMD_DRAIN_KICK RPC"
        );
        assert_eq!(regs.orig_rax, 39);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release_region");
    }

    #[test]
    fn vcpu_bpf_enforces_exact_ip_bounds_and_disallows_mm_syscalls() {
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (17u64 << STUB_BASE_STEP_SHIFT);

        for has_fsgsbase in [true, false] {
            let (mut f, len) = build_vcpu_bpf(0, vcpu_off as u32, end_off as u32, has_fsgsbase);
            // Simulate exact child bootstrap patching.
            f[1].k = (stub_base >> 32) as u32;
            f[3].k = f[3].k.wrapping_add(stub_base as u32);
            f[4].k = f[4].k.wrapping_add(stub_base as u32);
            let prog = &f[..len as usize];

            let vcpu_start = stub_base + vcpu_off;
            let vcpu_end = stub_base + end_off;

            // Outside vCPU window -> ALWAYS SECCOMP_RET_TRAP (even for allowed nrs or foreign arch):
            // - normal guest RIP
            assert_eq!(
                eval_bpf(prog, 39, AUDIT_ARCH_X86_64, 0x0040_0002),
                SECCOMP_RET_TRAP
            );
            assert_eq!(
                eval_bpf(prog, 15, AUDIT_ARCH_X86_64, 0x0040_0002),
                SECCOMP_RET_TRAP
            );
            // - foreign arch (e.g. int 0x80) in guest code -> TRAP (routed to Exit::Signal(SIGSYS))
            assert_eq!(
                eval_bpf(prog, 1, 0x4000_0003, 0x0040_0002),
                SECCOMP_RET_TRAP
            );
            // - Section 1 bootstrap code and Section 2 MM code -> TRAP (never allowed!)
            assert_eq!(
                eval_bpf(prog, 9, AUDIT_ARCH_X86_64, stub_base + 16),
                SECCOMP_RET_TRAP
            );
            assert_eq!(
                eval_bpf(prog, 9, AUDIT_ARCH_X86_64, stub_base + mm_off + 8),
                SECCOMP_RET_TRAP
            );
            // - Exact off-by-one boundary checks around [vcpu_start + 2 .. vcpu_end):
            //   A 2-byte `syscall` starting at `vcpu_start - 1` yields IP = `vcpu_start + 1`.
            assert_eq!(
                eval_bpf(prog, 15, AUDIT_ARCH_X86_64, vcpu_start),
                SECCOMP_RET_TRAP
            );
            assert_eq!(
                eval_bpf(prog, 15, AUDIT_ARCH_X86_64, vcpu_start + 1),
                SECCOMP_RET_TRAP
            );
            assert_eq!(
                eval_bpf(prog, 15, AUDIT_ARCH_X86_64, vcpu_end),
                SECCOMP_RET_TRAP
            );
            assert_eq!(
                eval_bpf(prog, 15, AUDIT_ARCH_X86_64, vcpu_end + 1),
                SECCOMP_RET_TRAP
            );
            // - Trailing trap-fill page inside STUB_CODE_SIZE -> TRAP
            assert_eq!(
                eval_bpf(prog, 15, AUDIT_ARCH_X86_64, stub_base + STUB_CODE_SIZE - 4),
                SECCOMP_RET_TRAP
            );
            // - High-32-bit alias (same ip_lo, wrong ip_hi) -> TRAP
            assert_eq!(
                eval_bpf(prog, 15, AUDIT_ARCH_X86_64, (vcpu_start + 8) ^ (1u64 << 32)),
                SECCOMP_RET_TRAP
            );

            // Inside [vcpu_start + 2 .. vcpu_end):
            for ip in [vcpu_start + 2, vcpu_start + 16, vcpu_end - 1] {
                // Allowed vCPU runtime syscalls:
                for &nr in &[15u32, 202, 128, 231] {
                    assert_eq!(
                        eval_bpf(prog, nr, AUDIT_ARCH_X86_64, ip),
                        SECCOMP_RET_ALLOW,
                        "expected ALLOW for vCPU nr={nr} at ip={ip:#x}"
                    );
                }
                // `arch_prctl (158)` allowed ONLY when !has_fsgsbase:
                assert_eq!(
                    eval_bpf(prog, 158, AUDIT_ARCH_X86_64, ip),
                    if has_fsgsbase {
                        SECCOMP_RET_KILL_PROCESS
                    } else {
                        SECCOMP_RET_ALLOW
                    }
                );
                // MM / fd / exec / prctl syscalls MUST kill the process immediately:
                for &forbidden in &[3u32, 9, 10, 11, 39, 47, 56, 59, 157, 257] {
                    assert_eq!(
                        eval_bpf(prog, forbidden, AUDIT_ARCH_X86_64, ip),
                        SECCOMP_RET_KILL_PROCESS,
                        "expected KILL_PROCESS for forbidden vCPU nr={forbidden} at ip={ip:#x}"
                    );
                }
                // Wrong architecture inside vCPU window -> KILL_PROCESS:
                assert_eq!(
                    eval_bpf(prog, 15, 0x4000_0003, ip),
                    SECCOMP_RET_KILL_PROCESS
                );
            }
        }
    }

    #[test]
    fn mm_bpf_enforces_exact_ip_bounds_and_kills_on_any_violation() {
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (2049u64 << STUB_BASE_STEP_SHIFT);

        let (mut f, len) = build_mm_bpf(0, mm_off as u32, vcpu_off as u32);
        f[1].k = (stub_base >> 32) as u32;
        f[3].k = f[3].k.wrapping_add(stub_base as u32);
        f[4].k = f[4].k.wrapping_add(stub_base as u32);
        let prog = &f[..len as usize];

        let mm_start = stub_base + mm_off;
        let mm_end = stub_base + vcpu_off;

        // Anywhere outside [mm_start + 2 .. mm_end) -> KILL_PROCESS (never TRAP, never ALLOW):
        for ip in [
            0x0040_0002,
            stub_base + 16,
            mm_start,
            mm_start + 1,
            mm_end,
            mm_end + 8,
            stub_base + end_off - 4,
            (mm_start + 8) ^ (1u64 << 32),
        ] {
            assert_eq!(
                eval_bpf(prog, 9, AUDIT_ARCH_X86_64, ip),
                SECCOMP_RET_KILL_PROCESS,
                "MM filter must KILL_PROCESS outside MM window at ip={ip:#x}"
            );
        }

        // Inside [mm_start + 2 .. mm_end):
        for ip in [mm_start + 2, mm_start + 16, mm_end - 1] {
            for &nr in MM_ALLOWED_SYSCALLS {
                assert_eq!(eval_bpf(prog, nr, AUDIT_ARCH_X86_64, ip), SECCOMP_RET_ALLOW);
            }
            for &forbidden in &[0u32, 1, 15, 56, 59, 128, 157, 158, 257] {
                assert_eq!(
                    eval_bpf(prog, forbidden, AUDIT_ARCH_X86_64, ip),
                    SECCOMP_RET_KILL_PROCESS
                );
            }
            assert_eq!(eval_bpf(prog, 9, 0x4000_0003, ip), SECCOMP_RET_KILL_PROCESS);
        }
    }
}
