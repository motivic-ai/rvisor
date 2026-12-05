//! Linux x86-64 `systrap` virtual address layout, shared-memory ABI structs,
//! compile-time layout assertions, host calibration, and sealed stub-code memfd.

use core::arch::asm;
use core::mem::offset_of;
use core::sync::atomic::AtomicU32;
use std::sync::{Mutex, OnceLock};

use rvisor_kernel_abi::signal::{SIGBUS, SIGFPE, SIGILL, SIGKILL, SIGSEGV, SIGSYS, SIGTRAP};
use rvisor_kernel_arch::x86_64::{FpState, USERTRAP_TABLE, UserRegs, X86_64_LAYOUT};
use rvisor_kernel_core::{Access, PlatformError};

use super::super::common::{
    CmsgFdBuf, F_ADD_SEALS, F_SEAL_GROW, F_SEAL_SEAL, F_SEAL_SHRINK, F_SEAL_WRITE,
    FALLBACK_MAX_FD_CAP, MAP_ANON_FIXED, MAX_MM_RANGE_RPC_LEN, MFD_ALLOW_SEALING, MsgHdr,
    RLIMIT_NOFILE, RLimit, SockFilter, SockFprog, create_memfd, errno_to_platform_error,
    monotonic_nanos, open_readonly_memfd,
};
use super::stub_asm::{
    __rvisor_stub_code_end, __rvisor_stub_code_start, __rvisor_stub_entry, __rvisor_stub_mm_start,
    __rvisor_stub_vcpu_futex_ret, __rvisor_stub_vcpu_start,
};
use crate::host::OwnedFd;
use crate::sys::{self, MAP_NORESERVE};
use crate::xsave::HostXsave;

// ---------------------------------------------------------------------------
// Stub virtual address layout inside X86_64_LAYOUT.stub_reserved
// ---------------------------------------------------------------------------

/// Base of `X86_64_LAYOUT.stub_reserved` (`[0x7f00_0000_0000, 0x8000_0000_0000)` = 1 TiB).
pub(super) const STUB_RESERVED_START: u64 = X86_64_LAYOUT.stub_reserved.start;
/// 256 MiB stride (`1 << 28`) across the 1 TiB `stub_reserved` window (4096 aligned slots).
pub(super) const STUB_BASE_STEP_SHIFT: u32 = 28;
pub(super) const STUB_BASE_STEP: u64 = 1u64 << STUB_BASE_STEP_SHIFT;
pub(super) const STUB_BASE_SLOTS: u64 = 4096;
pub(super) const STUB_BASE_SLOT_MASK: u64 = STUB_BASE_SLOTS - 1;
/// Probe across every 256 MiB slot in `stub_reserved` before giving up.
pub(super) const STUB_BASE_PROBES: u64 = STUB_BASE_SLOTS;

/// Maximum number of vCPU stub threads in one stub process.
pub(super) const MAX_VCPU_THREADS: u64 = 256;

/// Sealed read+exec PIC stub code mapping (`+0x00000..+0x04000`).
pub(super) const STUB_CODE_OFFSET: u64 = 0x0_0000;
pub(super) const STUB_CODE_SIZE: u64 = 0x0_4000;
/// Stub read-only MM request & immutable config page (`+0x04000..+0x05000`).
pub(super) const MM_REQ_OFFSET: u64 = 0x0_4000;
pub(super) const MM_REQ_SIZE: usize = 0x0_1000;
/// Warden-only mapping of the MM reply memfd (never mapped in the stub).
pub(super) const MM_REPLY_SIZE: usize = 0x1000;
/// 4 KiB `PROT_NONE` guard (`+0x05000`), then the 32 KiB MM-thread stack (`+0x06000..+0x0e000`),
/// followed by a 4 KiB `PROT_NONE` guard (`+0x0e000`).
pub(super) const STUB_MM_STACK_OFFSET: u64 = 0x0_6000;
pub(super) const STUB_MM_STACK_SIZE: u64 = 0x0_8000;
pub(super) const STUB_MM_STACK_TOP: u64 = STUB_MM_STACK_OFFSET + STUB_MM_STACK_SIZE;
/// RW process-wide shared page: MM response channel and MM-thread BPF template (`+0x0f000..+0x10000`).
/// Sits immediately before [`VCPU_SHM_OFFSET`] so both share a single `rw_shm_fd` memfd mapping.
pub(super) const PROC_SHM_OFFSET: u64 = 0x0_f000;
pub(super) const PROC_SHM_SIZE: usize = 0x0_1000;
/// Per-thread RW shared pages, one 4 KiB [`VcpuShm`] per vCPU slot (`+0x10000..+0x110000`).
pub(super) const VCPU_SHM_OFFSET: u64 = 0x1_0000;
pub(super) const VCPU_SHM_STRIDE: u64 = 0x1000;
pub(super) const VCPU_SHM_SIZE: usize = (MAX_VCPU_THREADS * VCPU_SHM_STRIDE) as usize;
/// Consolidated RW shared-memory memfd size (`ProcShm` + `VcpuShm` array, `+0x0f000..+0x110000`).
pub(super) const RW_SHM_SIZE: usize = PROC_SHM_SIZE + VCPU_SHM_SIZE;
/// Per-thread 64 KiB strides (4 KiB guard + 60 KiB `sigaltstack`), slot `i` at
/// `+ALTSTACK_OFFSET + i * ALTSTACK_STRIDE`,
/// above a 64 KiB `PROT_NONE` gap. The signal handler derives its slot from `rsp`.
pub(super) const ALTSTACK_OFFSET: u64 = 0x12_0000;
pub(super) const ALTSTACK_SHIFT: u32 = 16;
pub(super) const ALTSTACK_STRIDE: u64 = 1 << ALTSTACK_SHIFT;
pub(super) const ALTSTACK_ARRAY_SIZE: u64 = MAX_VCPU_THREADS * ALTSTACK_STRIDE;
/// `PROT_NONE` page at the bottom of every altstack stride (the altstack is the 60 KiB above).
pub(super) const ALTSTACK_GUARD: u64 = 0x1000;
/// Per-site usertrap trampolines (`UT_SLOT_BYTES` each), above a 64 KiB `PROT_NONE` gap.
/// Mapped read+exec from the per-space usertrap memfd on the first patch.
pub(super) const UT_TRAMP_OFFSET: u64 = ALTSTACK_OFFSET + ALTSTACK_ARRAY_SIZE + 0x1_0000;
/// Total virtual footprint of one stub process inside `stub_reserved`.
pub(super) const STUB_REGION_SIZE: u64 = UT_TRAMP_OFFSET + UT_TRAMP_SIZE;

// ---------------------------------------------------------------------------
// Syscall-site patching (`usertrap`)
// ---------------------------------------------------------------------------

/// One 8-byte jump-table slot per patched site in [`USERTRAP_TABLE`].
pub(super) const UT_SLOTS: u64 = (USERTRAP_TABLE.end - USERTRAP_TABLE.start) / 8;
/// Per-site trampoline: `movabs rcx, (nr << 48) | (site + 7)` + `jmp rel32 ut_entry` + pad.
pub(super) const UT_SLOT_BYTES: u64 = 16;
pub(super) const UT_TRAMP_SIZE: u64 = UT_SLOTS * UT_SLOT_BYTES;
/// Pages of stub-private patched text one space can hold at once.
pub(super) const UT_POOL_PAGES: u64 = 512;
/// Usertrap memfd layout: jump table, trampolines, then the patched-page pool.
pub(super) const UT_MEM_TRAMP_OFF: u64 = USERTRAP_TABLE.end - USERTRAP_TABLE.start;
pub(super) const UT_MEM_POOL_OFF: u64 = UT_MEM_TRAMP_OFF + UT_TRAMP_SIZE;
pub(super) const UT_MEM_SIZE: u64 = UT_MEM_POOL_OFF + UT_POOL_PAGES * 4096;
/// Stub fd number of the usertrap memfd (below the backing-fd cache).
pub(super) const UT_FD: u64 = 15;
/// Top of the patched path's small stack inside the thread's own [`VcpuShm`] page.
pub(super) const UT_STACK_TOP: u64 = VCPU_SHM_STRIDE;
/// Largest FP image `VcpuShm::fp_buf` holds: x87 through AVX-512, PKRU and AMX `XTILECFG`
/// (2816 bytes) fit; components ending above it are left out of the image.
pub(super) const FP_BUF_MAX: usize = 3072;
/// Entries of `MmReqPage::fp_ranges` (`HostXsave::guest_ranges`).
pub(super) const FP_RANGES: usize = 6;
/// `test r11, imm32` mask: zero iff `r11` is a page offset inside the `VcpuShm` array.
pub(super) const UT_SHM_OFF_MASK: i64 = !((MAX_VCPU_THREADS - 1) << 12) as i64;
/// Highest syscall number a patched site may carry (encoded in bits 48..64 of `rcx`).
pub(super) const UT_MAX_NR: u32 = 0xffff;
pub(super) const UT_RET_MASK: u64 = (1 << 48) - 1;

const _: () = {
    assert!(USERTRAP_TABLE.start >> 16 == 0x06 && (USERTRAP_TABLE.end - 1) >> 16 == 0x06);
    assert!(UT_SHM_OFF_MASK as i32 as i64 == UT_SHM_OFF_MASK);
    assert!(MAX_VCPU_THREADS.is_power_of_two());
};

/// Exclusive 47-bit Linux x86-64 `TASK_SIZE_MAX` (`(1 << 47) - 4096`).
pub(super) const LINUX_TASK_SIZE_MAX: u64 = 0x0000_7fff_ffff_f000;

/// Fixed file descriptor number inside the stub process for the Unix socketpair.
pub(super) const STUB_SOCK_FD: i32 = 3;
/// Fixed stub fd of the MM reply memfd: Thread 0 `pwrite64`s each MM status byte into it.
/// The stub never maps it, so guest code cannot write it.
pub(super) const STUB_REPLY_FD: i32 = 4;

/// First stub fd number of the backing-fd cache (fds `FD_CACHE_BASE..+FD_CACHE_SLOTS`).
pub(super) const FD_CACHE_BASE: u64 = 16;
pub(super) const FD_CACHE_SLOTS: usize = 64;

/// Raw-cloned spawner thread stack size (16 KiB).
pub(super) const SPAWNER_STACK_SIZE: usize = 16 * 1024;
/// `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`.
pub(super) const CLONE_THREAD_FLAGS: usize = sys::CLONE_VM
    | sys::CLONE_FS
    | sys::CLONE_FILES
    | sys::CLONE_SIGHAND
    | sys::CLONE_THREAD
    | sys::CLONE_SETTLS;
/// Exact flags the MM thread uses to clone vCPU threads (`fs_base` stays `0`, exit signal `0`);
/// the MM-thread filter allows `clone` with these flags only.
pub(super) const VCPU_CLONE_FLAGS: usize =
    sys::CLONE_VM | sys::CLONE_FS | sys::CLONE_FILES | sys::CLONE_SIGHAND | sys::CLONE_THREAD;

// Exhaustively verify every candidate slot inside `X86_64_LAYOUT.stub_reserved` at compile time:
// - strictly within `stub_reserved` and below `LINUX_TASK_SIZE_MAX`,
// - high 32 bits constant across `[code_start, code_end]` (so seccomp `ip_lo` never wraps 32 bits!),
// - guard pages strictly non-overlapping inside `STUB_REGION_SIZE`.
const _: () = {
    assert!(STUB_CODE_OFFSET == 0);
    assert!(STUB_CODE_OFFSET + STUB_CODE_SIZE == MM_REQ_OFFSET);
    assert!(MM_REQ_OFFSET + (MM_REQ_SIZE as u64) + 0x1000 == STUB_MM_STACK_OFFSET);
    assert!(STUB_MM_STACK_TOP + 0x1000 == PROC_SHM_OFFSET);
    assert!(PROC_SHM_OFFSET + (PROC_SHM_SIZE as u64) == VCPU_SHM_OFFSET);
    assert!(RW_SHM_SIZE == PROC_SHM_SIZE + VCPU_SHM_SIZE);
    assert!(VCPU_SHM_OFFSET + (VCPU_SHM_SIZE as u64) + 0x1_0000 == ALTSTACK_OFFSET);
    assert!(ALTSTACK_OFFSET.is_multiple_of(ALTSTACK_STRIDE));
    assert!(STUB_REGION_SIZE <= STUB_BASE_STEP);
    assert!(UT_TRAMP_OFFSET.is_multiple_of(0x1000));
    assert!(MAX_VCPU_THREADS <= 0xf_ffff);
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
// x86-64-specific MM opcodes, exit kind, and Linux x86-64 ABI constants
// ---------------------------------------------------------------------------

// x86-64 MM-thread opcodes 8..=12 (shifted by +1 vs arm64 because `CMD_CLONE_VCPU` is 8).
pub(super) const CMD_CLONE_VCPU: u32 = 8;
pub(super) const CMD_MMAP_INSTALL: u32 = 9;
pub(super) const CMD_MMAP_FD: u32 = 10;
pub(super) const CMD_CLOSE: u32 = 11;
/// Batched `mprotect`: applies `mm_arg0` (`<= MAX_MPROTECT_BATCH`) entries from
/// `MmReqPage::mprotect_batch` in one MM-thread RPC.
pub(super) const MM_CMD_MPROTECT_BATCH: u32 = 12;
/// Maximum `mprotect` entries carried in one [`MmReqPage`] batch RPC (`128 * 24 = 3072` bytes).
pub(super) const MAX_MPROTECT_BATCH: usize = 128;

/// A syscall that entered through a patched site (no `SIGSYS`).
pub(super) const EXIT_SYSCALL_PATCHED: u32 = 5;

const SYS_PRLIMIT64: usize = 302;
pub(super) const MAP_ANON_FIXED_NORESERVE: u32 = MAP_ANON_FIXED | MAP_NORESERVE;

/// The pieces a range goes to the stub in: ascending, back to back, none longer than
/// [`MAX_MM_RANGE_RPC_LEN`], and one empty piece for an empty range.
pub(super) fn mm_range_pieces(addr: u64, len: u64) -> impl Iterator<Item = (u64, u64)> {
    let mut done = 0;
    let mut sent_any = false;
    core::iter::from_fn(move || {
        if sent_any && done == len {
            return None;
        }
        sent_any = true;
        let piece = (len - done).min(MAX_MM_RANGE_RPC_LEN);
        let at = addr + done;
        done += piece;
        Some((at, piece))
    })
}

const AT_NULL: usize = 0;
const AT_HWCAP2: usize = 26;
const HWCAP2_FSGSBASE: usize = 1 << 1;

/// x86-64 page fault trap vector (`#PF`).
pub(super) const X86_TRAP_PF: u64 = 14;
/// x86-64 `#PF` error code bit 1: fault caused by a write access.
const X86_PF_WRITE: u64 = 1 << 1;
/// x86-64 `#PF` error code bit 4: fault caused by an instruction fetch (NX).
const X86_PF_INSTR: u64 = 1 << 4;

/// Asynchronous vCPU kick signal (`SIGRTMAX = 64`).
///
/// Using `SIGRTMAX (64)` ensures every synchronous fault/trap signal
/// (`SIGILL=4`, `SIGTRAP=5`, `SIGBUS=7`, `SIGFPE=8`, `SIGSEGV=11`, `SIGSYS=31`)
/// has BOTH `SYNCHRONOUS_MASK` priority AND a strictly lower signal number than
/// `KICK_SIG`, so an asynchronous kick can never preempt a synchronous fault or
/// syscall trap.
pub(super) const KICK_SIG: i32 = 64;
pub(super) const KICK_SIG_MASK: u64 = 1u64 << ((KICK_SIG - 1) as u32);

/// Process-directed signal that starts a freshly cloned vCPU thread (`SIGRTMAX - 1`).
///
/// Blocked on every thread except a new vCPU thread waiting in `rt_sigsuspend`, so the
/// kernel can deliver it only there. Guest code cannot send signals, and the handler
/// dispatches on the kernel-supplied signal number, never on shared memory.
pub(super) const BOOT_SIG: i32 = 63;
const BOOT_SIG_MASK: u64 = 1u64 << ((BOOT_SIG - 1) as u32);
/// `rt_sigsuspend` mask of a booting vCPU thread: only `BOOT_SIG` unmasked.
pub(super) const ONLY_BOOT_UNMASKED: u64 = !BOOT_SIG_MASK;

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
pub(super) const GUEST_BLOCKED_SIGMASK: u64 = !TRAPPED_SIGMASK;

/// Bitmask of signals skipped in `.Lst_reset_sig_loop`:
/// - `SIGKILL (9)` and `SIGSTOP (19)` cannot be caught or changed.
/// - `TRAPPED_SIGMASK | BOOT_SIG_MASK` (`{4, 5, 7, 8, 11, 31, 63, 64}`) are
///   immediately overwritten by `.Lst_install_sigact`.
pub(super) const RESET_SIG_SKIP_MASK: u64 =
    TRAPPED_SIGMASK | BOOT_SIG_MASK | (1u64 << (SIGKILL - 1)) | (1u64 << (19 - 1));

const _: () = {
    // Enforce signal-number ordering so every synchronous trap signal beats KICK_SIG.
    assert!(KICK_SIG == 64);
    assert!(TRAPPED_SIGMASK & BOOT_SIG_MASK == 0);
    assert!(RESET_SIG_SKIP_MASK.count_ones() == 10);
    assert!(KICK_SIG > SIGSYS);
    assert!(SIGSYS > SIGSEGV);
    assert!(SIGSEGV > SIGFPE);
    assert!(SIGFPE > SIGBUS);
    assert!(SIGBUS > SIGTRAP);
    assert!(SIGTRAP > SIGILL);
};

// Linux x86-64 `ucontext_t` byte offsets (verified against uapi/asm/ucontext.h & sys/ucontext.h).
pub(super) const UC_R8: usize = 40;
pub(super) const UC_R9: usize = 48;
pub(super) const UC_R10: usize = 56;
pub(super) const UC_R11: usize = 64;
pub(super) const UC_R12: usize = 72;
pub(super) const UC_R13: usize = 80;
pub(super) const UC_R14: usize = 88;
pub(super) const UC_R15: usize = 96;
pub(super) const UC_RDI: usize = 104;
pub(super) const UC_RSI: usize = 112;
pub(super) const UC_RBP: usize = 120;
pub(super) const UC_RBX: usize = 128;
pub(super) const UC_RDX: usize = 136;
pub(super) const UC_RAX: usize = 144;
pub(super) const UC_RCX: usize = 152;
pub(super) const UC_RSP: usize = 160;
pub(super) const UC_RIP: usize = 168;
pub(super) const UC_EFL: usize = 176;
pub(super) const UC_CSGSFS: usize = 184;
pub(super) const UC_ERR: usize = 192;
pub(super) const UC_TRAPNO: usize = 200;
pub(super) const UC_FPREGS: usize = 224;
pub(super) const UC_SIGMASK: usize = 296;

pub(super) const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
pub(super) const MAX_BPF_INSNS: usize = 64;
/// Maximum instructions in the standalone slot-0 vCPU BPF filter (16 with `arch_prctl`).
pub(super) const MAX_SLOT0_VCPU_BPF_INSNS: usize = 16;

pub(super) const SYS_RECVFROM_NR: u32 = 45;
pub(super) const SYS_CLONE_NR: u32 = 56;
pub(super) const SYS_PWRITE64_NR: u32 = 18;
pub(super) const SYS_PRCTL_NR: u32 = 157;
pub(super) const PR_SET_SECCOMP: u32 = 22;

/// Minimal syscall allowlist for the vCPU thread when `FSGSBASE` is active
/// (no `mmap`, `mprotect`, `munmap`, `recvmsg`, `close`, or `arch_prctl`).
pub(super) const VCPU_ALLOWED_SYSCALLS_FSGSBASE: &[u32] = &[
    15,  // rt_sigreturn
    202, // futex
    128, // rt_sigtimedwait (drain raced KICK_SIG)
    231, // exit_group
];

/// Minimal syscall allowlist for the vCPU thread when `FSGSBASE` is unavailable
/// (adds `arch_prctl` only for TLS base switching; still zero MM/fd syscalls).
pub(super) const VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE: &[u32] = &[
    15,  // rt_sigreturn
    202, // futex
    128, // rt_sigtimedwait (drain raced KICK_SIG)
    158, // arch_prctl
    231, // exit_group
];

/// Syscalls the MM-thread filter allows from `[mm_start+2..vcpu_start)`, besides `clone`
/// (exact [`VCPU_CLONE_FLAGS`]), `pwrite64(STUB_REPLY_FD)` (MM status replies) and
/// `prctl(PR_SET_SECCOMP)`. `sigaltstack` and
/// `rt_sigsuspend` serve the vCPU-thread boot path, which runs MM-window code before its
/// own filter is installed.
pub(super) const MM_ALLOWED_SYSCALLS: &[u32] = &[
    202, // futex
    9,   // mmap
    10,  // mprotect
    11,  // munmap
    47,  // recvmsg
    3,   // close
    231, // exit_group
    131, // sigaltstack (new vCPU thread, argument in the RO page)
    130, // rt_sigsuspend (new vCPU thread waits for BOOT_SIG, mask in the RO page)
    292, // dup3 (move a received backing fd to its warden-chosen cache slot)
];

// ---------------------------------------------------------------------------
// Shared-memory control layout
// ---------------------------------------------------------------------------

/// Warden-writable, stub-read-only page (`MM_REQ_SIZE = 4 KiB`) mapped
/// `MAP_SHARED | PROT_READ` (via an `O_RDONLY` fd so `VM_MAYWRITE` is cleared)
/// in the stub process at `stub_base + MM_REQ_OFFSET`.
///
/// Holding MM RPC arguments (`mm_seq`, `mm_cmd`, `mm_arg0..4`), immutable
/// stub config (`has_fsgsbase`, `spin_tsc`), and every in-memory argument of
/// the vCPU-thread boot path (`clone_ss`, `boot_sigmask`, the
/// vCPU filter) here guarantees untrusted guest code can never forge an MM
/// request, tamper with spin timeouts, or race a booting thread's arguments.
/// Accessed exclusively through raw pointers — never `&MmReqPage` or
/// `&mut MmReqPage`.
#[repr(C, align(4096))]
pub(super) struct MmReqPage {
    pub(super) mm_seq: AtomicU32,
    pub(super) mm_cmd: u32,
    pub(super) has_fsgsbase: u32,
    /// Non-zero when syscall-site patching is on: a guest `gs_base` of 0 is then
    /// virtualised as "hardware `%gs` = this thread's `VcpuShm`".
    pub(super) ut_on: u32,
    pub(super) spin_tsc: u64,
    pub(super) mm_arg0: u64,
    pub(super) mm_arg1: u64,
    pub(super) mm_arg2: u64,
    pub(super) mm_arg3: u64,
    pub(super) mm_arg4: u64,
    pub(super) mm_arg5: u64,
    pub(super) boot_sigmask: u64,
    pub(super) clone_ss: StackT,
    pub(super) _pad1: u64,
    pub(super) vcpu_bpf_fprog: SockFprog,
    pub(super) vcpu_bpf_filters: [SockFilter; MAX_BPF_INSNS],
    /// `stub_base + VCPU_SHM_OFFSET`: the patched entry checks `%gs` against it.
    pub(super) ut_shm_base: u64,
    /// The host enables `XSAVE`: FP images carry an XSAVE header.
    pub(super) has_xsave: u32,
    /// Hardware `MXCSR_MASK`: `CMD_SET_FP` clamps MXCSR with it.
    pub(super) mxcsr_mask: u32,
    /// Image size `CMD_GET_FP` copies (at most [`FP_BUF_MAX`]).
    pub(super) fp_size: u32,
    pub(super) _pad_fp: u32,
    /// Components of an image (patched-mode `xsave64` RFBM).
    pub(super) fp_user_mask: u64,
    /// Components `CMD_SET_FP` loads from `fp_buf`.
    pub(super) fp_guest_mask: u64,
    /// `(offset, len)` byte ranges `CMD_SET_FP` copies into the frame.
    pub(super) fp_ranges: [[u32; 2]; FP_RANGES],
    /// Relative timeout (`struct timespec`) for MM-thread `FUTEX_WAIT` lifeline probing.
    /// Both zero when transferable lifeline is disabled (`PR_SET_PDEATHSIG` mode).
    pub(super) lifeline_tv_sec: i64,
    pub(super) lifeline_tv_nsec: i64,
    /// OS PID of the stub process, written by Blue before returning from `spawn()` and
    /// cross-checked by Green during `import_space_live`.
    pub(super) stub_pid: u32,
    pub(super) _pad_batch: u32,
    /// Inline batch buffer for [`MM_CMD_MPROTECT_BATCH`] (`mm_arg0` = entry count).
    pub(super) mprotect_batch: [MprotectBatchOp; MAX_MPROTECT_BATCH],
}

/// One `(addr, len, prot)` entry in [`MmReqPage::mprotect_batch`].
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct MprotectBatchOp {
    pub(super) addr: u64,
    pub(super) len: u64,
    pub(super) prot: u64,
}

/// Linux `stack_t`.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct StackT {
    pub(super) ss_sp: u64,
    pub(super) ss_flags: i32,
    pub(super) _pad: i32,
    pub(super) ss_size: u64,
}

/// Process-wide RW page shared by warden and stub (MM response channel, MM-thread
/// bootstrap filter, fatal-error report). Untrusted once guest code runs.
///
/// Accessed exclusively through raw pointers — never `&ProcShm`.
#[repr(C, align(4096))]
pub(super) struct ProcShm {
    // Cache line 0 (0x000..0x040)
    pub(super) proc_state: AtomicU32,
    pub(super) _pad0: u32,
    pub(super) stub_base: u64,
    pub(super) stub_err: i64,
    pub(super) _pad1: [u64; 5],

    // Cache line 1: MM-thread response channel (0x040..0x080)
    pub(super) mm_ack_seq: AtomicU32,
    pub(super) mm_sleeping: AtomicU32,
    pub(super) mm_warden_sleeping: AtomicU32,
    /// Non-zero: Thread 0 spins (up to `spin_tsc`) before sleeping for the next request.
    /// Written by the warden with each request; a guest that rewrites it changes only
    /// whether Thread 0 spins.
    pub(super) mm_spin_hint: AtomicU32,
    pub(super) mm_ret: i64,
    pub(super) mm_err: i64,
    pub(super) _pad_mm1: [u64; 4],

    // MM-thread seccomp program, installed at bootstrap before any guest code exists.
    pub(super) mm_bpf_fprog: SockFprog,
    pub(super) mm_bpf_filters: [SockFilter; MAX_BPF_INSNS],

    // Standalone vCPU seccomp program for slot 0, patched at bootstrap and installed by
    // slot 0 in parallel with Thread 0's bootstrap before any guest code exists.
    pub(super) slot0_vcpu_bpf_fprog: SockFprog,
    pub(super) slot0_vcpu_bpf_filters: [SockFilter; MAX_SLOT0_VCPU_BPF_INSNS],
}

/// Per-vCPU-thread RW page shared by warden and stub (one per slot). Untrusted.
///
/// Accessed exclusively through raw pointers — never `&VcpuShm`.
#[repr(C, align(4096))]
pub(super) struct VcpuShm {
    // Cache line 0: synchronization & cached bases (0x000..0x040)
    pub(super) state: AtomicU32,
    pub(super) stub_sleeping: AtomicU32,
    pub(super) warden_sleeping: AtomicU32,
    pub(super) cmd: u32,
    /// Like `ProcShm::mm_spin_hint`, for this thread's wait after its next exit.
    pub(super) spin_hint: AtomicU32,
    pub(super) _reserved: u32,
    pub(super) cached_fs_base: u64,
    pub(super) cached_gs_base: u64,
    pub(super) rpc_ret: i64,
    pub(super) stub_err: i64,
    pub(super) _pad_hdr: u64,
    /// Patched-mode resume target (`jmp gs:[ut_ret]`).
    pub(super) ut_ret: u64,
    /// Set by the signal handler when `KICK_SIG` lands in patched-mode stub code.
    pub(super) ut_kick: u32,
    pub(super) _pad_ut: u32,
    pub(super) _pad_line1: [u64; 6],

    // Cache line 2: signal / fault details (0x080..0x0c0)
    pub(super) sig_exit_kind: u32,
    pub(super) sig_signo: i32,
    pub(super) sig_code: i32,
    pub(super) _pad_sig0: u32,
    pub(super) sig_addr: u64,
    pub(super) sig_err: u64,
    pub(super) sig_trapno: u64,
    pub(super) _pad_sig1: [u64; 3],

    // Guest general registers (0x0c0..0x198, 216 bytes)
    pub(super) regs: UserRegs,
    pub(super) _pad_after_regs: [u8; 0x200 - (0x0c0 + UserRegs::SIZE)],

    // XSAVE image transfer buffer (0x200..0xe00). The patched path's stack ends the page.
    pub(super) fp_buf: [u8; FP_BUF_MAX],
}

/// Request block shared between callers and the raw-cloned process-lifetime
/// stub spawner thread (`__rvisor_systrap_spawner_loop`).
#[repr(C)]
pub(super) struct SpawnRequest {
    /// Futex state: `0` = idle, `1` = spawn requested.
    pub(super) state: AtomicU32,
    pub(super) warden_pid: i32,
    pub(super) code_fd: i32,
    pub(super) mm_req_fd: i32,
    pub(super) rw_shm_fd: i32,
    pub(super) parent_sock_fd: i32,
    pub(super) child_sock_fd: i32,
    pub(super) reply_fd: i32,
    pub(super) max_fd_fallback: u32,
    /// Non-zero when transferable lifeline mode is enabled (`handover_lifeline_ns > 0`):
    /// skip `PR_SET_PDEATHSIG(SIGKILL)` so the stub survives Blue warden exit after Commit.
    pub(super) skip_pdeathsig: u32,
    pub(super) probe_start_slot: u64,
    pub(super) entry_off: u64,
    pub(super) result: isize,
}

const _: () = {
    assert!(core::mem::size_of::<SockFilter>() == 8);
    assert!(core::mem::size_of::<SockFprog>() == 16);
    assert!(core::mem::size_of::<MsgHdr>() == 56);
    assert!(core::mem::size_of::<CmsgFdBuf>() == 24);
    assert!(core::mem::size_of::<MmReqPage>() == MM_REQ_SIZE);
    assert!(core::mem::size_of::<MprotectBatchOp>() == 24);
    assert!(offset_of!(MprotectBatchOp, addr) == 0);
    assert!(offset_of!(MprotectBatchOp, len) == 8);
    assert!(offset_of!(MprotectBatchOp, prot) == 16);
    assert!(
        offset_of!(MmReqPage, mprotect_batch)
            + MAX_MPROTECT_BATCH * core::mem::size_of::<MprotectBatchOp>()
            <= MM_REQ_SIZE
    );
    assert!(offset_of!(MmReqPage, mm_seq) == 0x000);
    assert!(offset_of!(MmReqPage, mm_cmd) == 0x004);
    assert!(offset_of!(MmReqPage, has_fsgsbase) == 0x008);
    assert!(offset_of!(MmReqPage, spin_tsc) == 0x010);
    assert!(offset_of!(MmReqPage, mm_arg0) == 0x018);
    assert!(offset_of!(MmReqPage, boot_sigmask) == 0x048);
    assert!(offset_of!(MmReqPage, clone_ss) == 0x050);
    assert!(offset_of!(MmReqPage, vcpu_bpf_fprog) == 0x070);
    assert!(core::mem::size_of::<StackT>() == 24);

    assert!(core::mem::size_of::<ProcShm>() == PROC_SHM_SIZE);
    assert!(offset_of!(ProcShm, proc_state) == 0x000);
    assert!(offset_of!(ProcShm, mm_ack_seq) == 0x040);
    assert!(offset_of!(ProcShm, mm_spin_hint) == 0x04c);
    assert!(offset_of!(ProcShm, mm_bpf_fprog) == 0x080);
    assert!(offset_of!(ProcShm, slot0_vcpu_bpf_fprog) == 0x290);
    assert!(offset_of!(ProcShm, slot0_vcpu_bpf_filters) == 0x2a0);
    assert!(offset_of!(MmReqPage, lifeline_tv_nsec) == offset_of!(MmReqPage, lifeline_tv_sec) + 8);
    assert!(core::mem::size_of::<VcpuShm>() == VCPU_SHM_STRIDE as usize);
    assert!(offset_of!(VcpuShm, state) == 0x000);
    assert!(offset_of!(VcpuShm, spin_hint) == 0x010);
    assert!(offset_of!(VcpuShm, rpc_ret) == 0x028);
    assert!(offset_of!(VcpuShm, stub_err) == 0x030);
    assert!(offset_of!(VcpuShm, sig_exit_kind) == 0x080);
    assert!(offset_of!(VcpuShm, regs) == 0x0c0);
    assert!(offset_of!(VcpuShm, fp_buf) == 0x200);
    assert!(offset_of!(VcpuShm, ut_ret) == 0x040);
    assert!(offset_of!(VcpuShm, fp_buf) + FP_BUF_MAX + 512 <= VCPU_SHM_STRIDE as usize);
    assert!(offset_of!(MmReqPage, ut_on) == 0x00c);

    assert!(offset_of!(SpawnRequest, state) == 0);
    assert!(offset_of!(SpawnRequest, warden_pid) == 4);
    assert!(offset_of!(SpawnRequest, code_fd) == 8);
    assert!(offset_of!(SpawnRequest, mm_req_fd) == 12);
    assert!(offset_of!(SpawnRequest, rw_shm_fd) == 16);
    assert!(offset_of!(SpawnRequest, parent_sock_fd) == 20);
    assert!(offset_of!(SpawnRequest, child_sock_fd) == 24);
    assert!(offset_of!(SpawnRequest, reply_fd) == 28);
    assert!(offset_of!(SpawnRequest, max_fd_fallback) == 32);
    assert!(offset_of!(SpawnRequest, skip_pdeathsig) == 36);
    assert!(offset_of!(SpawnRequest, probe_start_slot) == 40);
    assert!(offset_of!(SpawnRequest, entry_off) == 48);
    assert!(offset_of!(SpawnRequest, result) == 56);
    assert!(core::mem::size_of::<SpawnRequest>() == 64);
};

// ---------------------------------------------------------------------------
// Host calibration, auxv detection, and sealed read-only stub code memfd
// ---------------------------------------------------------------------------

#[inline]
pub(super) fn rdtsc() -> u64 {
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

/// Calibrated fixed-point TSC ticks per nanosecond (scaled by 2^16).
static TSC_TICKS_PER_NS_Q16: OnceLock<u64> = OnceLock::new();

pub(super) fn tsc_ticks_per_ns_q16() -> u64 {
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

pub(super) fn ns_to_tsc(ns: u64) -> u64 {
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
pub(super) fn has_kernel_fsgsbase() -> bool {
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

/// The host's XSAVE layout as far as it fits `VcpuShm::fp_buf`.
pub(super) fn host_xsave() -> &'static HostXsave {
    static XS: OnceLock<HostXsave> = OnceLock::new();
    XS.get_or_init(|| HostXsave::detect(FP_BUF_MAX))
}

/// Cached architectural initial FP image (`FCW = 0x037f`, `MXCSR = 0x1f80`, all vector
/// registers zeroed) matching what `__rvisor_stub_entry` loads before cloning vCPU threads.
pub(super) fn default_fp_image() -> &'static [u8] {
    static IMG: OnceLock<Vec<u8>> = OnceLock::new();
    IMG.get_or_init(|| host_xsave().init_image())
}

/// Detect host hardware `MXCSR_MASK` via `fxsave64` so `set_fp_state` can never `#GP`.
pub(super) fn host_mxcsr_mask() -> u32 {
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

/// Shared sealed read-only `memfd` holding the PIC stub assembly blob (created once per process).
///
/// Sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` BEFORE
/// any stub maps it `MAP_SHARED | PROT_READ | PROT_EXEC`, preventing any guest
/// `mprotect(..., PROT_WRITE)` (returns `EACCES`) or cross-space code injection (B1).
pub(super) fn stub_code_memfd() -> Result<&'static OwnedFd, PlatformError> {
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

    // Re-open `O_RDONLY | O_CLOEXEC` before caching so `MAP_SHARED | PROT_READ | PROT_EXEC`
    // in the stub clears `VM_MAYWRITE` without hitting `shmem_mmap`'s `F_SEAL_WRITE` `-EPERM`
    // check on Linux kernels before 6.12/6.13 (issue #581), while keeping both the seals and
    // `!VM_MAYWRITE` (`mprotect(..., PROT_WRITE) == EACCES`) intact.
    let ro_fd = open_readonly_memfd(fd.as_raw_fd())?;
    drop(fd);

    let _ = CODE_FD.set(ro_fd);
    Ok(CODE_FD.get().expect("stub code memfd initialized"))
}

pub(super) fn stub_section_offsets() -> (u64, u64, u64, u64) {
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

/// Byte offset from `__rvisor_stub_code_start` to the instruction immediately
/// following `syscall` in `.Lst_cmd_futex_loop`, matching `rip` reported by
/// `/proc/<pid>/task/<tid>/syscall` while a vCPU thread is blocked in `FUTEX_WAIT`.
pub(super) fn stub_vcpu_futex_ret_offset() -> u64 {
    let start = (&raw const __rvisor_stub_code_start) as usize;
    let vcpu_start = (&raw const __rvisor_stub_vcpu_start) as usize;
    let ret = (&raw const __rvisor_stub_vcpu_futex_ret) as usize;
    let end = (&raw const __rvisor_stub_code_end) as usize;
    assert!(ret > vcpu_start && ret < end);
    (ret - start) as u64
}

pub(super) fn random_probe_start_slot() -> u64 {
    let mut bytes = [0u8; 8];
    if sys::getrandom(&mut bytes, 0).is_ok() {
        u64::from_ne_bytes(bytes) & STUB_BASE_SLOT_MASK
    } else {
        rdtsc() & STUB_BASE_SLOT_MASK
    }
}

pub(super) fn fallback_max_close_fd() -> u32 {
    let mut rl = RLimit {
        rlim_cur: FALLBACK_MAX_FD_CAP,
        rlim_max: FALLBACK_MAX_FD_CAP,
    };
    // SAFETY: `prlimit64(0, RLIMIT_NOFILE, NULL, &mut rl)` queries current soft fd limit.
    let rc = unsafe { sys::syscall4(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, 0, (&raw mut rl) as usize) };
    if rc == 0 {
        rl.rlim_cur
            .clamp((STUB_REPLY_FD + 2) as u64, FALLBACK_MAX_FD_CAP) as u32
    } else {
        FALLBACK_MAX_FD_CAP as u32
    }
}

pub(super) fn decode_x86_fault_access(trapno: u64, err: u64) -> Access {
    if trapno == X86_TRAP_PF {
        if err & X86_PF_INSTR != 0 {
            Access::EXEC
        } else if err & X86_PF_WRITE != 0 {
            Access::WRITE
        } else {
            Access::READ
        }
    } else {
        Access::READ
    }
}
